//! Home for `xvc file copy` command.
//!
//! It contains [`CopyCLI`] to handle command line options and [`cmd_copy`] to execute the command.
use std::collections::HashMap;
use std::path::Path;

use crate::Result;
use crate::common::compare::{diff_content_digest, diff_xvc_path_metadata};
use crate::common::gitignore::make_ignore_handler;
use crate::common::{FileTextOrBinary, filter_targets_from_store, xvc_path_metadata_map_from_disk};
use crate::error::Error;
use crate::recheck::{RecheckOperation, make_recheck_handler};
use anyhow::anyhow;
use clap::Parser;
use relative_path::{RelativePath, RelativePathBuf};

use clap_complete::ArgValueCompleter;
use xvc_core::util::completer::{strum_variants_completer, xvc_path_completer};
use xvc_core::{ContentDigest, Diff, RecheckMethod, XvcFileType, XvcMetadata, XvcPath, XvcRoot};
use xvc_core::{FromConfig, XvcOutputSender, debug, error};
use xvc_core::{HStore, R11Store, XvcEntity, XvcStore};

/// CLI for `xvc file copy`.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(rename_all = "kebab-case", author, version)]
pub struct CopyCLI {
    /// How the targets should be rechecked: One of copy, symlink, hardlink, reflink.
    ///
    /// Note: Reflink uses copy if the underlying file system doesn't support it.
    #[arg(long, alias = "as", add = ArgValueCompleter::new(strum_variants_completer::<RecheckMethod>) )]
    pub recheck_method: Option<RecheckMethod>,

    /// Force even if target exists.
    #[arg(long)]
    pub force: bool,

    /// Do not recheck the destination files
    /// This is useful when you want to copy only records, without updating the
    /// workspace.
    #[arg(long)]
    pub no_recheck: bool,

    /// Put all files directly in the destination directory with their file names, instead of
    /// keeping their paths relative to the source directory.
    #[arg(long)]
    pub name_only: bool,

    /// Source file, glob or directory within the workspace.
    ///
    /// A directory selects all tracked files under it, with or without a trailing slash.
    ///
    /// If the source matches more than one file, the destination must be a directory.
    #[arg(add = ArgValueCompleter::new(xvc_path_completer))]
    pub source: String,

    /// Location we copy file(s) to within the workspace.
    ///
    /// Works like `cp -r`:
    ///
    /// - A file copied to an existing directory, or a path ending with a slash, keeps its name in
    ///   that directory.
    ///
    /// - A directory copied to a path that doesn't exist becomes that path. Copied to an existing
    ///   directory, it is placed in it.
    ///
    /// - Files matched by a glob keep their paths relative to the part of the glob before the
    ///   first wildcard: `data/*/*.csv` copied to `out/` makes `out/raw/a.csv` from
    ///   `data/raw/a.csv`.
    #[arg()]
    pub destination: String,
}

/// Characters that make a source argument a glob.
const GLOB_CHARS: [char; 4] = ['*', '?', '[', '{'];

/// How a copy/move source argument was interpreted.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SourceKind {
    /// A single tracked file, given by its path.
    File(XvcPath),
    /// A directory. All tracked files under it are selected.
    Directory(XvcPath),
    /// A glob. Files are placed relative to the longest literal directory
    /// prefix of the glob, i.e. `data/raw/*.csv` places `data/raw/a.csv` as
    /// `a.csv` under the destination. `None` means the repository root.
    Glob(Option<XvcPath>),
}

/// Destinations for each source entity, and the entity already recorded
/// at the destination, if any.
pub(crate) type DestinationPlan = HStore<(Option<XvcEntity>, XvcPath)>;

