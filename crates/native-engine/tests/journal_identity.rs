//! A journal only describes the remote folder it was written for. Reused
//! against another one it must neither delete nor overwrite local files (#371).

mod support;

use native_engine::db::StateDb;
use native_engine::{CancelToken, Engine, EngineConfig, NullSink, Provider, SyncSummary};
use std::path::Path;
use support::Server;

fn config(server: &Server, root: &Path, remote: &str) -> EngineConfig {
    let mut cfg = EngineConfig::new(
        Provider::Nextcloud,
        server.url.clone(),
        "user",
        "secret",
        root,
        remote,
    );
    cfg.max_retries = 0;
    cfg
}

fn sync(server: &Server, root: &Path, remote: &str) -> SyncSummary {
    Engine::new(config(server, root, remote))
        .run(&NullSink, &CancelToken::new())
        .unwrap()
}

fn read(root: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(root.join(rel)).ok()
}

/// Contents of every file at the top of `root`.
fn contents(root: &Path) -> Vec<String> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect()
}

/// Ten files and a directory in `dir`, the state the folder was synced with.
fn fill_current(server: &Server, dir: &str) {
    server.mkdir(dir);
    for n in 0..10 {
        server.write(&format!("{dir}/f{n}.txt"), &format!("current version {n}"));
    }
    server.mkdir(&format!("{dir}/work"));
    server.write(&format!("{dir}/work/plan.txt"), "plan");
}

/// Older copies of nine of them, among enough other files to stay below the
/// limits of the delete guard.
fn fill_stale(server: &Server, dir: &str) {
    server.mkdir(dir);
    for n in 0..9 {
        server.write(&format!("{dir}/f{n}.txt"), "stale");
    }
    for n in 0..40 {
        server.write(&format!("{dir}/other{n}.txt"), "other");
    }
}

/// The folder was synced with `old` and now runs against `new`.
fn assert_nothing_is_lost(old: (&Server, &str), new: (&Server, &str)) {
    fill_current(old.0, old.1);
    fill_stale(new.0, new.1);
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    sync(old.0, root, old.1);
    // Edited and created while the folder was not configured: only copies.
    std::fs::write(root.join("f9.txt"), "edited offline").unwrap();
    std::fs::write(root.join("work/new.txt"), "new offline").unwrap();

    let summary = sync(new.0, root, new.1);

    assert_eq!(summary.deleted_local, 0);
    assert_eq!(summary.deleted_remote, 0);
    assert_eq!(summary.errors, 0);
    let kept = contents(root);
    for n in 0..9 {
        let mine = format!("current version {n}");
        assert!(kept.contains(&mine), "f{n}.txt was overwritten");
    }
    assert_eq!(read(root, "f9.txt").as_deref(), Some("edited offline"));
    assert_eq!(read(root, "work/plan.txt").as_deref(), Some("plan"));
    assert_eq!(read(root, "work/new.txt").as_deref(), Some("new offline"));
    assert_eq!(
        new.0.read(&format!("{}/f9.txt", new.1)).as_deref(),
        Some("edited offline")
    );
    assert!(root.join(".nextsync/state.db.previous").is_file());

    // The new journal is good: the conflicted copies go up, then silence.
    sync(new.0, root, new.1);
    let summary = sync(new.0, root, new.1);
    assert_eq!(
        (
            summary.downloaded,
            summary.uploaded,
            summary.deleted_local,
            summary.deleted_remote,
            summary.conflicts,
            summary.errors
        ),
        (0, 0, 0, 0, 0, 0)
    );
}

#[test]
fn a_journal_of_another_remote_path_is_not_used() {
    let server = Server::start();
    assert_nothing_is_lost((&server, "new"), (&server, "old"));
}

#[test]
fn a_journal_of_another_server_is_not_used() {
    let (one, two) = (Server::start(), Server::start());
    assert_nothing_is_lost((&one, "docs"), (&two, "docs"));
}

