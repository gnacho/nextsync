//! First-sync safety checks and stale artifact cleanup (issue #35).
//!
//! Before the first reconciliation of a folder the app must warn about
//! merges (both sides carry files) and about folders that were synchronized
//! before (engine journal files at the top of the tree), and it must not
//! let hidden journal artifacts pile up when the user opts for a fresh
//! start: they go to the system trash instead of lingering.

use std::path::{Path, PathBuf};

use gio::prelude::*;

use crate::core::delete_guard::is_sync_database_name;
use crate::core::exclusions::ExclusionMatcher;

/// Whether a file name is a journal left by `nextcloudcmd` (see
/// [`is_sync_database_name`]) or `opencloudcmd`. These go to the trash on a
/// fresh start, so a shared prefix is not enough: `.sync-exclude.lst` and
/// Syncthing's `.syncthing.*.tmp` belong to others.
pub fn is_stale_sync_artifact(name: &str) -> bool {
    is_sync_database_name(name)
        || name
            .strip_prefix(".sync_journal.db")
            .is_some_and(|suffix| matches!(suffix, "" | "-wal" | "-shm" | "-journal"))
}

/// The stale engine artifacts at the top of a sync folder, sorted by name.
///
/// The folder root is inspected, where `nextcloudcmd` and `opencloudcmd`
/// write their journals, and the journal of the native engine (issue #371).
/// Missing/unreadable folders yield an empty list.
pub fn find_stale_sync_artifacts(root: &Path) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        })
        .filter(|entry| is_stale_sync_artifact(&entry.file_name().to_string_lossy()))
        .map(|entry| entry.path())
        .chain(Some(native_engine::journal_path(root)).filter(|path| path.is_file()))
        .collect();
    found.sort_by_key(|path| path.file_name().unwrap_or_default().to_owned());
    found
}

/// The stale artifacts of a local root, as paths relative to it.
pub fn stale_artifact_names(root: &Path) -> Vec<String> {
    find_stale_sync_artifacts(root)
        .iter()
        .filter_map(|path| path.strip_prefix(root).ok())
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

/// Move the stale artifacts of a folder to the system trash (`gio::File::trash`).
///
/// The gio call is synchronous; it is a handful of small local files, so it
/// runs wherever the user confirms the fresh start. The returned count is
/// the number of files actually moved to the trash. A file that cannot be
/// trashed simply stays in place: the operation is best effort and never
/// destructive.
pub fn trash_stale_artifacts(root: &Path) -> usize {
    let artifacts = find_stale_sync_artifacts(root);
    let mut trashed = 0;
    for artifact in artifacts {
        let file = gio::File::for_path(&artifact);
        // Not every filesystem has a trash. The native journal must not be
        // read again after a fresh start, so it is at least renamed.
        if file.trash(None::<&gio::Cancellable>).is_ok()
            || (artifact == native_engine::journal_path(root)
                && native_engine::db::set_aside(&artifact).unwrap_or(false))
        {
            trashed += 1;
        }
    }
    let journal = native_engine::journal_path(root);
    if let Err(error) = native_engine::db::forget_synced(&journal) {
        eprintln!("{}: {error}", journal.display());
    }
    trashed
}

/// Whether a local folder exists and is empty; unreadable folders count as
/// non-empty (mirrors the Python `_local_folder_is_empty`).
pub fn local_folder_is_empty(local_root: &str) -> bool {
    match std::fs::read_dir(crate::storage::config::expanduser(local_root)) {
        Ok(entries) => {
            // The journal of an earlier sync is no file of the user (#505).
            let matcher = ExclusionMatcher::new([""; 0], true);
            !entries.into_iter().any(|entry| {
                entry.map_or(true, |entry| {
                    let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
                    !matcher.excludes(&entry.file_name().to_string_lossy(), is_dir)
                })
            })
        }
        Err(_) => false,
    }
}

/// What the app knows about a folder right before its first sync.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FirstSyncFacts {
    /// Whether every local root is empty (unreadable counts as non-empty).
    pub local_empty: bool,
    /// Whether the remote tree is empty; `None` when the probe could not
    /// tell (no credentials, unknown provider, probe failure).
    pub remote_empty: Option<bool>,
    /// Estimated remote size in bytes; `None` when unknown (issue #36).
    pub remote_size: Option<u64>,
    /// The engine journals found in the local roots, relative to them.
    pub journal_names: Vec<String>,
}

/// What the server said about one remote folder: whether it has entries, and
/// its size when known. `None` when it could not be checked.
pub type RemoteCheck = Option<(bool, Option<u64>)>;

