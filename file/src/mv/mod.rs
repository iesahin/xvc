//! The home of `xvc file move` command.
//!
//! It contains [`MoveCLI`] to define command line for the command [`cmd_move`] as the entry point.
use std::fs;

use crate::copy::{
    check_destination_conflicts, check_if_sources_have_changed, get_source_path_metadata,
    plan_destinations, recheck_destination,
};

use crate::Result;
use crate::common::gitignore::{IgnoreOperation, make_ignore_handler};
use clap::Parser;

use clap_complete::ArgValueCompleter;
use xvc_core::util::completer::{strum_variants_completer, xvc_path_completer};
use xvc_core::{FromConfig, XvcOutputSender, info, uwr};
use xvc_core::{HStore, XvcEntity, XvcStore};
use xvc_core::{RecheckMethod, XvcFileType, XvcMetadata, XvcPath, XvcRoot};

/// CLI for `xvc file copy`.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(rename_all = "kebab-case", author, version)]
pub struct MoveCLI {
    /// How the destination should be rechecked: One of copy, symlink, hardlink, reflink.
    ///
    /// Note: Reflink uses copy if the underlying file system doesn't support it.
    ///
    #[arg(long, alias = "as", add = ArgValueCompleter::new(strum_variants_completer::<RecheckMethod>) )]
    pub recheck_method: Option<RecheckMethod>,

    /// Do not recheck the destination files
    /// This is useful when you want to copy only records, without updating the
    /// workspace.
    #[arg(long)]
    pub no_recheck: bool,

    /// Source file, glob or directory within the workspace.
    ///
    /// A directory selects all tracked files under it, with or without a trailing slash.
    ///
    /// If the source matches more than one file, the destination must be a directory.
    #[arg(add = ArgValueCompleter::new(xvc_path_completer))]
    pub source: String,

    /// Location we move file(s) to within the workspace.
    ///
    /// Works like `mv`:
    ///
    /// - A file moved to an existing directory, or a path ending with a slash, keeps its name in
    ///   that directory.
    ///
    /// - A directory moved to a path that doesn't exist becomes that path. Moved to an existing
    ///   directory, it is placed in it.
    ///
    /// - Files matched by a glob keep their paths relative to the part of the glob before the
    ///   first wildcard.
    #[arg()]
    pub destination: String,
}

/// Return movable [`XvcPath`] entities.
/// Unlike [`crate::copy::get_copy_source_dest_store`], this function doesn't create any new entities. The move sources should
/// already be recorded.
/// See [`crate::copy::plan_destinations`] for the rules to determine destination paths.
#[allow(clippy::too_many_arguments)]
pub fn get_move_source_dest_store(
    output_snd: &XvcOutputSender,
    xvc_root: &XvcRoot,
    stored_xvc_path_store: &XvcStore<XvcPath>,
    stored_xvc_metadata_store: &XvcStore<XvcMetadata>,
    source: &str,
    source_xvc_paths: &HStore<XvcPath>,
    source_xvc_metadata: &HStore<XvcMetadata>,
    destination: &str,
) -> Result<HStore<XvcPath>> {
    let plan = plan_destinations(
        xvc_root,
        stored_xvc_path_store,
        stored_xvc_metadata_store,
        source,
        source_xvc_paths,
        destination,
        false,
    )?;

    check_destination_conflicts(xvc_root, &plan, source_xvc_paths, None)?;

    check_if_sources_have_changed(
        output_snd,
        xvc_root,
        stored_xvc_path_store,
        stored_xvc_metadata_store,
        source_xvc_paths,
        source_xvc_metadata,
    )?;

    Ok(plan
        .into_iter()
        .map(|(source_xe, (_, dest_path))| (source_xe, dest_path))
        .collect())
}

