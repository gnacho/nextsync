//! What a download does to the files around it and to the one it replaces.

mod support;

use native_engine::transfer::temp_path;
use native_engine::{CancelToken, Engine, EngineConfig, NullSink, Provider, SyncSummary};
use std::os::unix::fs::PermissionsExt;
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

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// #390: the new version replaced the file with one of default permissions.
#[test]
fn a_new_version_keeps_the_permissions_of_the_file() {
    let modes = [0o600, 0o755, 0o444, 0o640];
    for ranges in [false, true] {
        let server = Server::start();
        for mode in modes {
            server.write(&format!("{mode:o}"), "old");
        }
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        sync(&server, root, ranges);
        for mode in modes {
            set_mode(&root.join(format!("{mode:o}")), mode);
            server.write(&format!("{mode:o}"), "new version");
        }

        let summary = sync(&server, root, ranges);

        assert_eq!((summary.downloaded, summary.errors), (4, 0));
        for expected in modes {
            let name = format!("{expected:o}");
            assert_eq!(read(root, &name).as_deref(), Some("new version"));
            assert_eq!(mode(&root.join(&name)), expected, "{name}");
        }
    }
}

/// #390: in a conflict the local copy steps aside, and the version of the
/// server takes its place with the same permissions.
#[test]
fn a_conflict_keeps_the_permissions_of_the_file() {
    for ranges in [false, true] {
        for expected in [0o600, 0o755] {
            let server = Server::start();
            server.write("secret.txt", "old");
            let root = tempfile::tempdir().unwrap();
            let root = root.path();
            sync(&server, root, ranges);
            set_mode(&root.join("secret.txt"), expected);
            std::fs::write(root.join("secret.txt"), "mine, edited").unwrap();
            server.write("secret.txt", "server version");

            assert_eq!(sync(&server, root, ranges).conflicts, 1);

            assert_eq!(read(root, "secret.txt").as_deref(), Some("server version"));
            let names = files(root);
            assert_eq!(names.len(), 2, "{names:?}");
            for name in names {
                assert_eq!(mode(&root.join(&name)), expected, "{name}");
            }
        }
    }
}

/// Nobody else can read the part, not even when the download is cut, and a
/// file that is new here ends up with the permissions of any other new file.
#[test]
fn a_part_is_private_and_a_new_file_is_not() {
    for ranges in [false, true] {
        let server = Server::start();
        server.write("a.txt", "0123456789");
        server.pace(cut());
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        std::fs::write(root.join("reference"), "").unwrap();
        assert_eq!(sync(&server, root, ranges).errors, 1);
        assert_eq!(mode(&temp_path(&root.join("a.txt"))), 0o600);

        server.pace(None);
        assert_eq!(sync(&server, root, ranges).downloaded, 1);

        assert_eq!(mode(&root.join("a.txt")), mode(&root.join("reference")));
    }
}

/// The part of an earlier version was readable by others.
#[test]
fn an_adopted_part_becomes_private() {
    let server = Server::start();
    server.write("a.txt", "0123456789");
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let old = root.join("a.txt.part");
    leave_part(&old, "abcd", &server.etag("a.txt"), None);
    set_mode(&old, 0o644);
    server.fail("GET", "a.txt", 503, 1);

    assert_eq!(sync(&server, root, false).errors, 1);

    let part = temp_path(&root.join("a.txt"));
    assert_eq!(std::fs::read_to_string(&part).unwrap(), "abcd");
    assert_eq!(mode(&part), 0o600);
}

/// Half of `a.txt` in a finished range, with marked bytes that prove whether
/// they are kept or downloaded again.
fn half_done(server: &Server, root: &Path) {
    server.write("a.txt", "0123456789");
    let part = temp_path(&root.join("a.txt"));
    let etag = server.etag("a.txt");
    leave_part(&part, "abcde\0\0\0\0\0", &etag, Some("0-4\n"));
}