/// Select the tracked files `source` points to.
///
/// `source` can be a tracked file, a directory that contains tracked files
/// (with or without a trailing slash), or a glob. Returns an error if it
/// matches no tracked file.
pub(crate) fn get_source_path_metadata(
    output_snd: &XvcOutputSender,
    xvc_root: &XvcRoot,
    stored_xvc_path_store: &XvcStore<XvcPath>,
    stored_xvc_metadata_store: &XvcStore<XvcMetadata>,
    source: &str,
) -> Result<(HStore<XvcPath>, HStore<XvcMetadata>)> {
    let current_dir = xvc_root.current_dir();
    let all_sources = filter_targets_from_store(
        output_snd,
        xvc_root,
        stored_xvc_path_store,
        current_dir,
        &Some(vec![source.to_string()]),
    )?;
    let source_metadata = stored_xvc_metadata_store.subset(all_sources.keys().copied())?;
    let source_metadata_files = source_metadata.filter(|_xe, md| md.is_file()).cloned();

    if source_metadata_files.is_empty() {
        return Err(anyhow!(
            "No tracked files found for {source}. Use `xvc file track` to track files first."
        )
        .into());
    }

    let source_xvc_path_files = all_sources.subset(source_metadata_files.keys().copied())?;

    Ok((source_xvc_path_files, source_metadata_files))
}

/// Find out whether `source` names a single file, a directory or a glob.
fn source_kind(
    xvc_root: &XvcRoot,
    source: &str,
    source_xvc_paths: &HStore<XvcPath>,
) -> Result<SourceKind> {
    let current_dir = xvc_root.current_dir();
    if source.contains(GLOB_CHARS) {
        let literal_prefix = source
            .split('/')
            .take_while(|component| !component.contains(GLOB_CHARS))
            .collect::<Vec<&str>>()
            .join("/");
        let base = if literal_prefix.is_empty() {
            None
        } else {
            Some(XvcPath::new(
                xvc_root,
                current_dir,
                Path::new(&literal_prefix),
            )?)
        };
        return Ok(SourceKind::Glob(base));
    }

    let trimmed = source.trim_end_matches('/');
    let source_path = if trimmed.is_empty() || trimmed == "." {
        None
    } else {
        Some(XvcPath::new(xvc_root, current_dir, Path::new(trimmed))?)
    };

    match source_path {
        Some(source_path)
            if !source.ends_with('/')
                && source_xvc_paths.len() == 1
                && source_xvc_paths.values().next() == Some(&source_path) =>
        {
            Ok(SourceKind::File(source_path))
        }
        Some(source_path) => Ok(SourceKind::Directory(source_path)),
        None => Ok(SourceKind::Glob(None)),
    }
}

