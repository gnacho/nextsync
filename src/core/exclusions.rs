//! What the application leaves out of its own scans.
//!
//! The rule itself is the engine's ([`native_engine::scope`]), so the watcher,
//! the deletion guard, the pending changes and every other scan agree with the
//! sync (issue #384). Here it only gets the account's settings.
//!
//! Patterns are validated exactly like `exclusions.validate_pattern`: no path
//! separators, no `..`, and the three too-broad patterns (`*`, `.*`, `*.*`)
//! are rejected.

use std::path::{Path, PathBuf};

use native_engine::scope::Scope;

use crate::storage::config::{validate_pattern, SyncConfig, DEFAULT_PATTERNS};

/// The filters of an account, with its patterns validated.
///
/// `enabled = false` (the `exclude_patterns_enabled` switch) leaves the
/// patterns without effect.
#[derive(Debug, Clone)]
pub struct ExclusionMatcher {
    enabled: bool,
    patterns: Vec<String>,
    sync_hidden_files: bool,
}

impl ExclusionMatcher {
    /// The filters the engine gets for an account.
    pub fn for_sync(sync: &SyncConfig) -> Self {
        Self {
            sync_hidden_files: sync.sync_hidden_files,
            ..Self::new(&sync.exclude_patterns, sync.exclude_patterns_enabled)
        }
    }

    /// Build a matcher, validating every pattern (invalid ones are dropped).
    /// Hidden files are in scope.
    pub fn new(patterns: impl IntoIterator<Item = impl AsRef<str>>, enabled: bool) -> Self {
        let patterns = patterns
            .into_iter()
            .filter_map(|pattern| validate_pattern(pattern.as_ref()).ok())
            .collect();
        Self {
            enabled,
            patterns,
            sync_hidden_files: true,
        }
    }

    /// The default matcher used when the user has not configured patterns.
    pub fn defaults() -> Self {
        Self::new(DEFAULT_PATTERNS, true)
    }

    /// Whether any pattern was successfully validated.
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Number of validated patterns.
    pub fn len(&self) -> usize {
        self.patterns.len()
    }

    /// The patterns in force.
    pub fn active_patterns(&self) -> &[String] {
        if self.enabled {
            &self.patterns
        } else {
            &[]
        }
    }

    /// Whether hidden files are in scope.
    pub fn syncs_hidden_files(&self) -> bool {
        self.sync_hidden_files
    }

    /// Whether the engine leaves out `rel`, a path relative to the folder.
    pub fn excludes(&self, rel: &str, is_dir: bool) -> bool {
        Scope {
            sync_hidden_files: self.sync_hidden_files,
            patterns: self.active_patterns(),
        }
        .excludes(rel, is_dir)
    }

    /// The same for a path below `root`. Of any other path only the name counts.
    pub fn excludes_below(&self, root: &Path, path: &Path, is_dir: bool) -> bool {
        let rel = match path.strip_prefix(root) {
            Ok(rel) => rel.as_os_str(),
            Err(_) => path.file_name().unwrap_or_default(),
        };
        self.excludes(&rel.to_string_lossy(), is_dir)
    }