/// #454: a 503 to the check for ranges was taken for a server without them,
/// and the whole file was downloaded again in one stream.
#[test]
fn a_passing_failure_does_not_throw_away_finished_ranges() {
    for (failures, retries) in [(1, 0), (3, 0), (1, 1)] {
        let server = Server::start();
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        half_done(&server, root);
        server.fail("GET", "a.txt", 503, failures);
        let mut cfg = config(&server, root, true);
        cfg.max_retries = retries;

        let mut summary = run(cfg.clone());
        for _ in retries as usize..failures {
            assert_eq!((summary.downloaded, summary.errors), (0, 1));
            summary = run(cfg.clone());
        }

        assert_eq!((summary.downloaded, summary.errors), (1, 0));
        assert_eq!(read(root, "a.txt").as_deref(), Some("abcde56789"));
        assert_eq!(files(root), ["a.txt"]);
    }
}

/// #454: a 401 ends the run, but what was here is good once it is solved.
#[test]
fn a_rejected_password_does_not_throw_away_what_arrived() {
    for ranges in [false, true] {
        let server = Server::start();
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        half_done(&server, root);
        if !ranges {
            let part = temp_path(&root.join("a.txt"));
            leave_part(&part, "abcde", &server.etag("a.txt"), None);
            std::fs::remove_file(format!("{}.ranges", part.display())).unwrap();
        }
        server.fail("GET", "a.txt", 401, 1);

        let rejected =
            Engine::new(config(&server, root, ranges)).run(&NullSink, &CancelToken::new());
        assert!(matches!(rejected, Err(native_engine::Error::Auth(_))));

        assert_eq!(sync(&server, root, ranges).downloaded, 1);
        assert_eq!(read(root, "a.txt").as_deref(), Some("abcde56789"));
        assert_eq!(files(root), ["a.txt"]);
    }
}

/// Ranges of an older version are nothing to lose.
#[test]
fn ranges_of_another_version_do_not_stop_the_fall_back_to_one_stream() {
    let server = Server::start();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    half_done(&server, root);
    server.write("a.txt", "ABCDEFGHIJ");
    server.fail("GET", "a.txt", 503, 1);

    assert_eq!(sync(&server, root, true).downloaded, 1);
    assert_eq!(read(root, "a.txt").as_deref(), Some("ABCDEFGHIJ"));
}

/// With nothing to lose, one stream is still worth a try.
#[test]
fn without_finished_ranges_a_failed_check_falls_back_to_one_stream() {
    let server = Server::start();
    server.write("a.txt", "0123456789");
    server.fail("GET", "a.txt", 503, 1);
    let root = tempfile::tempdir().unwrap();
    let root = root.path();

    assert_eq!(sync(&server, root, true).downloaded, 1);
    assert_eq!(read(root, "a.txt").as_deref(), Some("0123456789"));
}

/// #454: what arrived in one stream counts when the rest comes in ranges.
#[test]
fn ranges_go_on_from_a_download_in_one_stream() {
    for marked in ["abc", "abcd", "abcde", "abcdefg"] {
        let server = Server::start();
        server.write("a.txt", "0123456789");
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let part = temp_path(&root.join("a.txt"));
        leave_part(&part, marked, &server.etag("a.txt"), None);

        assert_eq!(sync(&server, root, true).downloaded, 1);

        let expected = format!("{marked}{}", &"0123456789"[marked.len()..]);
        assert_eq!(read(root, "a.txt"), Some(expected));
        assert_eq!(files(root), ["a.txt"]);
    }
}

/// A list of ranges without its part, or about one that is too short, would
/// leave holes in the file.
#[test]
fn a_list_of_ranges_without_its_bytes_is_not_trusted() {
    let server = Server::start();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    half_done(&server, root);
    std::fs::remove_file(temp_path(&root.join("a.txt"))).unwrap();

    assert_eq!(sync(&server, root, true).downloaded, 1);
    assert_eq!(read(root, "a.txt").as_deref(), Some("0123456789"));
}