#[test]
fn a_dry_run_against_another_remote_leaves_the_journal_alone() {
    let server = Server::start();
    fill_current(&server, "new");
    fill_stale(&server, "old");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path(), "new");
    let mut cfg = config(&server, root.path(), "old");
    cfg.dry_run = true;

    let summary = Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap();

    assert_eq!(summary.deleted_local, 0);
    assert!(!root.path().join(".nextsync/state.db.previous").exists());
    server.take_log();
    sync(&server, root.path(), "new");
    assert_eq!(server.take_log().len(), 2, "the journal still works");
}

/// The upgrade path: a configured folder whose journal predates the identity
/// goes on as if nothing happened, and is protected from then on.
#[test]
fn a_journal_without_identity_is_adopted_without_syncing_again() {
    let server = Server::start();
    fill_current(&server, "new");
    fill_stale(&server, "old");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path(), "new");
    sync(&server, root.path(), "new");
    server.take_log();
    sync(&server, root.path(), "new");
    let quiet = server.take_log();
    let journal = root.path().join(".nextsync/state.db");
    let db = rusqlite::Connection::open(&journal).unwrap();
    db.execute("DELETE FROM meta WHERE key = 'identity'", [])
        .unwrap();
    drop(db);

    sync(&server, root.path(), "new");

    assert_eq!(server.take_log(), quiet, "no extra request");
    assert!(!root.path().join(".nextsync/state.db.previous").exists());
    let db = StateDb::open(&journal).unwrap();
    assert!(db.get_meta("identity").unwrap().is_some());
    drop(db);
    assert_eq!(sync(&server, root.path(), "old").deleted_local, 0);
}

#[test]
fn another_spelling_of_the_same_remote_keeps_the_journal() {
    let server = Server::start();
    fill_current(&server, "docs");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path(), "docs");
    sync(&server, root.path(), "docs");
    server.take_log();
    sync(&server, root.path(), "docs");
    let quiet = server.take_log();
    let mut cfg = config(&server, root.path(), "/docs/");
    cfg.username = "user".into();
    cfg.base_url = server.url.replace("http://", "HTTP://");

    Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap();

    assert_eq!(server.take_log(), quiet, "no extra request");
    assert!(!root.path().join(".nextsync/state.db.previous").exists());
}

/// Settings that never worked leave an empty journal behind. Going back to the
/// ones that did must not replace the history set aside with it.
#[test]
fn an_empty_journal_does_not_replace_the_one_set_aside() {
    let server = Server::start();
    fill_current(&server, "docs");
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    sync(&server, root, "docs");
    let mut cfg = config(&server, root, "docs");
    cfg.base_url = "http://127.0.0.1:1".into();
    let failed = Engine::new(cfg).run(&NullSink, &CancelToken::new());
    assert!(failed.map_or(true, |summary| summary.errors > 0));

    sync(&server, root, "docs");

    let previous = StateDb::open(&root.join(".nextsync/state.db.previous")).unwrap();
    assert_eq!(previous.count().unwrap(), 12);
}

/// The bytes of an interrupted download stay on disk when the journal is set
/// aside. A file of the same name in the new remote folder does not go on from
/// them (#371 with #419).
#[test]
fn a_part_of_another_remote_is_not_continued() {
    for ranges in [false, true] {
        let server = Server::start();
        server.mkdir("old");
        server.write("old/f.txt", "0123456789");
        server.mkdir("new");
        server.write("new/f.txt", "ABCDEFGHIJ");
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let run = |remote: &str| {
            let mut cfg = config(&server, root, remote);
            cfg.timeout = std::time::Duration::from_secs(1);
            cfg.multipart_streams = 4;
            cfg.multipart_threshold = if ranges { 1 } else { u64::MAX };
            Engine::new(cfg)
                .run(&NullSink, &CancelToken::new())
                .unwrap()
        };
        server.pace(Some(support::Pace {
            piece: 2,
            gap: std::time::Duration::ZERO,
            silent_after: Some(2),
        }));
        assert_eq!(run("old").errors, 1);
        let part = native_engine::transfer::temp_path(&root.join("f.txt"));
        assert!(part.exists());
        server.pace(None);

        let summary = run("new");

        assert_eq!((summary.downloaded, summary.errors), (1, 0));
        assert_eq!(read(root, "f.txt").as_deref(), Some("ABCDEFGHIJ"));
        assert!(!part.exists());
    }
}