    /// Write the validated patterns to a `nextcloudcmd --exclude` file.
    ///
    /// Mirrors `exclusions.py::write_nextcloudcmd_file`: the engine consumes
    /// this file, so the watcher and the deletion guard must see exactly the
    /// same names. Returns `None` when the matcher is disabled or empty.
    pub fn write_nextcloudcmd_file(&self, destination: &Path) -> std::io::Result<Option<PathBuf>> {
        if !self.enabled || self.patterns.is_empty() {
            return Ok(None);
        }
        std::fs::write(destination, format!("{}\n", self.patterns.join("\n")))?;
        Ok(Some(destination.to_path_buf()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_exclude_disposable_files() {
        let matcher = ExclusionMatcher::defaults();
        assert!(matcher.excludes(".DS_Store", false));
        assert!(matcher.excludes("Thumbs.db", false));
        assert!(matcher.excludes("~$presentation.docx", false));
        assert!(matcher.excludes("draft.swp", false));
        assert!(matcher.excludes("draft.swo", false));
        assert!(matcher.excludes("backup~", false));
        assert!(matcher.excludes(".nextcloudsync.log", false));
        assert!(!matcher.excludes("report.pdf", false));
        assert!(!matcher.excludes("draft.swp2", false));
    }

    #[test]
    fn glob_supports_question_mark_and_classes() {
        let matcher = ExclusionMatcher::new(["file?.txt", "[ab]b.*", "log[0-9].txt"], true);
        assert!(matcher.excludes("file1.txt", false));
        assert!(matcher.excludes("fileA.txt", false));
        assert!(!matcher.excludes("file10.txt", false));
        assert!(matcher.excludes("ab.zip", false));
        assert!(matcher.excludes("bb.tar", false));
        assert!(!matcher.excludes("cb.tar", false));
        assert!(matcher.excludes("log3.txt", false));
        assert!(!matcher.excludes("log12.txt", false));
    }

    #[test]
    fn disabled_matcher_never_matches() {
        let matcher = ExclusionMatcher::new(["*.swp"], false);
        assert!(!matcher.excludes("x.swp", false));
    }

    #[test]
    fn paths_are_relative_to_the_folder() {
        let matcher = ExclusionMatcher::new(["*.tmp"], true);
        assert!(matcher.excludes_below(Path::new("/data"), Path::new("/data/sub/file.tmp"), false));
        assert!(!matcher.excludes_below(
            Path::new("/data.tmp"),
            Path::new("/data.tmp/file.txt"),
            false
        ));
    }

    #[test]
    fn invalid_patterns_are_dropped() {
        let matcher = ExclusionMatcher::new(["a/b", "*", "ok.tmp"], true);
        assert_eq!(matcher.len(), 1);
        assert!(matcher.excludes("ok.tmp", false));
        assert!(!matcher.excludes("x.tmp", false));
    }

    #[test]
    fn unclosed_class_treats_bracket_as_literal() {
        let matcher = ExclusionMatcher::new(["[.txt"], true);
        assert!(matcher.excludes("[.txt", false));
    }

    #[test]
    fn validate_pattern_rejects_the_python_forbidden_set() {
        for bad in ["*", ".*", "*.*", "a/b", "a\\b", "..foo", "", "a\0b"] {
            assert!(
                validate_pattern(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
        assert_eq!(validate_pattern(" *.tmp ").unwrap(), "*.tmp");
    }

    #[test]
    fn pattern_too_long_is_rejected() {
        use crate::storage::config::ConfigError;
        let long = format!("a{}", "b".repeat(260));
        let err = validate_pattern(&long).unwrap_err();
        assert_eq!(err, ConfigError::new("Pattern is invalid or too long."));
    }

    #[test]
    fn write_nextcloudcmd_file_writes_joined_patterns() {
        let dir = std::env::temp_dir();
        let file = dir.join("nextsync-exclude-test.lst");
        let matcher = ExclusionMatcher::new(["*.swp", "Thumbs.db"], true);
        let written = matcher.write_nextcloudcmd_file(&file).unwrap();
        assert_eq!(written.as_deref(), Some(file.as_path()));
        let content = std::fs::read_to_string(&file).unwrap();
        assert_eq!(content, "*.swp\nThumbs.db\n");
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn write_nextcloudcmd_file_returns_none_when_disabled_or_empty() {
        let dir = std::env::temp_dir();
        let file = dir.join("nextsync-exclude-none.lst");
        let disabled = ExclusionMatcher::new(["*.swp"], false);
        assert!(disabled.write_nextcloudcmd_file(&file).unwrap().is_none());
        let empty = ExclusionMatcher::new(std::iter::empty::<&str>(), true);
        assert!(empty.write_nextcloudcmd_file(&file).unwrap().is_none());
        assert!(!file.exists());
    }
}