/// Entry point for `xvc file move`
pub fn cmd_move(output_snd: &XvcOutputSender, xvc_root: &XvcRoot, opts: MoveCLI) -> Result<()> {
    // Get all files to move
    let stored_metadata_store = xvc_root.load_store::<XvcMetadata>()?;
    let stored_xvc_path_store = xvc_root.load_store::<XvcPath>()?;
    let (source_xvc_paths, source_metadata) = get_source_path_metadata(
        output_snd,
        xvc_root,
        &stored_xvc_path_store,
        &stored_metadata_store,
        &opts.source,
    )?;

    let source_dest_store = get_move_source_dest_store(
        output_snd,
        xvc_root,
        &stored_xvc_path_store,
        &stored_metadata_store,
        &opts.source,
        &source_xvc_paths,
        &source_metadata,
        &opts.destination,
    )?;

    xvc_root.with_store_mut(|xvc_path_store: &mut XvcStore<XvcPath>| {
        xvc_root.with_store_mut(|xvc_metadata_store: &mut XvcStore<XvcMetadata>| {
            for (source_xe, dest_path) in source_dest_store.iter() {
                xvc_path_store.update(*source_xe, dest_path.clone());
                // Create destination parent directory records if they don't exist
                for parent in dest_path.parents() {
                    let parent_entities = xvc_path_store.entities_for(&parent);
                    if parent_entities.is_none() || parent_entities.unwrap().is_empty() {
                        let parent_entity = xvc_root.new_entity();
                        xvc_path_store.insert(parent_entity, parent.clone());
                        xvc_metadata_store.insert(
                            parent_entity,
                            XvcMetadata {
                                file_type: XvcFileType::Directory,
                                ..Default::default()
                            },
                        );
                    }
                }
            }
            Ok(())
        })?;
        Ok(())
    })?;

    let mut recheck_entities = Vec::<XvcEntity>::new();
    let mut renamed_paths = Vec::<XvcPath>::new();
    xvc_root.with_store_mut(|recheck_method_store: &mut XvcStore<RecheckMethod>| {
        for (source_xe, dest_path) in source_dest_store.iter() {
            let source_path = stored_xvc_path_store.get(source_xe).unwrap();
            let source_recheck_method = recheck_method_store
                .get(source_xe)
                .copied()
                .unwrap_or_else(|| {
                    *RecheckMethod::from_config(xvc_root.config())
                        .expect("RecheckMethod must be configured")
                });

            let dest_recheck_method = if let Some(given_recheck_method) = opts.recheck_method {
                given_recheck_method
            } else {
                source_recheck_method
            };

            if dest_recheck_method != source_recheck_method {
                recheck_method_store.update(*source_xe, dest_recheck_method);
            }
            match (source_recheck_method, dest_recheck_method) {
                // If both are copy, move the file
                (RecheckMethod::Copy, RecheckMethod::Copy) => {
                    let dest_path_xvc = dest_path;
                    let source_path = source_path.to_absolute_path(xvc_root);
                    let dest_path = dest_path.to_absolute_path(xvc_root);
                    if source_path != dest_path {
                        // If no-recheck is given, this effectively works like a delete.
                        if opts.no_recheck {
                            fs::remove_file(&source_path)?;
                        } else {
                            let parent = dest_path.parent().unwrap();
                            if !parent.exists() {
                                fs::create_dir_all(parent)?;
                            }
                            fs::rename(&source_path, &dest_path)?;
                            renamed_paths.push(dest_path_xvc.clone());
                        }
                    } else {
                        info!(
                            output_snd,
                            "Source and destination are the same. Skipping move for {}",
                            source_path
                        );
                    }
                }
                // For others just delete the source and recheck.
                // Moving symlinks relatively etc. is too much complexity for little gain.
                _ => {
                    let source_path = source_path.to_absolute_path(xvc_root);
                    if source_path.exists() {
                        uwr!(fs::remove_file(&source_path), output_snd);
                    }
                    recheck_entities.push(*source_xe);
                }
            }
        }
        Ok(())
    })?;

    // Files moved with rename are not rechecked, so add them to .gitignore here.
    if !renamed_paths.is_empty() {
        let (ignore_writer, ignore_thread) = make_ignore_handler(output_snd, xvc_root)?;
        for file in renamed_paths {
            ignore_writer
                .send(Some(IgnoreOperation::IgnoreFile { file }))
                .map_err(|e| anyhow::anyhow!("Cannot send ignore operation: {e}"))?;
        }
        ignore_writer
            .send(None)
            .map_err(|e| anyhow::anyhow!("Cannot send ignore operation: {e}"))?;
        ignore_thread
            .join()
            .map_err(|_| anyhow::anyhow!("Ignore thread panicked"))?;
    }

    if !opts.no_recheck {
        recheck_destination(output_snd, xvc_root, &recheck_entities)?;
    }

    Ok(())
}
