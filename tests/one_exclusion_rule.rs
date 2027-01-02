//! The same paths through everything that scans a synchronized folder: all of
//! them leave out exactly what the engine leaves out (#384, #505).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::SystemTime;

use native_engine::db::{DbEntry, StateDb};
use native_engine::engine::accept_remote_entry;
use native_engine::local::scan_local;
use native_engine::{EngineConfig, Provider};
use nextsync::core::conflict_files::find_conflicts;
use nextsync::core::delete_guard::{
    scan_known_files, scan_local_files_with_meta, DeleteGuard, DeleteGuardManifest, ManifestFile,
};
use nextsync::core::exclusions::ExclusionMatcher;
use nextsync::core::pending_changes::{pending_for_folder, scan_local_files_with_times};
use nextsync::core::watcher::classify_event;
use nextsync::storage::config::{
    folder_fingerprint, AccountConfig, DeleteGuardConfig, FolderConfig, SyncConfig,
};
use nextsync::ui::folder_status::local_tree_size;
use notify::event::{DataChange, ModifyKind, RenameMode};
use notify::{Event, EventKind};

const COPY: &str = "x (Nextcloud conflicted copy 2026-08-11).txt";

fn sync_config(hidden: bool, patterns: &[&str], enabled: bool) -> SyncConfig {
    SyncConfig {
        sync_hidden_files: hidden,
        exclude_patterns: patterns.iter().map(|p| p.to_string()).collect(),
        exclude_patterns_enabled: enabled,
        ..SyncConfig::default()
    }
}

/// Every file of the tree, and whether it is in scope with these settings.
struct Case {
    sync: SyncConfig,
    files: &'static [(&'static str, bool)],
}

fn cases() -> Vec<Case> {
    let case = |sync, files| Case { sync, files };
    vec![
        case(
            sync_config(false, &[], true),
            &[
                ("a", true),
                (".h", false),
                (".d/a", false),
                ("docs/.h", false),
                ("docs/.d/sub/a", false),
                ("docs/a.b", true),
                ("docs/..c", false),
            ],
        ),
        case(
            sync_config(true, &[], true),
            &[
                (".h", true),
                (".d/a", true),
                // Never, whatever the settings say.
                (".nextsync/state.db", false),
                (".nextsync/state.db-wal", false),
                ("sub/.nextsync/state.db", false),
                (".nextsync.txt", true),
                ("a.part", false),
                ("docs/a.part.ranges", false),
                ("docs/a.part.etag", false),
                // Only the files of a download have that name.
                ("folder.part/a", true),
                ("a.partial", true),
                (".sync_0123abc.db", false),
                ("docs/._sync_0123abc.db-wal", false),
                (".sync_clients.db", true),
            ],
        ),
        case(
            sync_config(true, &["*.tmp", "b?g", "log[0-9]", "n[!o]t", "build"], true),
            &[
                ("a.tmp", false),
                ("docs/a.tmp", false),
                ("a.TMP", true),
                ("a.tmp2", true),
                ("dir.tmp/a", false),
                ("bug", false),
                ("bg", true),
                ("BUG", true),
                ("log1", false),
                ("docs/log1", false),
                ("logs", true),
                ("net", false),
                ("not", true),
                ("build/a", false),
                ("build/sub/a", false),
                ("docs/build/a", false),
                ("Build/a", true),
                ("rebuild/a", true),
            ],
        ),
        // A star stays within one name.
        case(
            sync_config(true, &["d*a"], true),
            &[("docs/b/a", true), ("docs/da", false), ("da", false)],
        ),
        // Too broad to be used, or switched off.
        case(
            sync_config(true, &["*", "docs/a"], true),
            &[("a", true), ("docs/a", true)],
        ),
        case(sync_config(true, &["*.tmp"], false), &[("a.tmp", true)]),
    ]
}

fn write(root: &Path, rel: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "x").unwrap();
}

fn names(files: impl IntoIterator<Item = String>) -> BTreeSet<String> {
    files.into_iter().collect()
}

fn paths(files: &[ManifestFile]) -> BTreeSet<String> {
    files.iter().map(|file| file.path.clone()).collect()
}

fn engine(root: &Path, matcher: &ExclusionMatcher) -> EngineConfig {
    let mut cfg = EngineConfig::new(Provider::Nextcloud, "http://x", "u", "p", root, "");
    cfg.sync_hidden_files = matcher.syncs_hidden_files();
    cfg.exclude_patterns = matcher.active_patterns().to_vec();
    cfg
}

