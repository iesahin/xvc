//! Ignore patterns for a directory and its child directories.
use crate::{Result, Source};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::pattern::{MatchResult, PathKind, Pattern};
use rayon::prelude::*;

use fast_glob::glob_match;
use xvc_logging::watch;

/// Complete set of ignore rules for a directory and its child directories.
#[derive(Debug, Clone)]
pub struct IgnoreRules {
    /// The root of the ignore rules.
    /// Typically this is the root directory of Git or Xvc repository.
    pub root: PathBuf,

    /// The name of the ignore file (e.g. `.xvcignore`, `.gitignore`) to be loaded for ignore rules.
    pub ignore_filename: Option<String>,

    /// All ignore patterns collected from ignore files or specified in code.
    pub ignore_patterns: Arc<RwLock<Vec<Pattern>>>,

    /// All whitelist patterns collected from ignore files or specified in code
    pub whitelist_patterns: Arc<RwLock<Vec<Pattern>>>,
}

/// IgnoreRules shared across threads.
pub type SharedIgnoreRules = Arc<RwLock<IgnoreRules>>;

impl IgnoreRules {
    /// An empty set of ignore rules that neither ignores nor whitelists any path.
    pub fn empty(dir: &Path, ignore_filename: Option<&str>) -> Self {
        IgnoreRules {
            root: PathBuf::from(dir),
            ignore_filename: ignore_filename.map(|s| s.to_string()),
            ignore_patterns: Arc::new(RwLock::new(Vec::<Pattern>::new())),
            whitelist_patterns: Arc::new(RwLock::new(Vec::<Pattern>::new())),
        }
    }

    /// Constructs a new `IgnoreRules` instance from a given set of global ignore patterns.
    pub fn from_global_patterns(
        ignore_root: &Path,
        ignore_filename: Option<&str>,
        given: &str,
    ) -> Self {
        let mut given_patterns = Vec::<Pattern>::new();
        // Add given patterns to ignore_patterns
        for line in given.lines() {
            let pattern = Pattern::new(Source::Global, line);
            given_patterns.push(pattern);
        }
        IgnoreRules::from_patterns(ignore_root, ignore_filename, given_patterns)
    }

    /// Constructs a new `IgnoreRules` instance from a vector of patterns and a root path.
    ///
    /// This function separates the patterns into ignore patterns and whitelist patterns
    /// based on their `PatternEffect`. It then stores these patterns and the root path
    /// in a new `IgnoreRules` instance.
    ///
    /// # Arguments
    ///
    /// * `patterns` - A vector of `Pattern` instances to be used for creating the `IgnoreRules`.
    /// * `ignore_root` - A reference to the root path for the ignore rules.
    ///
    /// # Returns
    ///
    /// A new `IgnoreRules` instance containing the given patterns and root path.
    pub fn from_patterns(
        ignore_root: &Path,
        ignore_filename: Option<&str>,
        mut patterns: Vec<Pattern>,
    ) -> Self {
        let mut ignore_patterns = Vec::new();
        let mut whitelist_patterns = Vec::new();
        patterns
            .drain(0..patterns.len())
            .for_each(|pattern| match pattern.effect {
                crate::PatternEffect::Ignore => ignore_patterns.push(pattern),
                crate::PatternEffect::Whitelist => whitelist_patterns.push(pattern),
            });
        IgnoreRules {
            root: PathBuf::from(ignore_root),
            ignore_filename: ignore_filename.map(|s| s.to_string()),
            ignore_patterns: Arc::new(RwLock::new(ignore_patterns)),
            whitelist_patterns: Arc::new(RwLock::new(whitelist_patterns)),
        }
    }