/// Decide where each source file goes.
///
/// The rules follow `cp` and `mv`:
///
/// - A destination is a directory if it ends with `/`, exists as a directory
///   in the workspace, or contains recorded files.
/// - A single file copied to a directory keeps its file name:
///   `a/b.csv` -> `dir/` becomes `dir/b.csv`.
/// - A directory copied to a path that doesn't exist becomes that path:
///   `models/v1` -> `models/v2` makes `models/v2/...`, with or without
///   trailing slashes. Copied to an existing directory, it goes inside it:
///   `models/v1` -> `archive` makes `archive/v1/...`.
/// - Files matched by a glob keep their path relative to the literal part of
///   the glob: `data/**/*.csv` -> `out/` makes `out/raw/a.csv` for
///   `data/raw/a.csv`. A glob matching more than one file needs a directory
///   destination.
/// - With `name_only`, the destination is a directory and all files are
///   placed directly in it with their file names.
///
/// It returns an error if two sources map to the same destination, or a
/// destination is the source itself.
pub(crate) fn plan_destinations(
    xvc_root: &XvcRoot,
    stored_xvc_path_store: &XvcStore<XvcPath>,
    stored_xvc_metadata_store: &XvcStore<XvcMetadata>,
    source: &str,
    source_xvc_paths: &HStore<XvcPath>,
    destination: &str,
    name_only: bool,
) -> Result<DestinationPlan> {
    let current_dir = xvc_root.current_dir();
    let kind = source_kind(xvc_root, source, source_xvc_paths)?;

    let dest_trimmed = destination.trim_end_matches('/');
    let dest_dir_path = if dest_trimmed.is_empty() || dest_trimmed == "." {
        // Destination is the current directory
        if *current_dir == *xvc_root.absolute_path() {
            None
        } else {
            let rel = current_dir.strip_prefix(xvc_root.absolute_path())?;
            Some(XvcPath::from(
                RelativePathBuf::from_path(rel).map_err(|e| anyhow!("{e}"))?,
            ))
        }
    } else {
        Some(XvcPath::new(
            xvc_root,
            current_dir,
            Path::new(dest_trimmed),
        )?)
    };

    // Index recorded paths. We don't rely on the store's reverse index here.
    let recorded: HashMap<&XvcPath, XvcEntity> = stored_xvc_path_store
        .iter()
        .map(|(xe, xp)| (xp, *xe))
        .collect();

    // Whether the destination already exists as a directory, in the workspace or in the records.
    // A trailing slash alone doesn't make it one: a directory copied to `new/` becomes `new/`.
    let dest_exists_as_dir = match &dest_dir_path {
        None => true,
        Some(dest) => {
            let dest_prefix = format!("{}/", dest.as_str());
            dest.to_absolute_path(xvc_root).is_dir()
                || stored_xvc_path_store.any(|_, p| p.as_str().starts_with(&dest_prefix))
        }
    };

    let dest_is_dir = match &dest_dir_path {
        None => true,
        Some(dest) => {
            let recorded_as_file = recorded
                .get(dest)
                .and_then(|xe| stored_xvc_metadata_store.get(xe))
                .map(|md| md.is_file())
                .unwrap_or(false);
            let is_dir = destination.ends_with('/') || dest_exists_as_dir;
            if is_dir && recorded_as_file {
                return Err(anyhow!(
                    "Destination {dest} is recorded as a file. Please move or delete it first."
                )
                .into());
            }
            is_dir
        }
    };

    let in_dest_dir = |rel: &RelativePath| -> XvcPath {
        match &dest_dir_path {
            Some(dir) => XvcPath::from(dir.relative_pathbuf().join(rel)),
            None => XvcPath::from(rel.to_relative_path_buf()),
        }
    };

    let file_name = |xp: &XvcPath| -> Result<RelativePathBuf> {
        xp.file_name()
            .map(RelativePathBuf::from)
            .ok_or_else(|| anyhow!("{xp} doesn't have a file name").into())
    };

    let relative_to = |xp: &XvcPath, base: Option<&XvcPath>| -> Result<RelativePathBuf> {
        match base {
            None => Ok(xp.relative_pathbuf()),
            Some(base) => xp
                .strip_prefix(base.as_str())
                .map(|rp| rp.to_relative_path_buf())
                .map_err(|_| anyhow!("{xp} is not under {base}").into()),
        }
    };

    let mut plan = Vec::<(XvcEntity, XvcPath)>::with_capacity(source_xvc_paths.len());

    for (source_xe, source_path) in source_xvc_paths.iter() {
        let dest_path = if name_only {
            if dest_is_dir || source_xvc_paths.len() > 1 {
                in_dest_dir(&file_name(source_path)?)
            } else {
                // A single file to a non-directory destination
                dest_dir_path.clone().unwrap()
            }
        } else {
            match &kind {
                SourceKind::File(_) => {
                    if dest_is_dir {
                        in_dest_dir(&file_name(source_path)?)
                    } else {
                        dest_dir_path.clone().unwrap()
                    }
                }
                SourceKind::Directory(source_dir) => {
                    let rel = relative_to(source_path, Some(source_dir))?;
                    if dest_exists_as_dir {
                        in_dest_dir(&file_name(source_dir)?.join(rel))
                    } else {
                        in_dest_dir(&rel)
                    }
                }
                SourceKind::Glob(base) => {
                    if dest_is_dir {
                        in_dest_dir(&relative_to(source_path, base.as_ref())?)
                    } else if source_xvc_paths.len() == 1 {
                        dest_dir_path.clone().unwrap()
                    } else {
                        return Err(anyhow!(
                            "{source} matches {} files. The destination must be a directory. Add a trailing slash to create it: {destination}/",
                            source_xvc_paths.len()
                        )
                        .into());
                    }
                }
            }
        };

        if dest_path == *source_path {
            return Err(anyhow!("Source and destination are the same: {source_path}").into());
        }

        plan.push((*source_xe, dest_path));
    }

    let mut seen = HashMap::<&XvcPath, &XvcPath>::new();
    for (source_xe, dest_path) in plan.iter() {
        let source_path = &source_xvc_paths[source_xe];
        if let Some(other) = seen.insert(dest_path, source_path) {
            return Err(
                anyhow!("Both {other} and {source_path} would be written to {dest_path}").into(),
            );
        }
    }

    Ok(plan
        .into_iter()
        .map(|(source_xe, dest_path)| {
            let existing = recorded.get(&dest_path).copied();
            (source_xe, (existing, dest_path))
        })
        .collect())
}

