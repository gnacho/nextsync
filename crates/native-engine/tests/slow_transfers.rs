//! #419: a transfer may take as long as it needs while data keeps moving, and
//! what already arrived is not thrown away when it is interrupted.

mod support;

use native_engine::transfer::temp_path;
use native_engine::{CancelToken, Engine, EngineConfig, NullSink, Provider, SyncSummary};
use std::path::Path;
use std::time::{Duration, Instant};
use support::{Pace, Server};

const LIMIT: Duration = Duration::from_secs(1);

fn sync(server: &Server, root: &Path, ranges: bool) -> SyncSummary {
    let mut cfg = EngineConfig::new(
        Provider::Nextcloud,
        server.url.clone(),
        "user",
        "secret",
        root,
        "",
    );
    cfg.max_retries = 0;
    cfg.timeout = LIMIT;
    cfg.multipart_streams = 4;
    cfg.multipart_threshold = if ranges { 1 } else { u64::MAX };
    Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap()
}

fn read(root: &Path) -> Option<String> {
    std::fs::read_to_string(root.join("a.txt")).ok()
}

/// Longer than the limit in total, never silent for that long.
fn slow() -> Option<Pace> {
    Some(Pace {
        piece: 4,
        gap: Duration::from_millis(400),
        silent_after: None,
    })
}

#[test]
fn a_slow_download_is_not_cut() {
    for ranges in [false, true] {
        let server = Server::start();
        let content = "0123456789abcdef".repeat(if ranges { 8 } else { 2 });
        server.write("a.txt", &content);
        server.pace(slow());
        let root = tempfile::tempdir().unwrap();

        let started = Instant::now();
        let summary = sync(&server, root.path(), ranges);

        assert!(started.elapsed() > 2 * LIMIT, "the test must be slow");
        assert_eq!((summary.downloaded, summary.errors), (1, 0));
        assert_eq!(read(root.path()), Some(content));
    }
}

#[test]
fn an_upload_waits_for_a_server_that_takes_its_time() {
    let server = Server::start();
    server.slow_answers(LIMIT * 5 / 2);
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.txt"), "mine").unwrap();

    let summary = sync(&server, root.path(), false);

    assert_eq!((summary.uploaded, summary.errors), (1, 0));
}

#[test]
fn a_dead_connection_is_noticed_and_the_next_run_goes_on_from_there() {
    let server = Server::start();
    server.write("a.txt", "0123456789");
    server.pace(Some(Pace {
        piece: 4,
        gap: Duration::ZERO,
        silent_after: Some(4),
    }));
    let root = tempfile::tempdir().unwrap();

    let started = Instant::now();
    let summary = sync(&server, root.path(), false);
    assert!(started.elapsed() < 5 * LIMIT, "it must not hang");
    assert_eq!((summary.downloaded, summary.errors), (0, 1));

    // Marked bytes prove that they are kept instead of downloaded again.
    let part = temp_path(&root.path().join("a.txt"));
    assert_eq!(std::fs::read_to_string(&part).unwrap(), "0123");
    std::fs::write(&part, "abcd").unwrap();
    server.pace(None);
    let summary = sync(&server, root.path(), false);

    assert_eq!((summary.downloaded, summary.uploaded), (1, 0));
    assert_eq!(read(root.path()).as_deref(), Some("abcd456789"));
    assert!(!part.exists());
}

/// The file changes after it was listed: neither a part nor the ranges of a
/// download may join bytes of both versions.
#[test]
fn versions_are_never_mixed() {
    struct ChangeBeforeDownload<'a>(&'a Server);
    impl native_engine::ProgressSink for ChangeBeforeDownload<'_> {
        fn event(&self, p: native_engine::Progress) {
            if p.action == "download" && self.0.read("a.txt").as_deref() == Some("0123456789") {
                self.0.write("a.txt", "ABCDEFGHIJ");
            }
        }
    }
    for ranges in [false, true] {
        let server = Server::start();
        server.write("a.txt", "0123456789");
        let root = tempfile::tempdir().unwrap();
        let part = root.path().join("a.txt.part");
        std::fs::write(&part, if ranges { "0123\0\0\0\0\0\0" } else { "0123" }).unwrap();
        std::fs::write(root.path().join("a.txt.part.etag"), server.etag("a.txt")).unwrap();
        if ranges {
            std::fs::write(root.path().join("a.txt.part.ranges"), "0-2\n").unwrap();
        }
        let mut cfg = EngineConfig::new(
            Provider::Nextcloud,
            server.url.clone(),
            "user",
            "secret",
            root.path(),
            "",
        );
        cfg.max_retries = 1;
        cfg.multipart_streams = 4;
        cfg.multipart_threshold = if ranges { 1 } else { u64::MAX };

        let summary = Engine::new(cfg)
            .run(&ChangeBeforeDownload(&server), &CancelToken::new())
            .unwrap();

        assert_eq!((summary.downloaded, summary.errors), (1, 0));
        assert_eq!(read(root.path()).as_deref(), Some("ABCDEFGHIJ"));
    }
}