#[test]
fn every_scan_leaves_out_the_same() {
    for (n, case) in cases().into_iter().enumerate() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let mut wanted = BTreeSet::new();
        for (rel, in_scope) in case.files {
            write(root, rel);
            if *in_scope {
                wanted.insert(rel.to_string());
            }
        }
        let matcher = ExclusionMatcher::for_sync(&case.sync);
        let cfg = engine(root, &matcher);

        let found = scan_local(root, &cfg).unwrap();
        let found = found.into_iter().filter(|e| !e.is_dir).map(|e| e.rel);
        assert_eq!(names(found), wanted, "engine, case {n}");
        let listed = case.files.iter().map(|(rel, _)| rel.to_string());
        let listed = listed.filter(|rel| accept_remote_entry(rel, false, &cfg));
        assert_eq!(names(listed), wanted, "listing, case {n}");

        let guard = scan_local_files_with_meta(root, &matcher);
        assert_eq!(paths(&guard), wanted, "deletion guard, case {n}");
        let known = scan_known_files(root, &matcher);
        assert_eq!(paths(&known), wanted, "known files, case {n}");
        let pending = scan_local_files_with_times(root, &matcher);
        let pending = pending.into_iter().map(|(path, _)| path);
        assert_eq!(names(pending), wanted, "pending changes, case {n}");
        let size = local_tree_size(root, &matcher);
        assert_eq!(size, wanted.len() as u64, "used space, case {n}");
        let noticed = case.files.iter().map(|(rel, _)| rel.to_string());
        let noticed = noticed.filter(|rel| {
            let kind = EventKind::Modify(ModifyKind::Data(DataChange::Any));
            let event = Event::new(kind).add_path(root.join(rel));
            classify_event(&event, &matcher, root).is_some()
        });
        assert_eq!(names(noticed), wanted, "watcher, case {n}");

        // A conflicted copy next to every file shares the fate of its folder.
        let mut copies = BTreeSet::new();
        for (rel, _) in case.files {
            let copy = Path::new(rel).with_file_name(COPY);
            let copy = copy.to_str().unwrap();
            write(root, copy);
            if accept_remote_entry(copy, false, &cfg) {
                copies.insert(copy.to_string());
            }
        }
        let found = find_conflicts(root, &matcher);
        let found = found.iter().map(|c| c.path.strip_prefix(root).unwrap());
        let found = found.map(|path| path.to_str().unwrap().to_string());
        assert_eq!(names(found), copies, "conflicts, case {n}");
    }
}

/// Names that cannot travel (#451) are in scope, but nobody lists them as
/// files to send.
#[test]
fn names_that_cannot_travel_are_listed_by_nobody() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "a");
    for name in [&b"a\xf1o"[..], b"a\\o"] {
        std::fs::write(root.join(OsStr::from_bytes(name)), "x").unwrap();
    }
    std::fs::create_dir(root.join(OsStr::from_bytes(b"d\xf1"))).unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"d\xf1/in")), "x").unwrap();
    let matcher = ExclusionMatcher::for_sync(&sync_config(false, &[], true));
    let wanted = names(["a".to_string()]);
    let found = scan_local(root, &engine(root, &matcher)).unwrap();
    assert_eq!(names(found.into_iter().map(|e| e.rel)), wanted);
    assert_eq!(paths(&scan_known_files(root, &matcher)), wanted);
    let pending = scan_local_files_with_times(root, &matcher);
    assert_eq!(names(pending.into_iter().map(|(path, _)| path)), wanted);
}

struct Folder {
    root: tempfile::TempDir,
    state: tempfile::TempDir,
}

impl Folder {
    /// A folder whose baseline was written by a version that counted all this.
    fn with_baseline(files: &[&str]) -> Self {
        let folder = Self {
            root: tempfile::tempdir().unwrap(),
            state: tempfile::tempdir().unwrap(),
        };
        for rel in files {
            write(folder.root.path(), rel);
        }
        let files: Vec<ManifestFile> = files
            .iter()
            .map(|rel| ManifestFile {
                path: rel.to_string(),
                size: 1,
                mtime: 1,
            })
            .collect();
        folder
            .manifest()
            .save("test", folder.root.path(), &files)
            .unwrap();
        folder
    }

    fn manifest(&self) -> DeleteGuardManifest {
        DeleteGuardManifest::new(self.state.path().join("manifest.json"))
    }

    fn guard(&self, sync: &SyncConfig) -> DeleteGuard {
        let config = DeleteGuardConfig {
            enabled: true,
            count_threshold: 1,
            percent_threshold: 1,
        };
        DeleteGuard::new(
            "test".into(),
            self.root.path(),
            ExclusionMatcher::for_sync(sync),
            config,
            self.manifest(),
        )
    }

    fn baseline(&self) -> BTreeSet<String> {
        paths(&self.manifest().load().unwrap().files)
    }
}

/// One missing file is already an alert here, so nothing goes unnoticed.
#[test]
fn a_baseline_with_what_is_out_of_scope_raises_no_alert() {
    let folder = Folder::with_baseline(&[
        "a",
        ".nextsync/state.db",
        ".nextsync/state.db-wal",
        "docs/b.part",
        "docs/b.part.ranges",
        "docs/b.part.etag",
        ".h",
        "build/x",
    ]);
    let sync = sync_config(false, &["build"], true);
    let root = folder.root.path();
    for gone in ["docs/b.part", "docs/b.part.ranges", "docs/b.part.etag"] {
        std::fs::remove_file(root.join(gone)).unwrap();
    }
    std::fs::remove_dir_all(root.join(".nextsync")).unwrap();
    drop(StateDb::open(&root.join(".nextsync/state.db")).unwrap());
    let guard = folder.guard(&sync);
    assert!(guard.check().is_none());
    assert!(guard.record_current());
    assert_eq!(folder.baseline(), names(["a".to_string()]));

    std::fs::remove_file(root.join("a")).unwrap();
    let alert = guard.check().expect("a real deletion still counts");
    assert_eq!(alert.missing_paths, ["a"]);
    assert_eq!((alert.previous_count, alert.current_count), (1, 0));
}