/// Check that no destination overwrites something it shouldn't.
///
/// A destination that is a directory in the workspace is always an error.
/// A destination already recorded by Xvc (except the sources themselves,
/// when moving) or an untracked file in the workspace are errors unless
/// `force` is set.
pub(crate) fn check_destination_conflicts(
    xvc_root: &XvcRoot,
    plan: &DestinationPlan,
    sources: &HStore<XvcPath>,
    force: Option<bool>,
) -> Result<()> {
    // `None` means the command has no --force option.
    let hint = if force.is_some() {
        "Use --force to overwrite"
    } else {
        "Delete them first"
    };
    let force = force.unwrap_or(false);
    let mut recorded = Vec::new();
    let mut untracked = Vec::new();
    let mut directories = Vec::new();

    for (existing, dest_path) in plan.values() {
        let abs = dest_path.to_absolute_path(xvc_root);
        if abs.is_dir() {
            directories.push(dest_path.to_string());
            continue;
        }
        match existing {
            Some(xe) if !sources.contains_key(xe) => recorded.push(dest_path.to_string()),
            Some(_) => {}
            None => {
                if abs.symlink_metadata().is_ok() {
                    untracked.push(dest_path.to_string());
                }
            }
        }
    }

    recorded.sort();
    untracked.sort();
    directories.sort();

    if !directories.is_empty() {
        return Err(anyhow!(
            "Destination paths are directories in the workspace:\n{}",
            directories.join("\n")
        )
        .into());
    }

    if force {
        return Ok(());
    }

    if !recorded.is_empty() {
        return Err(anyhow!(
            "Destination files are already tracked. {hint}:\n{}",
            recorded.join("\n")
        )
        .into());
    }

    if !untracked.is_empty() {
        return Err(anyhow!(
            "Destination files exist in the workspace and are not tracked. {hint}:\n{}",
            untracked.join("\n")
        )
        .into());
    }

    Ok(())
}

pub(crate) fn check_if_sources_have_changed(
    output_snd: &XvcOutputSender,
    xvc_root: &XvcRoot,
    stored_xvc_path_store: &XvcStore<XvcPath>,
    stored_metadata_store: &XvcStore<XvcMetadata>,
    source_xvc_paths: &HStore<XvcPath>,
    _source_metadata: &HStore<XvcMetadata>,
) -> Result<()> {
    // We don't parallelize the diff operation because we abort all operations if there is a single changed file.
    let pmm = xvc_path_metadata_map_from_disk(xvc_root, source_xvc_paths);
    let xvc_path_metadata_diff =
        diff_xvc_path_metadata(xvc_root, stored_xvc_path_store, stored_metadata_store, &pmm);
    let stored_content_digest_store = xvc_root.load_store::<ContentDigest>()?;
    let stored_text_or_binary_store = xvc_root.load_store::<FileTextOrBinary>()?;
    let content_digest_diff = diff_content_digest(
        output_snd,
        xvc_root,
        stored_xvc_path_store,
        stored_metadata_store,
        &stored_content_digest_store,
        &stored_text_or_binary_store,
        &xvc_path_metadata_diff.0,
        &xvc_path_metadata_diff.1,
        None,
        None,
        true,
    );
    let changed_path_entities = content_digest_diff
        .iter()
        .filter_map(|(e, diff)| {
            // We only care about changed files, not missing ones
            if matches!(diff, Diff::<ContentDigest>::Different { .. }) {
                Some((*e, stored_xvc_path_store.get(e).cloned().unwrap()))
            } else {
                None
            }
        })
        .collect::<HStore<XvcPath>>();

    if !changed_path_entities.is_empty() {
        Err(Error::SourcesHaveChanged {
            message:
                "Sources have changed, please carry-in or recheck following files before copying"
                    .into(),
            files: changed_path_entities
                .values()
                .map(|p| p.to_string())
                .collect::<Vec<String>>()
                .join("\n"),
        })
    } else {
        Ok(())
    }
}

