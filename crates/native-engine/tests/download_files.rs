//! What a download does to the files around it and to the one it replaces.

mod support;

use native_engine::transfer::temp_path;
use native_engine::{CancelToken, Engine, EngineConfig, NullSink, Provider, SyncSummary};
use std::path::Path;
use std::time::Duration;
use support::{Pace, Server};

fn config(server: &Server, root: &Path, ranges: bool) -> EngineConfig {
    let mut cfg = EngineConfig::new(
        Provider::Nextcloud,
        server.url.clone(),
        "user",
        "secret",
        root,
        "",
    );
    cfg.max_retries = 0;
    cfg.timeout = Duration::from_secs(1);
    cfg.sync_hidden_files = true;
    cfg.multipart_streams = 2;
    cfg.multipart_threshold = if ranges { 1 } else { u64::MAX };
    cfg
}

fn run(cfg: EngineConfig) -> SyncSummary {
    Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap()
}

fn sync(server: &Server, root: &Path, ranges: bool) -> SyncSummary {
    run(config(server, root, ranges))
}

fn read(root: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(root.join(rel)).ok()
}

/// Every file in `root` but the journal, sorted.
fn files(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != ".nextsync")
        .collect();
    names.sort();
    names
}

/// Leave a download half done: the part, its version and its finished ranges.
fn leave_part(part: &Path, content: &str, etag: &str, ranges: Option<&str>) {
    let beside = |suffix: &str| format!("{}{suffix}", part.display());
    std::fs::write(part, content).unwrap();
    std::fs::write(beside(".etag"), etag).unwrap();
    if let Some(ranges) = ranges {
        std::fs::write(beside(".ranges"), ranges).unwrap();
    }
}

/// Send a few bytes and then nothing more, with the connection open.
fn cut() -> Option<Pace> {
    Some(Pace {
        piece: 2,
        gap: Duration::ZERO,
        silent_after: Some(2),
    })
}

/// #386: `<name>.part` was the temporary file of every download.
#[test]
fn a_part_file_of_the_user_survives_the_download_of_its_namesake() {
    for ranges in [false, true] {
        let server = Server::start();
        server.write("data.bin", "0123456789");
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        std::fs::write(root.join("data.bin.part"), "mine").unwrap();

        let summary = sync(&server, root, ranges);

        assert_eq!((summary.downloaded, summary.errors), (1, 0));
        assert_eq!(read(root, "data.bin").as_deref(), Some("0123456789"));
        assert_eq!(read(root, "data.bin.part").as_deref(), Some("mine"));
        assert_eq!(files(root), ["data.bin", "data.bin.part"]);
    }
}

/// #386: a name that fits on disk has to arrive, also without room for more.
#[test]
fn files_with_very_long_names_are_downloaded() {
    for name in ["n".repeat(248), "n".repeat(255), "\u{5b57}".repeat(85)] {
        for ranges in [false, true] {
            let server = Server::start();
            server.write(&name, "0123456789");
            let root = tempfile::tempdir().unwrap();
            let root = root.path();

            let summary = sync(&server, root, ranges);

            assert_eq!((summary.downloaded, summary.errors), (1, 0), "{name}");
            assert_eq!(read(root, &name).as_deref(), Some("0123456789"));
            assert_eq!(files(root), [name.as_str()]);
        }
    }
}

/// The part of a cut download waits for the next run without being uploaded.
#[test]
fn a_cut_download_is_never_uploaded() {
    for ranges in [false, true] {
        let server = Server::start();
        server.write("a.txt", "0123456789");
        server.pace(cut());
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        assert_eq!(sync(&server, root, ranges).errors, 1);
        assert!(temp_path(&root.join("a.txt")).exists());

        // By ranges there is one more request, to check for them.
        server.fail("GET", "a.txt", 503, if ranges { 2 } else { 1 });
        let waiting = sync(&server, root, ranges);
        assert_eq!((waiting.uploaded, waiting.errors), (0, 1));
        server.pace(None);
        let summary = sync(&server, root, ranges);

        assert_eq!((summary.downloaded, summary.uploaded), (1, 0));
        assert_eq!(files(root), ["a.txt"]);
        assert!(!server.take_log().iter().any(|l| l.starts_with("PUT")));
    }
}

/// Earlier versions kept their parts in `<name>.part`. They are finished, not
/// uploaded, and the ones nobody needs any more are not uploaded either.
#[test]
fn parts_left_by_earlier_versions_are_finished_and_never_uploaded() {
    for ranges in [false, true] {
        let server = Server::start();
        server.write("a.txt", "0123456789");
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        // Marked bytes prove that they are kept instead of downloaded again.
        let (content, done) = if ranges {
            ("abcde\0\0\0\0\0", Some("0-4\n"))
        } else {
            ("abcde", None)
        };
        let etag = server.etag("a.txt");
        leave_part(&root.join("a.txt.part"), content, &etag, done);
        leave_part(&root.join("gone.txt.part"), content, &etag, done);

        let summary = sync(&server, root, ranges);

        assert_eq!((summary.downloaded, summary.uploaded), (1, 0));
        assert_eq!(read(root, "a.txt").as_deref(), Some("abcde56789"));
        assert!(!files(root).iter().any(|name| name.starts_with("a.txt.")));
        assert_eq!(sync(&server, root, ranges).uploaded, 0);
        assert!(!server.exists("gone.txt.part"));
    }
}

/// With a part of each kind, the newer name goes on and the old one goes away.
#[test]
fn an_old_part_does_not_replace_the_current_one() {
    let server = Server::start();
    server.write("a.txt", "0123456789");
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let etag = server.etag("a.txt");
    leave_part(&root.join("a.txt.part"), "old", &etag, None);
    leave_part(&temp_path(&root.join("a.txt")), "abcd", &etag, None);

    sync(&server, root, false);

    assert_eq!(read(root, "a.txt").as_deref(), Some("abcd456789"));
    assert_eq!(files(root), ["a.txt"]);
}
