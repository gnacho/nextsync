//! Whole engine runs with a full quota on the server (#391).

mod support;

use native_engine::{
    CancelToken, Engine, EngineConfig, ExitState, NullSink, Provider, SyncSummary,
};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use support::Server;

fn config(server: &Server, root: &Path) -> EngineConfig {
    let url = server.url.clone();
    let mut cfg = EngineConfig::new(Provider::Nextcloud, url, "user", "secret", root, "");
    cfg.max_retries = 0;
    cfg
}

fn run(cfg: EngineConfig) -> SyncSummary {
    Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap()
}

fn sync(server: &Server, root: &Path) -> SyncSummary {
    run(config(server, root))
}

/// How many requests of a kind there were since the last call.
fn count(log: &[String], method: &str) -> usize {
    log.iter().filter(|line| line.starts_with(method)).count()
}

fn assert_settled(server: &Server, root: &Path) {
    for _ in 0..2 {
        server.take_log();
        let summary = sync(server, root);
        assert_eq!(summary.exit, ExitState::Success);
        assert!(!summary.another_sync_needed);
        let log = server.take_log();
        assert_eq!(count(&log, "PROPFIND"), log.len(), "{log:?}");
    }
}

/// A full server with a file to fetch, one to delete and one to send.
fn full(chunked: bool, chunks: bool) -> (Server, tempfile::TempDir, EngineConfig) {
    let server = Server::start();
    server.write("gone.txt", "gone");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());
    // Created before the removal: a new file with the inode of gone.txt may be
    // its new name, and then the deletion waits for it (#421).
    let inode = |name| std::fs::metadata(root.path().join(name)).unwrap().ino();
    let gone = inode("gone.txt");
    std::fs::write(root.path().join("big.bin"), "12345678").unwrap();
    assert_ne!(
        inode("big.bin"),
        gone,
        "big.bin passes for gone.txt renamed"
    );
    std::fs::remove_file(root.path().join("gone.txt")).unwrap();
    server.write("new.txt", "new");
    server.set_room(Some(4), chunks);
    server.take_log();
    let mut cfg = config(&server, root.path());
    cfg.max_retries = 1;
    if chunked {
        cfg.chunk_threshold = 5;
    }
    (server, root, cfg)
}

#[test]
fn a_full_quota_is_asked_once_per_run_and_stops_nothing_else() {
    for (chunked, chunks, method) in [
        (false, false, "PUT big.bin"),
        (true, true, "PUT remote.php"),
        (true, false, "MOVE remote.php"),
    ] {
        let (server, root, cfg) = full(chunked, chunks);
        let summary = run(cfg.clone());
        assert_eq!(summary.exit, ExitState::Failed);
        assert_eq!((summary.errors, summary.over_quota), (1, 1));
        // A 5xx that does not pass on its own is not shown as a broken server.
        assert_eq!(summary.server_failure, None);
        assert!(!summary.another_sync_needed);
        assert_eq!(count(&server.take_log(), method), 1, "{method}");
        assert!(!server.exists("gone.txt") && !server.exists("big.bin"));
        assert!(root.path().join("new.txt").exists());

        // However long it takes, the first run after there is room sends it.
        for _ in 0..4 {
            assert_eq!(run(cfg.clone()).errors, 1);
            assert_eq!(count(&server.take_log(), method), 1, "{method}");
        }
        server.set_room(None, false);
        let summary = run(cfg);
        assert_eq!((summary.exit, summary.uploaded), (ExitState::Success, 1));
        assert_eq!(server.read("big.bin").as_deref(), Some("12345678"));
        assert_settled(&server, root.path());
    }
}

/// What the official client does too: once a file did not fit in a folder, new
/// ones of that size or more are not sent there in the same run.
#[test]
fn a_full_folder_is_not_asked_for_every_file() {
    let server = Server::start();
    server.write("old.txt", "1234567890");
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    sync(&server, root);
    for i in 0..30 {
        std::fs::write(root.join(format!("{i}.bin")), "12345678").unwrap();
    }
    // These are another matter: smaller, and a shorter version of a file.
    std::fs::write(root.join("z.txt"), "123").unwrap();
    std::fs::write(root.join("old.txt"), "12345678").unwrap();
    server.set_room(Some(4), false);
    server.take_log();
    let summary = sync(&server, root);
    assert_eq!((summary.errors, summary.uploaded), (31, 1));
    let log = server.take_log();
    // Each of the four workers may have been sending one.
    assert!(count(&log, "PUT") <= 4 + 2, "{log:?}");
    assert!(log.contains(&"PUT old.txt".to_string()));
    assert!(server.exists("z.txt"));
}

#[test]
fn a_rename_that_does_not_fit_keeps_the_old_name_there() {
    let server = Server::start();
    server.write("old.txt", "12345678");
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    sync(&server, root);
    server.fail("MOVE", "old.txt", 507, usize::MAX);
    server.set_room(Some(4), false);
    std::fs::rename(root.join("old.txt"), root.join("new.txt")).unwrap();
    for _ in 0..5 {
        sync(&server, root);
        assert!(server.exists("old.txt"));
    }
    server.set_room(None, false);
    sync(&server, root);
    assert!(server.exists("new.txt") && !server.exists("old.txt"));
    assert_settled(&server, root);
}
