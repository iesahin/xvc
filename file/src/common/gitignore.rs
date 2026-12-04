//! File and directory ignore handler
use chrono::Utc;
use crossbeam_channel::Sender;
use relative_path::RelativePathBuf;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;

use std::thread::JoinHandle;
use xvc_core::util::git::build_gitignore;

use crate::{CHANNEL_CAPACITY, Result};
use xvc_core::{AbsolutePath, IgnoreRules, MatchResult};
use xvc_core::{XvcOutputSender, debug, error, info, uwr};
use xvc_core::{XvcPath, XvcRoot};

/// Used to signal ignored files and directories to the ignore handler
pub enum IgnoreOperation {
    /// Ignore a directory
    IgnoreDir {
        /// The directory to ignore
        dir: XvcPath,
    },
    /// Ignore a file
    IgnoreFile {
        /// The file to ignore
        file: XvcPath,
    },
}

/// Used to signal ignored files and directories to the ignore handler
/// If None is sent, the ignore handler quits
pub type IgnoreOp = Option<IgnoreOperation>;

/// Spawn a thread that writes ignored files and directories to .gitignore
///
/// Control the thread by sending [IgnoreOperation]s to the ignore handler.
pub fn make_ignore_handler(
    output_snd: &XvcOutputSender,
    xvc_root: &XvcRoot,
) -> Result<(Sender<IgnoreOp>, JoinHandle<()>)> {
    let (sender, receiver) = crossbeam_channel::bounded(CHANNEL_CAPACITY);
    let output_snd = output_snd.clone();
    let xvc_root = xvc_root.absolute_path().clone();

    let handle = std::thread::spawn(move || {
        let mut ignore_dirs = Vec::<XvcPath>::new();
        let mut ignore_files = Vec::<XvcPath>::new();

        let gitignore = build_gitignore(&xvc_root).unwrap();
        for op in receiver {
            if let Some(op) = op {
                match op {
                    IgnoreOperation::IgnoreDir { dir } => {
                        let path = dir.to_absolute_path(&xvc_root).to_path_buf();

                        if !ignore_dirs.contains(&dir)
                            && matches!(gitignore.check(&path), MatchResult::NoMatch)
                        {
                            ignore_dirs.push(dir);
                        }
                    }
                    IgnoreOperation::IgnoreFile { file } => {
                        let path = file.to_absolute_path(&xvc_root).to_path_buf();
                        if !ignore_files.contains(&file)
                            && matches!(gitignore.check(&path), MatchResult::NoMatch)
                        {
                            ignore_files.push(file);
                        }
                    }
                }
            } else {
                // We quit the loop when we get None
                break;
            }
        }
        debug!(output_snd, "Writing directories to .gitignore");

        uwr!(
            update_dir_gitignores(&xvc_root, &gitignore, &ignore_dirs),
            output_snd
        );

        // Load again to get ignored directories
        let gitignore = build_gitignore(&xvc_root).unwrap();
        debug!(output_snd, "Writing files to .gitignore");
        uwr!(
            update_file_gitignores(&xvc_root, &gitignore, &ignore_files),
            output_snd
        );
    });

    Ok((sender, handle))
}

/// Write file and directory names to .gitignore found in the same dir
///
/// If `current_ignore` already ignores a file, it's not added separately.
/// If the user chooses to ignore a files manually by general rules, files are not added here.
///
pub fn update_dir_gitignores(
    xvc_root: &AbsolutePath,
    current_gitignore: &IgnoreRules,
    dirs: &[XvcPath],
) -> Result<()> {
    // Check if dirs are already ignored
    let dirs: Vec<XvcPath> = dirs
        .iter()
        .filter_map(|dir| {
            let abs_path = if dir.ends_with("/") {
                xvc_root.join(dir.to_string())
            } else {
                xvc_root.join(format!("{}/", dir))
            };

            let ignore_res = current_gitignore.check(&abs_path);

            match ignore_res {
                MatchResult::Ignore => {
                    info!("Path is already gitignored: {}", abs_path.to_string_lossy());
                    None
                }
                MatchResult::NoMatch => {
                    Some(dir.clone())
                }
                MatchResult::Whitelist => {
                    error!("Path is whitelisted in Git. Please remove/modify the whitelisting rule: {}",
                        abs_path.to_string_lossy());
                    None
                }
            }}).collect();

    // Check if files are already ignored
    let mut changes = HashMap::<RelativePathBuf, Vec<String>>::new();

    for dir in dirs {
        let gi = dir
            .parent()
            .map(|p| p.join(".gitignore"))
            .unwrap_or_else(|| RelativePathBuf::from(".gitignore"));

        if !changes.contains_key(&gi) {
            changes.insert(gi.clone(), Vec::<String>::new());
        }

        let path_v = changes.get_mut(&gi).unwrap();
        path_v.push(
            dir.file_name()
                .map(|d| format!("/{}/", d))
                .unwrap_or_else(|| "## Path Contains final ..".to_string()),
        );
    }

    for (gitignore_file, values) in changes {
        let append_str = format!(
            "### Following {} lines are added by xvc on {}\n{}",
            values.len(),
            Utc::now().to_rfc2822(),
            values.join("\n")
        );
        let gitignore_path = gitignore_file.to_path(xvc_root);

        let mut file_o = OpenOptions::new()
            .create(true)
            .append(true)
            .open(gitignore_path)?;

        writeln!(file_o, "{}", append_str)?;
    }

    Ok(())
}