/// Build a store to match destination path entities with source path entities.
/// It creates the destination entities with [`XvcRoot::new_entity()`] if they are not already found.
/// `stored_xvc_path_store` and `stored_xvc_metadata_store` are loaded with `XvcRoot::load_store`, and
/// `source_xvc_paths` and `source_xvc_metadata` are the results of [`get_source_path_metadata`].
/// See [`plan_destinations`] for the rules to determine destination paths.
#[allow(clippy::too_many_arguments)]
pub fn get_copy_source_dest_store(
    output_snd: &XvcOutputSender,
    xvc_root: &XvcRoot,
    stored_xvc_path_store: &XvcStore<XvcPath>,
    stored_xvc_metadata_store: &XvcStore<XvcMetadata>,
    source: &str,
    source_xvc_paths: &HStore<XvcPath>,
    source_xvc_metadata: &HStore<XvcMetadata>,
    destination: &str,
    name_only: bool,
    force: bool,
) -> Result<HStore<(XvcEntity, XvcPath)>> {
    let plan = plan_destinations(
        xvc_root,
        stored_xvc_path_store,
        stored_xvc_metadata_store,
        source,
        source_xvc_paths,
        destination,
        name_only,
    )?;

    // Copying a file onto another source of the same copy would lose the content of that source.
    let overwritten_sources = plan
        .values()
        .filter_map(|(existing, dest_path)| {
            existing
                .filter(|xe| source_xvc_paths.contains_key(xe))
                .map(|_| dest_path.to_string())
        })
        .collect::<Vec<String>>();
    if !overwritten_sources.is_empty() {
        return Err(anyhow!(
            "Destination files are also sources of this copy: {}",
            overwritten_sources.join(", ")
        )
        .into());
    }

    check_destination_conflicts(xvc_root, &plan, source_xvc_paths, Some(force))?;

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
        .map(|(source_xe, (existing, dest_path))| {
            let dest_xe = existing.unwrap_or_else(|| xvc_root.new_entity());
            (source_xe, (dest_xe, dest_path))
        })
        .collect())
}

pub(crate) fn recheck_destination(
    output_snd: &XvcOutputSender,
    xvc_root: &XvcRoot,
    destination_entities: &[XvcEntity],
) -> Result<()> {
    let (ignore_writer, ignore_thread) = make_ignore_handler(output_snd, xvc_root)?;
    let (recheck_handler, recheck_thread) =
        make_recheck_handler(output_snd, xvc_root, &ignore_writer)?;
    // We reload to get the latest paths
    // Interleaving might prevent this.
    let stored_xvc_path_store = xvc_root.load_store::<XvcPath>()?;
    let mut recheck_paths = stored_xvc_path_store.subset(destination_entities.iter().copied())?;
    let stored_content_digests = xvc_root.load_store::<ContentDigest>()?;
    let stored_recheck_methods = xvc_root.load_store::<RecheckMethod>()?;

    let default_recheck_method = *RecheckMethod::from_config(xvc_root.config())?;
    recheck_paths.drain().for_each(|(xe, xvc_path)| {
        let Some(content_digest) = stored_content_digests.get(&xe) else {
            error!(
                output_snd,
                "No content digest recorded for {}. Skipping recheck.", xvc_path
            );
            return;
        };
        let recheck_method = stored_recheck_methods
            .get(&xe)
            .copied()
            .unwrap_or(default_recheck_method);
        recheck_handler
            .send(Some(RecheckOperation::Recheck {
                xvc_path,
                content_digest: *content_digest,
                recheck_method,
            }))
            .unwrap();
    });

    // Send None to signal end of operations and break the loops.
    recheck_handler.send(None).unwrap();
    recheck_thread.join().unwrap();
    ignore_writer.send(None).unwrap();
    ignore_thread.join().unwrap();

    Ok(())
}