/// Both ways, with the files there and with the files gone.
#[test]
fn a_change_of_filters_is_no_deletion_for_the_guard() {
    let wide = sync_config(true, &[], true);
    let narrow = sync_config(false, &["*.tmp"], true);
    for gone in [false, true] {
        let folder = Folder::with_baseline(&["a", ".h", "b.tmp", "docs/.h"]);
        assert!(folder.guard(&wide).check().is_none());
        let guard = folder.guard(&narrow);
        assert!(guard.check().is_none(), "{gone}");
        assert!(guard.record_current());
        if gone {
            for rel in [".h", "b.tmp", "docs/.h"] {
                std::fs::remove_file(folder.root.path().join(rel)).unwrap();
            }
        }
        assert!(guard.check().is_none(), "{gone}");
        assert!(folder.guard(&wide).check().is_none(), "{gone}");
    }
}

/// The journal stands in for the baseline after a rescan.
#[test]
fn journal_rows_out_of_scope_raise_no_alert() {
    let folder = Folder::with_baseline(&["a"]);
    let root = folder.root.path();
    let db = StateDb::open(&root.join(".nextsync/state.db")).unwrap();
    for path in ["a", ".h", "build/x", ".nextsync/state.db-shm"] {
        db.upsert(&DbEntry {
            path: path.into(),
            is_dir: false,
            size: 1,
            mtime: 1,
            etag: "e".into(),
            fileid: None,
            inode: 0,
        })
        .unwrap();
    }
    drop(db);
    let guard = folder.guard(&sync_config(false, &["build"], true));
    guard.restore_from_server().unwrap();
    assert!(guard.check().is_none());
    assert!(guard.record_current());
    assert_eq!(folder.baseline(), names(["a".to_string()]));
}

/// Nothing is pending because of what the engine never sends.
#[test]
fn pending_changes_follow_the_filters_of_the_account() {
    let state = tempfile::tempdir().unwrap();
    std::env::set_var("XDG_STATE_HOME", state.path());
    let root = tempfile::tempdir().unwrap();
    let files = ["a", ".h", "build/x", ".nextsync/state.db", "b.part"];
    for rel in files {
        write(root.path(), rel);
    }
    let folder = FolderConfig {
        id: "one-rule".into(),
        local_root: root.path().to_string_lossy().into_owned(),
        remote_path: "/one-rule".into(),
        space_id: None,
        size_confirmed: false,
    };
    let account = AccountConfig {
        id: "one-rule".into(),
        server_url: "https://one-rule.example".into(),
        login_name: "user".into(),
        sync: sync_config(false, &["build"], true),
        ..AccountConfig::default()
    };
    let key = (
        &account.server_url,
        &account.login_name,
        &folder.local_root,
        &folder.remote_path,
    );
    assert_eq!(pending_for_folder(&account, &folder).0.created, ["a"]);

    // A baseline of an earlier version, with files that are gone since.
    let manifest = DeleteGuardManifest::for_folder(key.0, key.1, key.2, key.3);
    let old: Vec<ManifestFile> = files
        .into_iter()
        .chain([".gone", "build/gone", "c.part"])
        .map(|rel| ManifestFile {
            path: rel.to_string(),
            size: 1,
            mtime: 1,
        })
        .collect();
    let fingerprint = folder_fingerprint(key.0, key.1, key.2, key.3);
    let past = SystemTime::now() - std::time::Duration::from_secs(60);
    let a = std::fs::File::options()
        .write(true)
        .open(root.path().join("a"));
    a.unwrap().set_modified(past).unwrap();
    manifest.save(&fingerprint, root.path(), &old).unwrap();
    let (changes, had_baseline) = pending_for_folder(&account, &folder);
    assert!(had_baseline);
    assert!(changes.is_empty(), "{changes:?}");
}

/// Only files are left out for being called like an unfinished download, so a
/// folder that gets that name still starts a sync.
#[test]
fn the_watcher_tells_folders_from_files() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    std::fs::create_dir(root.join("folder.part")).unwrap();
    write(root, "file.part");
    let matcher = ExclusionMatcher::for_sync(&sync_config(false, &[], true));
    let noticed = |rel: &str| {
        let kind = EventKind::Modify(ModifyKind::Name(RenameMode::To));
        let event = Event::new(kind).add_path(root.join(rel));
        classify_event(&event, &matcher, root).is_some()
    };
    assert!(noticed("folder.part"));
    assert!(!noticed("file.part"));
}
