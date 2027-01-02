//! Whole engine runs with dates a server cannot store (#391).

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

fn dated(root: &Path, name: &str, date: i64) {
    let path = root.join(name);
    std::fs::write(&path, name).unwrap();
    filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(date, 0)).unwrap();
}

/// 1969, 1970, the last second Nextcloud refuses, and one past 2106, which the
/// official client refuses to download.
const BAD_DATES: [i64; 5] = [-86_400, 0, 1, 86_400, 0xFFFF_FFFF];

#[test]
fn a_date_the_server_cannot_store_is_not_sent() {
    for threshold in [u64::MAX, 1] {
        for date in BAD_DATES {
            let server = Server::start();
            let root = tempfile::tempdir().unwrap();
            let root = root.path();
            dated(root, "old.txt", date);
            let mut cfg = config(&server, root);
            cfg.chunk_threshold = threshold;
            let summary = run(cfg);
            assert_eq!(summary.exit, ExitState::Success, "{date} {threshold}");
            assert_eq!(server.dates(), [None], "{date}");
            assert_eq!(server.read("old.txt").as_deref(), Some("old.txt"));
            assert_settled(&server, root);
            // No copy next to it, and its own date is the user's.
            let names = std::fs::read_dir(root).unwrap().count();
            assert_eq!(names, 2, "old.txt and .nextsync");
            let meta = std::fs::metadata(root.join("old.txt")).unwrap();
            assert_eq!(meta.mtime(), date);
        }
    }
}

#[test]
fn any_other_date_is_sent() {
    for date in [86_401, 1_700_000_000, 0xFFFF_FFFE] {
        let server = Server::start();
        let root = tempfile::tempdir().unwrap();
        dated(root.path(), "a.txt", date);
        sync(&server, root.path());
        assert_eq!(server.dates(), [Some(date.to_string())]);
    }
}

#[test]
fn a_file_with_an_odd_date_on_the_server_is_downloaded_once() {
    for date in [
        "Thu, 01 Jan 1970 00:00:00 GMT",
        "Wed, 31 Dec 1969 23:59:59 GMT",
        "Mon, 01 Jan 0001 00:00:00 GMT",
        "Fri, 31 Dec 9999 23:59:59 GMT",
        "Sat, 01 Jan 12345 00:00:00 GMT",
        "Sat, 01 Jan 9223372036854775807 00:00:00 GMT",
        "Sat, 9223372036854775807 Jan 2020 9223372036854775807:00:00 GMT",
        "nonsense",
        "",
    ] {
        let server = Server::start();
        server.write("a.txt", "a");
        server.set_modified("a.txt", date);
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let summary = sync(&server, root);
        assert_eq!((summary.exit, summary.downloaded), (ExitState::Success, 1));
        assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a");
        assert_settled(&server, root);
    }
}