/// Entry point for `xvc file copy` command.
/// Copies a file (and its records) to a new location in the repository
pub fn cmd_copy(output_snd: &XvcOutputSender, xvc_root: &XvcRoot, opts: CopyCLI) -> Result<()> {
    // Get all files to copy

    let stored_metadata_store = xvc_root.load_store::<XvcMetadata>()?;
    let stored_xvc_path_store = xvc_root.load_store::<XvcPath>()?;
    let (source_xvc_paths, source_metadata) = get_source_path_metadata(
        output_snd,
        xvc_root,
        &stored_xvc_path_store,
        &stored_metadata_store,
        &opts.source,
    )?;

    let source_dest_store = get_copy_source_dest_store(
        output_snd,
        xvc_root,
        &stored_xvc_path_store,
        &stored_metadata_store,
        &opts.source,
        &source_xvc_paths,
        &source_metadata,
        &opts.destination,
        opts.name_only,
        opts.force,
    )?;

    xvc_root.with_r11store_mut(|store: &mut R11Store<XvcPath, XvcMetadata>| {
        for (source_xe, (dest_xe, dest_path)) in source_dest_store.iter() {
            let source_md = stored_metadata_store.get(source_xe).unwrap();
            store.left.insert(*dest_xe, dest_path.clone());
            // If we recheck, we'll update the metadata with the actual
            // file metadata below.
            store.right.insert(*dest_xe, *source_md);

            // Create destination parent directory records if they don't exist
            for parent in dest_path.parents() {
                let parent_entities = store.left.entities_for(&parent);
                if parent_entities.is_none() || parent_entities.unwrap().is_empty() {
                    let parent_entity = xvc_root.new_entity();
                    store.left.insert(parent_entity, parent.clone());
                    store.right.insert(
                        parent_entity,
                        XvcMetadata {
                            file_type: XvcFileType::Directory,
                            ..Default::default()
                        },
                    );
                }
            }
        }

        // Copy XvcDigest to destination

        xvc_root.with_store_mut(|content_digest_store: &mut XvcStore<ContentDigest>| {
            for (source_xe, (dest_xe, _)) in source_dest_store.iter() {
                let cd = content_digest_store.get(source_xe);
                match cd {
                    Some(cd) => {
                        content_digest_store.insert(*dest_xe, *cd);
                    }
                    None => {
                        debug!(output_snd, "No content digest found for {}", source_xe);
                    }
                }
            }
            Ok(())
        })?;

        xvc_root.with_store_mut(|text_or_binary_store: &mut XvcStore<FileTextOrBinary>| {
            for (source_xe, (dest_xe, _)) in source_dest_store.iter() {
                let tob = text_or_binary_store.get(source_xe);
                match tob {
                    Some(tob) => {
                        text_or_binary_store.insert(*dest_xe, *tob);
                    }
                    None => {
                        debug!(output_snd, "No text or binary found for {}", source_xe);
                    }
                }
            }
            Ok(())
        })?;

        xvc_root.with_store_mut(|recheck_method_store: &mut XvcStore<RecheckMethod>| {
            for (source_xe, (dest_xe, _)) in source_dest_store.iter() {
                let recheck_method = match opts.recheck_method {
                    Some(recheck_method) => recheck_method,
                    None => match recheck_method_store.get(source_xe) {
                        Some(source_recheck_method) => *source_recheck_method,
                        None => *RecheckMethod::from_config(xvc_root.config())?,
                    },
                };
                recheck_method_store.insert(*dest_xe, recheck_method);
            }
            Ok(())
        })?;

        Ok(())
    })?;

    // Recheck destination files
    //
    // TODO: We can interleave this operation with the copy operation above
    // to speed things up. This looks premature optimization now.

    if !opts.no_recheck {
        recheck_destination(
            output_snd,
            xvc_root,
            source_dest_store
                .iter()
                .map(|(_, (dest_xe, _))| *dest_xe)
                .collect::<Vec<XvcEntity>>()
                .as_slice(),
        )?;
    }

    Ok(())
}