/// The `remote_empty` and `remote_size` facts of several folders together
/// (issue #404). Any folder with files makes the whole not empty, and any
/// unchecked one keeps it from counting as empty. Unknown sizes are left out.
pub fn combine_remote_checks(checks: &[RemoteCheck]) -> (Option<bool>, Option<u64>) {
    let remote_empty = if checks
        .iter()
        .flatten()
        .any(|(has_children, _)| *has_children)
    {
        Some(false)
    } else if checks.contains(&None) {
        None
    } else {
        Some(true)
    };
    let remote_size = checks
        .iter()
        .flatten()
        .filter_map(|(_, size)| *size)
        .reduce(u64::saturating_add);
    (remote_empty, remote_size)
}

/// A blocking warning the first-sync review must surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstSyncWarning {
    /// Both sides carry files and they will be merged (issue #35).
    Merge,
    /// The local side carries files and the remote one is unknown (issue #404).
    MaybeMerge,
    /// The folder was synchronized before (journals found, issue #35).
    PreviouslySynced,
    /// The remote tree exceeds the confirmation threshold (issue #36).
    Oversized,
}

/// The warnings a first-sync review dialog must show for these facts.
///
/// `threshold_bytes` is the folder-size confirmation threshold (`None` or
/// zero disables the size check, like a `0` MiB setting).
pub fn first_sync_warnings(
    facts: &FirstSyncFacts,
    threshold_bytes: Option<u64>,
) -> Vec<FirstSyncWarning> {
    let mut warnings = Vec::new();
    if !facts.local_empty {
        match facts.remote_empty {
            Some(false) => warnings.push(FirstSyncWarning::Merge),
            None => warnings.push(FirstSyncWarning::MaybeMerge),
            Some(true) => {}
        }
    }
    if !facts.journal_names.is_empty() {
        warnings.push(FirstSyncWarning::PreviouslySynced);
    }
    if let (Some(threshold), Some(size)) = (threshold_bytes, facts.remote_size) {
        if threshold > 0 && size > threshold {
            warnings.push(FirstSyncWarning::Oversized);
        }
    }
    warnings
}

