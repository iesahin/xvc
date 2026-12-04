//! xvc check ignore CLI handling module
use crate::error::Result;
use crate::util::xvcignore::COMMON_IGNORE_PATTERNS;
use crate::{XVCIGNORE_FILENAME, XvcPath, XvcRoot};
use clap::Parser;

use log::trace;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use xvc_logging::{XvcOutputSender, output};
use xvc_walker::{IgnoreRules, MatchResult, WalkOptions, build_ignore_patterns};

// DIFFERENCES from DVC
// merged --all and --details, they are the same now
//
// Like `git check-ignore`, the command fails with [crate::Error::NoPathIgnored] (exit status 1)
// when paths are checked and none of them is ignored.

#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command()]
/// Check whether xvcignore files ignore a path in an XVC repository
pub struct CheckIgnoreCLI {
    #[arg(
        long,
        default_value = XVCIGNORE_FILENAME,
    )]
    /// Filename that contains ignore rules
    ///
    /// This can be set to .gitignore to test whether Git and Xvc work the same way.
    ignore_filename: String,

    #[arg(value_hint=clap::ValueHint::AnyPath)]
    /// Targets to check.
    /// If no targets are provided, they are read from stdin.
    targets: Vec<String>,
}

/// # `xvc check_ignore`
///
/// Check whether paths are ignored by Xvc or not.
///
/// ## CLI usage
///
/// ## API Usage
///
/// ### Arguments
///
/// ## Errors
pub fn cmd_check_ignore<R: BufRead>(
    input: R,
    output_snd: &XvcOutputSender,
    xvc_root: &XvcRoot,
    opts: CheckIgnoreCLI,
) -> Result<()> {
    let current_dir = xvc_root.current_dir();
    let walk_options = WalkOptions {
        ignore_filename: Some(opts.ignore_filename.clone()),
        include_dirs: true,
    };

    let ignore_rules = build_ignore_patterns(
        COMMON_IGNORE_PATTERNS,
        xvc_root,
        &walk_options.ignore_filename.unwrap_or_default(),
    )?;

    let (checked, ignored) = if !opts.targets.is_empty() {
        let xvc_paths = opts
            .targets
            .iter()
            .map(|p| XvcPath::new(xvc_root, current_dir, &PathBuf::from(p)))
            .collect::<Result<Vec<XvcPath>>>()?;
        check_ignore_paths(xvc_root, &ignore_rules, &xvc_paths)?
    } else {
        check_ignore_stdin(input, output_snd, xvc_root, &ignore_rules)?
    };

    if checked > 0 && ignored == 0 {
        Err(crate::Error::NoPathIgnored)
    } else {
        Ok(())
    }
}

fn check_ignore_stdin<R: BufRead>(
    input: R,
    output_snd: &XvcOutputSender,
    xvc_root: &XvcRoot,
    ignore_rules: &IgnoreRules,
) -> Result<(usize, usize)> {
    let current_dir = xvc_root.current_dir();
    let mut buffer = String::new();
    let mut checked = 0;
    let mut ignored = 0;
    let lines_iter = input.lines();
    lines_iter
        .map_while(|line| {
            if let Ok(line) = line {
                XvcPath::new(xvc_root, current_dir, &PathBuf::from(line)).ok()
            } else {
                None
            }
        })
        .for_each(|xvc_path| {
            let absolute_path = xvc_path.to_absolute_path(xvc_root);
            let (res, is_ignored) = check_ignore_line(ignore_rules, &absolute_path);
            checked += 1;
            if is_ignored {
                ignored += 1;
            }
            if !res.trim().is_empty() {
                output!(output_snd, "{}", res);
            }
            buffer.clear();
        });
    Ok((checked, ignored))
}

fn check_ignore_paths(
    xvc_root: &XvcRoot,
    ignore_rules: &IgnoreRules,
    xvc_paths: &[XvcPath],
) -> Result<(usize, usize)> {
    let mut ignored = 0;
    for path in xvc_paths {
        let absolute_path = path.to_absolute_path(xvc_root);
        let (output, is_ignored) = check_ignore_line(ignore_rules, &absolute_path);
        if is_ignored {
            ignored += 1;
        }
        trace!("output: {}", output);
        println!("{}", output)
    }
    Ok((xvc_paths.len(), ignored))
}

/// Check whether the records match to the full_path. It reports the details if
/// set true. Non_matching inverts the reporting.
/// Returns the line to print and whether the path is ignored.
fn check_ignore_line(ignore_rules: &IgnoreRules, absolute_path: &Path) -> (String, bool) {
    match ignore_rules.check(absolute_path) {
        MatchResult::NoMatch => (
            format!("[NO MATCH] {}", absolute_path.to_string_lossy()),
            false,
        ),
        MatchResult::Ignore => (
            format!("[IGNORE] {}", absolute_path.to_string_lossy()),
            true,
        ),
        MatchResult::Whitelist => (
            format!("[WHITELIST] {}", absolute_path.to_string_lossy()),
            false,
        ),
    }
}