/// Write file and directory names to .gitignore found in the same dir
pub fn update_file_gitignores(
    xvc_root: &AbsolutePath,
    current_gitignore: &IgnoreRules,
    files: &[XvcPath],
) -> Result<()> {
    // Filter already ignored files
    let files: Vec<XvcPath> = files.iter().filter_map(|f| match current_gitignore.check(&f.to_absolute_path(xvc_root)) {
                MatchResult::NoMatch => {
                    Some(f.clone())
                }
                MatchResult::Ignore => {
                    info!("Already gitignored: {}", f.to_string());
                    None
                }
                MatchResult::Whitelist => {
                    error!("Path is whitelisted in Gitignore, please modify/remove the whitelisting rule: {}", f.to_string());
                None
            }}).collect();

    let mut changes = HashMap::<RelativePathBuf, Vec<String>>::new();

    for f in files {
        let gi = f
            .parent()
            .map(|p| p.join(".gitignore"))
            .unwrap_or_else(|| RelativePathBuf::from(".gitignore"));

        if !changes.contains_key(&gi) {
            changes.insert(gi.clone(), Vec::<String>::new());
        }

        let path_v = changes.get_mut(&gi).unwrap();
        path_v.push(
            f.file_name()
                .map(|f| format!("/{}", f))
                .unwrap_or_else(|| "## Path Contains final ..".to_string()),
        );
    }

    for (gitignore_file, values) in changes {
        let append_str = format!(
            "### Following {} lines are added by xvc on {}\n{}",
            values.len(),
            Utc::now().to_rfc2822(),
            values.join("\n")
        );
        let gitignore_path = gitignore_file.to_path(xvc_root);

        let mut file_o = OpenOptions::new()
            .create(true)
            .append(true)
            .open(gitignore_path)?;

        writeln!(file_o, "{}", append_str)?;
    }

    Ok(())
}

/// Remove the `.gitignore` entries Xvc added for `untracked` paths, so that Git sees them again.
///
/// Xvc ignores a file with a `/name` line, and sometimes a whole directory with a `/dir/` line, in
/// the `.gitignore` of the parent directory. For each untracked file this removes the `/name`
/// line. If one of its parent directories is ignored with a `/dir/` line, that line is removed
/// too, and the files under it that are still tracked (`remaining`) get their own `/name` lines.
///
/// Lines with other patterns, e.g. ones written by the user, are kept as they are.
pub fn remove_from_gitignores(
    xvc_root: &AbsolutePath,
    untracked: &[XvcPath],
    remaining: &[XvcPath],
) -> Result<()> {
    let gitignore_for = |p: &XvcPath| {
        p.parent()
            .map(|p| p.join(".gitignore"))
            .unwrap_or_else(|| RelativePathBuf::from(".gitignore"))
    };

    // Lines to remove from each .gitignore
    let mut removals = HashMap::<RelativePathBuf, Vec<String>>::new();
    // Directories whose ignore lines we remove
    let mut dirs = Vec::<XvcPath>::new();

    for f in untracked {
        if let Some(name) = f.file_name() {
            removals
                .entry(gitignore_for(f))
                .or_default()
                .push(format!("/{name}"));
        }
        for dir in f.parents() {
            if let Some(name) = dir.file_name() {
                let line = format!("/{name}/");
                let gi = gitignore_for(&dir);
                if gitignore_has_line(&gi.to_path(xvc_root), &line) && !dirs.contains(&dir) {
                    removals.entry(gi).or_default().push(line);
                    dirs.push(dir);
                }
            }
        }
    }

    for (gi, lines) in removals {
        remove_gitignore_lines(&gi.to_path(xvc_root), &lines)?;
    }

    // Files still tracked under a directory that is no longer ignored need their own lines.
    let to_ignore: Vec<XvcPath> = remaining
        .iter()
        .filter(|p| dirs.iter().any(|d| p.starts_with(d)))
        .cloned()
        .collect();
    if !to_ignore.is_empty() {
        let gitignore = build_gitignore(xvc_root)?;
        update_file_gitignores(xvc_root, &gitignore, &to_ignore)?;
    }

    Ok(())
}

fn gitignore_has_line(path: &std::path::Path, line: &str) -> bool {
    std::fs::read_to_string(path)
        .map(|content| content.lines().any(|l| l.trim_end() == line))
        .unwrap_or(false)
}

/// Remove `lines` from the ignore file at `path`, and the comment headers Xvc wrote for the
/// entries that are now all gone.
fn remove_gitignore_lines(path: &std::path::Path, lines: &[String]) -> Result<()> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    let kept: Vec<&str> = content
        .lines()
        .filter(|l| !lines.iter().any(|r| l.trim_end() == r))
        .collect();

    const HEADER: &str = "### Following ";
    let mut result = Vec::<&str>::with_capacity(kept.len());
    for (i, line) in kept.iter().enumerate() {
        if line.starts_with(HEADER) {
            let next = kept.get(i + 1);
            if next.is_none_or(|n| n.starts_with(HEADER) || n.trim().is_empty()) {
                continue;
            }
        }
        result.push(line);
    }

    let mut new_content = result.join("\n");
    if !new_content.is_empty() {
        new_content.push('\n');
    }
    if new_content != content {
        std::fs::write(path, new_content)?;
    }
    Ok(())
}