/// Whether the facts require a blocking review before starting.
pub fn review_required(facts: &FirstSyncFacts, threshold_bytes: Option<u64>) -> bool {
    !first_sync_warnings(facts, threshold_bytes).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write(base: &Path, name: &str) {
        std::fs::write(base.join(name), "x").expect("write");
    }

    #[test]
    fn stale_artifact_names_cover_journals_and_side_files() {
        assert!(is_stale_sync_artifact(".sync_abc.db"));
        assert!(is_stale_sync_artifact("._sync_abc.db"));
        assert!(is_stale_sync_artifact(".sync_abc.db-wal"));
        assert!(is_stale_sync_artifact(".sync_journal.db"));
        assert!(is_stale_sync_artifact(".sync_journal.db-shm"));
        assert!(!is_stale_sync_artifact("notes.txt"));
        assert!(!is_stale_sync_artifact(".gitignore"));
        // User files that merely contain "sync" stay untouched.
        assert!(!is_stale_sync_artifact("synced-report.pdf"));
    }

    /// Issue #427.
    #[test]
    fn files_of_other_tools_are_left_alone() {
        let dir = tempdir().expect("tempdir");
        for name in [
            ".sync-exclude.lst",
            ".syncthing.report.odt.tmp",
            ".syncignore",
            "._sync notes.txt",
            ".-sync_abc.db",
            ".sync_journal",
            ".sync_journal.db.bak",
            "sync_clients.db",
        ] {
            write(dir.path(), name);
        }
        assert_eq!(stale_artifact_names(dir.path()), [""; 0]);
    }

    #[test]
    fn find_stale_sync_artifacts_reads_only_the_folder_root() {
        let dir = tempdir().expect("tempdir");
        write(dir.path(), "keep.txt");
        write(dir.path(), ".sync_1.db");
        write(dir.path(), "._sync_2.db");
        std::fs::create_dir_all(dir.path().join("sub")).expect("mkdir");
        write(&dir.path().join("sub"), ".sync_3.db");
        let names = stale_artifact_names(dir.path());
        assert_eq!(names, ["._sync_2.db", ".sync_1.db"]);
        assert!(find_stale_sync_artifacts(Path::new("/nonexistent-artifacts")).is_empty());
    }

    #[test]
    fn warnings_cover_merge_and_previous_sync() {
        let quiet = FirstSyncFacts {
            local_empty: true,
            remote_empty: Some(true),
            remote_size: None,
            journal_names: Vec::new(),
        };
        assert_eq!(first_sync_warnings(&quiet, None), Vec::new());
        assert!(!review_required(&quiet, None));

        let download = FirstSyncFacts {
            local_empty: true,
            remote_empty: Some(false),
            remote_size: None,
            journal_names: Vec::new(),
        };
        assert_eq!(first_sync_warnings(&download, None), Vec::new());

        let merge = FirstSyncFacts {
            local_empty: false,
            remote_empty: Some(false),
            remote_size: None,
            journal_names: Vec::new(),
        };
        assert_eq!(first_sync_warnings(&merge, None), [FirstSyncWarning::Merge]);
        assert!(review_required(&merge, None));

        // An unknown remote may hold files too (issue #404)…
        let unknown = FirstSyncFacts {
            local_empty: false,
            remote_empty: None,
            remote_size: None,
            journal_names: Vec::new(),
        };
        assert_eq!(
            first_sync_warnings(&unknown, None),
            [FirstSyncWarning::MaybeMerge]
        );

        // …but journals always demand a review.
        let reused = FirstSyncFacts {
            local_empty: true,
            remote_empty: Some(true),
            remote_size: None,
            journal_names: vec![".sync_1.db".to_string()],
        };
        assert_eq!(
            first_sync_warnings(&reused, None),
            [FirstSyncWarning::PreviouslySynced]
        );
        assert!(review_required(&reused, None));
    }

    #[test]
    fn remote_checks_combine_to_the_worst_case() {
        let empty = Some((false, Some(0)));
        let full = Some((true, Some(5)));
        for (checks, expected) in [
            (vec![empty, empty], (Some(true), Some(0))),
            (vec![empty, full, full], (Some(false), Some(10))),
            (vec![full, None], (Some(false), Some(5))),
            (vec![empty, None], (None, Some(0))),
            (vec![Some((true, None)), full], (Some(false), Some(5))),
            (vec![None], (None, None)),
        ] {
            assert_eq!(combine_remote_checks(&checks), expected, "{checks:?}");
        }
    }

    #[test]
    fn oversized_remote_size_warns_above_the_threshold() {
        let facts = |size: Option<u64>| FirstSyncFacts {
            local_empty: true,
            remote_empty: Some(false),
            remote_size: size,
            journal_names: Vec::new(),
        };
        let threshold = Some(500_u64 * 1024 * 1024);
        assert_eq!(
            first_sync_warnings(&facts(Some(600 * 1024 * 1024)), threshold),
            [FirstSyncWarning::Oversized]
        );
        // At or below the threshold, unknown size, or a disabled threshold
        // (0 bytes / None) stay quiet.
        assert_eq!(
            first_sync_warnings(&facts(Some(500 * 1024 * 1024)), threshold),
            Vec::new()
        );
        assert_eq!(first_sync_warnings(&facts(None), threshold), Vec::new());
        assert_eq!(
            first_sync_warnings(&facts(Some(u64::MAX)), Some(0)),
            Vec::new()
        );
        assert_eq!(
            first_sync_warnings(&facts(Some(u64::MAX)), None),
            Vec::new()
        );
    }

    /// Issue #371: the native engine keeps its journal in a directory.
    #[test]
    fn the_native_journal_counts_as_previous_sync_and_can_be_dropped() {
        let dir = tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join(".nextsync")).expect("mkdir");
        write(&dir.path().join(".nextsync"), "state.db");
        write(dir.path(), "keep.txt");
        assert_eq!(stale_artifact_names(dir.path()), [".nextsync/state.db"]);

        assert_eq!(trash_stale_artifacts(dir.path()), 1);

        assert!(!dir.path().join(".nextsync/state.db").exists());
        assert!(dir.path().join("keep.txt").is_file());
        assert!(stale_artifact_names(dir.path()).is_empty());
    }

    /// Issue #485: after a fresh start the engine must not miss the journal,
    /// whether it went to the trash or was already gone.
    #[test]
    fn a_fresh_start_forgets_that_the_folder_was_synchronized() {
        for journal in [true, false] {
            let dir = tempdir().expect("tempdir");
            let state = dir.path().join(".nextsync");
            std::fs::create_dir(&state).expect("mkdir");
            write(&state, "state.db");
            let path = native_engine::journal_path(dir.path());
            native_engine::StateDb::mark_synced(&path, "remote").expect("mark");
            if !journal {
                std::fs::remove_file(&path).expect("remove");
            }
            assert!(state.join("state.db.synced").is_file());

            trash_stale_artifacts(dir.path());

            assert!(!state.join("state.db").exists());
            assert!(!state.join("state.db.synced").exists());
        }
    }
}