    /// Checks if a given path matches any of the whitelist or ignore patterns.
    ///
    /// The function first checks if the path matches any of the whitelist patterns.
    /// If a match is found, it returns `MatchResult::Whitelist`.
    ///
    /// If the path does not match any of the whitelist patterns, the function then checks
    /// if the path matches any of the ignore patterns. If a match is found, it returns
    /// `MatchResult::Ignore`.
    ///
    /// If the path does not match any of the whitelist or ignore patterns, the function
    /// returns `MatchResult::NoMatch`.
    ///
    /// # Arguments
    ///
    /// * `path` - A reference to the path to check.
    ///
    /// # Returns
    ///
    /// * `MatchResult::Whitelist` if the path matches a whitelist pattern.
    /// * `MatchResult::Ignore` if the path matches an ignore pattern.
    /// * `MatchResult::NoMatch` if the path does not match any pattern.
    pub fn check(&self, path: &Path) -> MatchResult {
        let is_abs = path.is_absolute();
        // strip_prefix eats the final slash, and ends_with behave differently than str, so we work
        // around here
        let path_str = path.to_string_lossy();
        let final_slash = path_str.ends_with('/');

        let path = if is_abs {
            if final_slash {
                format!(
                    "/{}/",
                    path.strip_prefix(&self.root)
                        .expect("path must be within root")
                        .to_string_lossy()
                )
            } else {
                format!(
                    "/{}",
                    path.strip_prefix(&self.root)
                        .expect("path must be within root")
                        .to_string_lossy()
                )
            }
        } else {
            path_str.to_string()
        };

        let whitelisted = {
            let whitelist_patterns = self.whitelist_patterns.read().unwrap();
            whitelist_patterns
                .par_iter()
                .find_any(|pattern| glob_match(&pattern.glob, &path))
                .is_some()
        };

        if whitelisted {
            // As in Git, a file can't be re-included if one of its parent directories is
            // excluded.
            if self.has_excluded_parent(&path) {
                return MatchResult::Ignore;
            }
            return MatchResult::Whitelist;
        }

        {
            let ignore_patterns = self.ignore_patterns.read().unwrap();
            if let Some(p) = ignore_patterns
                .par_iter()
                .find_any(|pattern| glob_match(&pattern.glob, &path))
            {
                watch!(p);
                return MatchResult::Ignore;
            }
        }

        MatchResult::NoMatch
    }

    /// Whether a parent directory of `path` (in the form `check` uses internally) is ignored and
    /// not whitelisted itself.
    fn has_excluded_parent(&self, path: &str) -> bool {
        let trimmed = path.trim_end_matches('/');
        let ignore_patterns = self.ignore_patterns.read().unwrap();
        let whitelist_patterns = self.whitelist_patterns.read().unwrap();
        trimmed
            .match_indices('/')
            .map(|(i, _)| &trimmed[..=i])
            // The root itself is not a parent we can ignore
            .filter(|dir| *dir != "/")
            .any(|dir| {
                let dir_no_slash = &dir[..dir.len() - 1];
                // Directory patterns end with `/**` and match `dir/`. Others are matched against
                // the directory name, so that `dir/*` doesn't count as excluding `dir` itself.
                let matches = |pattern: &Pattern| match pattern.path_kind {
                    PathKind::Directory => glob_match(&pattern.glob, dir),
                    PathKind::Any => glob_match(&pattern.glob, dir_no_slash),
                };
                ignore_patterns.iter().any(matches) && !whitelist_patterns.iter().any(matches)
            })
    }

    /// Merges the ignore and whitelist patterns of another `IgnoreRules` instance into this one.
    ///
    /// This function locks the ignore and whitelist patterns of both `IgnoreRules` instances,
    /// drains the patterns from the other instance, and pushes them into this instance.
    /// The other instance is left empty after this operation.
    ///
    /// # Arguments
    ///
    /// * `other` - A reference to the other `IgnoreRules` instance to merge with.
    ///
    /// # Returns
    ///
    /// * `Ok(())` if the merge operation was successful.
    /// * `Err` if the merge operation failed.
    ///
    /// # Panics
    ///
    /// This function will panic if the roots of the two `IgnoreRules` instances are not equal.
    pub fn merge_with(&self, other: &IgnoreRules) -> Result<()> {
        assert_eq!(self.root, other.root);

        {
            let mut ignore_patterns = self.ignore_patterns.write().unwrap();
            let mut other_ignore_patterns = other.ignore_patterns.write().unwrap();
            let len = other_ignore_patterns.len();
            other_ignore_patterns
                .drain(0..len)
                .for_each(|p| ignore_patterns.push(p));
        }

        {
            let mut whitelist_patterns = self.whitelist_patterns.write().unwrap();
            let mut other_whitelist_patterns = other.whitelist_patterns.write().unwrap();
            let len = other_whitelist_patterns.len();
            other_whitelist_patterns
                .drain(0..len)
                .for_each(|p| whitelist_patterns.push(p));
        }

        Ok(())
    }
    /// Adds a list of patterns to the current ignore rules.
    ///
    /// # Arguments
    ///
    /// * `patterns` - A vector of patterns to be added to the ignore rules.
    pub fn add_patterns(&self, patterns: Vec<Pattern>) -> Result<()> {
        let other = IgnoreRules::from_patterns(&self.root, None, patterns);
        self.merge_with(&other)
    }
}
