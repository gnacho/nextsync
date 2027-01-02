//! Whole engine runs against an in-memory server: a transfer that fails or is
//! interrupted must be retried, never read as a deletion.

mod support;

use native_engine::db::StateDb;
use native_engine::{CancelToken, Engine, EngineConfig, NullSink, Provider, SyncSummary};
use std::path::Path;
use support::{Server, MODIFIED_EPOCH};

fn config(server: &Server, root: &Path) -> EngineConfig {
    let mut cfg = EngineConfig::new(
        Provider::Nextcloud,
        server.url.clone(),
        "user",
        "secret",
        root,
        "",
    );
    cfg.max_retries = 0;
    cfg
}

fn sync(server: &Server, root: &Path) -> SyncSummary {
    Engine::new(config(server, root))
        .run(&NullSink, &CancelToken::new())
        .unwrap()
}

fn read(root: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(root.join(rel)).ok()
}

fn write_local(root: &Path, rel: &str, content: &str, mtime: i64) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(mtime, 0)).unwrap();
}

fn assert_idle(server: &Server, root: &Path) {
    let summary = sync(server, root);
    assert_eq!(
        (
            summary.downloaded,
            summary.uploaded,
            summary.deleted_local,
            summary.deleted_remote,
            summary.conflicts,
            summary.errors
        ),
        (0, 0, 0, 0, 0, 0),
        "nothing left to do"
    );
}

/// #355: one good download in the same directory was enough to journal the
/// failed sibling, and the next run deleted it from the server.
#[test]
fn a_failed_download_is_retried_and_never_deleted_from_the_server() {
    for dir in ["", "docs/deep/"] {
        let server = Server::start();
        if !dir.is_empty() {
            server.mkdir("docs");
            server.mkdir("docs/deep");
        }
        let (good, bad) = (format!("{dir}good.txt"), format!("{dir}bad.txt"));
        server.write(&good, "good");
        server.write(&bad, "bad");
        server.fail("GET", &bad, 500, 1);
        let root = tempfile::tempdir().unwrap();

        let first = sync(&server, root.path());
        assert_eq!((first.downloaded, first.errors), (1, 1));

        let second = sync(&server, root.path());
        assert_eq!(second.deleted_remote, 0, "{bad}");
        assert_eq!(server.read(&bad).as_deref(), Some("bad"));
        assert_eq!(read(root.path(), &bad).as_deref(), Some("bad"));
        assert_idle(&server, root.path());
    }
}

/// The new version failed to arrive: journaling its ETag would hide the update
/// and let the next local edit overwrite it.
#[test]
fn a_failed_update_is_downloaded_by_the_next_run() {
    let server = Server::start();
    server.mkdir("docs");
    server.write("docs/a.txt", "old");
    server.write("docs/b.txt", "old");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.write("docs/a.txt", "new version");
    server.write("docs/b.txt", "new version");
    server.fail("GET", "docs/a.txt", 500, 1);
    sync(&server, root.path());
    sync(&server, root.path());

    assert_eq!(
        read(root.path(), "docs/a.txt").as_deref(),
        Some("new version")
    );
    assert_idle(&server, root.path());
}

/// Resolving a conflict moves the local file aside before downloading.
#[test]
fn a_failed_conflict_download_does_not_delete_the_server_copy() {
    let server = Server::start();
    server.write("a.txt", "base");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.write("a.txt", "server side");
    write_local(root.path(), "a.txt", "local side", MODIFIED_EPOCH + 100);
    server.fail("GET", "a.txt", 500, 1);
    sync(&server, root.path());
    let second = sync(&server, root.path());

    assert_eq!(second.deleted_remote, 0);
    assert_eq!(server.read("a.txt").as_deref(), Some("server side"));
    assert_eq!(read(root.path(), "a.txt").as_deref(), Some("server side"));
}

/// A run killed half way must not leave directories marked as up to date.
#[test]
fn an_interrupted_first_sync_picks_up_the_missing_files() {
    let server = Server::start();
    server.mkdir("docs");
    server.write("docs/a.txt", "a");
    server.write("docs/b.txt", "b");
    // 401 aborts the whole run, like losing the session half way.
    server.fail("GET", "docs/a.txt", 401, 1);
    server.fail("GET", "docs/b.txt", 401, 1);
    let root = tempfile::tempdir().unwrap();
    Engine::new(config(&server, root.path()))
        .run(&NullSink, &CancelToken::new())
        .unwrap_err();

    let second = sync(&server, root.path());

    assert_eq!(second.deleted_remote, 0);
    assert_eq!(read(root.path(), "docs/a.txt").as_deref(), Some("a"));
    assert_eq!(read(root.path(), "docs/b.txt").as_deref(), Some("b"));
}

/// Someone else adds a file while this run is uploading to the same directory.
#[test]
fn a_file_that_appears_during_the_run_is_downloaded_later() {
    let server = Server::start();
    server.mkdir("docs");
    server.write("docs/a.txt", "a");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    write_local(root.path(), "docs/mine.txt", "mine", MODIFIED_EPOCH);
    struct AddWhileUploading<'a>(&'a Server);
    impl native_engine::ProgressSink for AddWhileUploading<'_> {
        fn event(&self, p: native_engine::Progress) {
            if p.action == "upload" && self.0.read("docs/theirs.txt").is_none() {
                self.0.write("docs/theirs.txt", "theirs");
            }
        }
    }
    Engine::new(config(&server, root.path()))
        .run(&AddWhileUploading(&server), &CancelToken::new())
        .unwrap();

    let second = sync(&server, root.path());
    assert_eq!(second.deleted_remote, 0);
    assert_eq!(server.read("docs/theirs.txt").as_deref(), Some("theirs"));
    assert_eq!(
        read(root.path(), "docs/theirs.txt").as_deref(),
        Some("theirs")
    );
    assert_idle(&server, root.path());
}

/// A refused MKCOL used to be ignored and journaled, so the next run removed
/// the local directory with everything in it.
#[test]
fn a_directory_the_server_refuses_stays_on_disk() {
    let server = Server::start();
    let root = tempfile::tempdir().unwrap();
    write_local(root.path(), "new/a.txt", "a", MODIFIED_EPOCH);
    server.fail("MKCOL", "new", 500, 1);
    server.fail("PUT", "new/a.txt", 409, 1);

    let first = sync(&server, root.path());
    assert_eq!(first.errors, 2);
    let second = sync(&server, root.path());

    assert_eq!(second.deleted_local, 0);
    assert_eq!(read(root.path(), "new/a.txt").as_deref(), Some("a"));
    assert_eq!(server.read("new/a.txt").as_deref(), Some("a"));
}

/// The point of the directory ETags (#344) has to survive: once everything is
/// in place an unchanged subtree is not listed again.
#[test]
fn settled_directories_are_not_listed_again() {
    let server = Server::start();
    for dir in ["down", "down/deep", "still", "still/deep"] {
        server.mkdir(dir);
    }
    server.write("down/deep/a.txt", "a");
    server.write("still/deep/b.txt", "b");
    let root = tempfile::tempdir().unwrap();
    write_local(root.path(), "up/deep/c.txt", "c", MODIFIED_EPOCH);
    sync(&server, root.path());

    let db = StateDb::open(&root.path().join(".nextsync/state.db")).unwrap();
    for dir in ["down", "down/deep", "still", "still/deep", "up", "up/deep"] {
        assert_eq!(db.etag(dir).unwrap(), Some(server.etag(dir)), "{dir}");
    }
    assert_eq!(db.get_meta("root_etag").unwrap(), Some(server.etag("")));

    server.write("down/deep/a.txt", "changed");
    server.take_log();
    sync(&server, root.path());
    let log = server.take_log();
    assert!(!log.iter().any(|l| l.contains("still/")), "{log:?}");
    assert!(!log.iter().any(|l| l.contains("up/")), "{log:?}");
    assert_eq!(
        read(root.path(), "down/deep/a.txt").as_deref(),
        Some("changed")
    );
}

/// Real deletions still travel both ways.
#[test]
fn deletions_still_propagate() {
    let server = Server::start();
    for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt"] {
        server.write(name, name);
    }
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    std::fs::remove_file(root.path().join("a.txt")).unwrap();
    let summary = sync(&server, root.path());

    assert_eq!(summary.deleted_remote, 1);
    assert_eq!(server.read("a.txt"), None);
    assert_eq!(server.read("b.txt").as_deref(), Some("b.txt"));
    assert_idle(&server, root.path());
}

/// Leave what a killed download leaves: the part and the version it is from.
fn leave_part(root: &Path, rel: &str, content: &str, etag: &str) {
    std::fs::write(root.join(format!("{rel}.part")), content).unwrap();
    std::fs::write(root.join(format!("{rel}.part.etag")), etag).unwrap();
}

fn leftovers(root: &Path) -> Vec<String> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".part"))
        .collect()
}

/// #360: killed between the last byte and the rename, the part is complete and
/// resuming it asked for a range past the end of the file.
#[test]
fn a_complete_part_does_not_fail_the_download() {
    let server = Server::start();
    server.write("a.txt", "whole file");
    let root = tempfile::tempdir().unwrap();
    leave_part(root.path(), "a.txt", "whole file", &server.etag("a.txt"));

    let summary = sync(&server, root.path());

    assert_eq!((summary.downloaded, summary.errors), (1, 0));
    assert_eq!(read(root.path(), "a.txt").as_deref(), Some("whole file"));
    assert_eq!(leftovers(root.path()), Vec::<String>::new());
}

#[test]
fn a_part_from_another_version_is_never_completed_with_the_new_one() {
    let server = Server::start();
    server.write("a.txt", "new content");
    let root = tempfile::tempdir().unwrap();
    leave_part(root.path(), "a.txt", "OLD", "another-etag");

    sync(&server, root.path());

    assert_eq!(read(root.path(), "a.txt").as_deref(), Some("new content"));
    assert_eq!(leftovers(root.path()), Vec::<String>::new());
}

#[test]
fn a_partial_download_of_the_same_version_is_resumed() {
    let server = Server::start();
    server.write("a.txt", "0123456789");
    let root = tempfile::tempdir().unwrap();
    // Marked bytes prove they were kept instead of downloaded again.
    leave_part(root.path(), "a.txt", "abcd", &server.etag("a.txt"));

    sync(&server, root.path());

    assert_eq!(read(root.path(), "a.txt").as_deref(), Some("abcd456789"));
}

/// #357: a directory that could not be listed made every local file in it look
/// new, and uploading them replaced newer versions on the server.
#[test]
fn nothing_is_uploaded_where_the_server_could_not_be_listed() {
    for status in [500, 403] {
        let server = Server::start();
        server.mkdir("docs");
        server.mkdir("docs/deep");
        server.write("docs/a.txt", "newer on the server");
        server.write("docs/deep/b.txt", "newer on the server");
        server.fail("PROPFIND", "docs", status, 1);
        let root = tempfile::tempdir().unwrap();
        for rel in ["docs/a.txt", "docs/deep/b.txt", "other/c.txt"] {
            write_local(root.path(), rel, "old local", MODIFIED_EPOCH - 1000);
        }

        let first = sync(&server, root.path());

        assert_eq!(first.uploaded, 1, "only the directory that was listed");
        assert!(first.errors > 0, "the run must not look complete");
        assert_eq!(server.read("other/c.txt").as_deref(), Some("old local"));

        sync(&server, root.path());
        for rel in ["docs/a.txt", "docs/deep/b.txt"] {
            assert_eq!(server.read(rel).as_deref(), Some("newer on the server"));
            assert_eq!(
                read(root.path(), rel).as_deref(),
                Some("newer on the server")
            );
        }
    }
}

/// The path was free when the server was listed and taken by upload time.
#[test]
fn a_new_file_never_replaces_one_that_appeared_meanwhile() {
    for threshold in [u64::MAX, 1] {
        let server = Server::start();
        let root = tempfile::tempdir().unwrap();
        write_local(root.path(), "a.txt", "mine", MODIFIED_EPOCH - 1000);
        struct AppearBeforeUpload<'a>(&'a Server);
        impl native_engine::ProgressSink for AppearBeforeUpload<'_> {
            fn event(&self, p: native_engine::Progress) {
                if p.action == "upload" && self.0.read("a.txt").is_none() {
                    self.0.write("a.txt", "theirs");
                }
            }
        }
        let mut cfg = config(&server, root.path());
        cfg.chunk_threshold = threshold;
        let summary = Engine::new(cfg)
            .run(&AppearBeforeUpload(&server), &CancelToken::new())
            .unwrap();

        assert_eq!((summary.uploaded, summary.errors), (0, 1));
        assert_eq!(server.read("a.txt").as_deref(), Some("theirs"));
        // The next run sees both sides and keeps both.
        assert_eq!(sync(&server, root.path()).conflicts, 1);
        assert_eq!(server.read("a.txt").as_deref(), Some("theirs"));
    }
}

/// #416: the server is full or unreachable for three runs. Once it recovers,
/// the file goes through without anyone touching it.
#[test]
fn temporary_failures_never_give_up_on_a_file() {
    let server = Server::start();
    server.write("down.txt", "theirs");
    server.fail("PUT", "up.txt", 507, 4);
    server.fail("GET", "down.txt", 503, 4);
    let root = tempfile::tempdir().unwrap();
    write_local(root.path(), "up.txt", "mine", MODIFIED_EPOCH);

    for _ in 0..4 {
        assert_eq!(sync(&server, root.path()).errors, 2);
    }
    let summary = sync(&server, root.path());

    assert_eq!((summary.uploaded, summary.downloaded), (1, 1));
    assert_eq!(server.read("up.txt").as_deref(), Some("mine"));
    assert_eq!(read(root.path(), "down.txt").as_deref(), Some("theirs"));
    assert_idle(&server, root.path());
}

/// A file the server refuses is left alone for a while, but the run says so,
/// and it is tried again once the wait is over.
#[test]
fn a_skipped_file_is_reported_and_tried_again_later() {
    let server = Server::start();
    server.fail("PUT", "up.txt", 400, 3);
    let root = tempfile::tempdir().unwrap();
    write_local(root.path(), "up.txt", "mine", MODIFIED_EPOCH);
    for _ in 0..3 {
        assert_eq!(sync(&server, root.path()).errors, 1);
    }

    server.take_log();
    let skipped = sync(&server, root.path());
    assert_eq!((skipped.uploaded, skipped.errors), (0, 1));
    assert!(!server.take_log().iter().any(|l| l == "PUT up.txt"));

    let journal = rusqlite::Connection::open(root.path().join(".nextsync/state.db")).unwrap();
    journal
        .execute("UPDATE failures SET at = at - 3601", [])
        .unwrap();
    let summary = sync(&server, root.path());
    assert_eq!((summary.uploaded, summary.errors), (1, 0));
    assert_eq!(server.read("up.txt").as_deref(), Some("mine"));
}

/// #414: a 412 precondition failure is a soft error: it never counts towards
/// the blacklist, so the file is attempted again on the next run instead of
/// being left alone after repeated failures.
#[test]
fn a_precondition_failure_is_never_blacklisted() {
    let server = Server::start();
    server.fail("PUT", "up.txt", 412, 10);
    let root = tempfile::tempdir().unwrap();
    write_local(root.path(), "up.txt", "mine", MODIFIED_EPOCH);

    for _ in 0..3 {
        assert_eq!(sync(&server, root.path()).errors, 1);
    }

    server.take_log();
    let summary = sync(&server, root.path());
    assert_eq!((summary.uploaded, summary.errors), (0, 1));
    // Unlike a hard error, a 412 is never blacklisted: the PUT still goes out.
    assert!(server.take_log().iter().any(|l| l == "PUT up.txt"));
}

#[test]
fn the_wait_after_repeated_failures_grows_up_to_a_day() {
    let hours: Vec<i64> = (2..=9)
        .map(|n| native_engine::engine::blacklist_seconds(n) / 3600)
        .collect();
    assert_eq!(hours, [0, 1, 2, 4, 8, 16, 24, 24]);
}

/// #415: a 403 on one upload is about that file, not the account. The run goes
/// on and transfers the other pending files instead of ending with an auth
/// error.
#[test]
fn a_forbidden_upload_fails_alone_and_the_rest_is_transferred() {
    let server = Server::start();
    let root = tempfile::tempdir().unwrap();
    write_local(root.path(), "a.txt", "a", MODIFIED_EPOCH);
    write_local(root.path(), "b.txt", "b", MODIFIED_EPOCH);
    server.fail("PUT", "a.txt", 403, usize::MAX);

    let summary = sync(&server, root.path());

    assert_eq!((summary.uploaded, summary.errors), (1, 1));
    assert_eq!(server.read("a.txt"), None);
    assert_eq!(server.read("b.txt").as_deref(), Some("b"));
}

/// #415: a 403 on one folder creation is about that folder. The run reports it
/// and transfers the rest instead of ending with an auth error.
#[test]
fn a_forbidden_folder_creation_fails_alone_and_other_files_transfer() {
    let server = Server::start();
    let root = tempfile::tempdir().unwrap();
    write_local(root.path(), "new/a.txt", "a", MODIFIED_EPOCH);
    write_local(root.path(), "other.txt", "other", MODIFIED_EPOCH);
    server.fail("MKCOL", "new", 403, usize::MAX);
    server.fail("PUT", "new/a.txt", 409, 1);

    let summary = sync(&server, root.path());

    assert_eq!(summary.errors, 2);
    assert_eq!(server.read("other.txt").as_deref(), Some("other"));
    assert_eq!(server.read("new/a.txt"), None);
}

/// #415: a 401 on the account root is still a rejection.
#[test]
fn a_401_on_the_account_root_is_still_a_rejection() {
    let server = Server::start();
    let root = tempfile::tempdir().unwrap();
    server.fail("PROPFIND", "", 401, usize::MAX);

    let result = Engine::new(config(&server, root.path())).run(&NullSink, &CancelToken::new());

    assert!(
        matches!(result, Err(native_engine::Error::Auth(_))),
        "{result:?}"
    );
}

/// #415: a 403 on the account root is also a rejection, not a per-item failure.
#[test]
fn a_403_on_the_account_root_is_still_a_rejection() {
    let server = Server::start();
    let root = tempfile::tempdir().unwrap();
    server.fail("PROPFIND", "", 403, usize::MAX);

    let result = Engine::new(config(&server, root.path())).run(&NullSink, &CancelToken::new());

    assert!(
        matches!(result, Err(native_engine::Error::Auth(_))),
        "{result:?}"
    );
}

/// #474: a root listing that fails because the server (or its reverse proxy)
/// does not answer is not a partial run. It must end with the error so the
/// app classifies it as an unreachable server and shows the folder Offline.
#[test]
fn a_503_on_the_root_listing_ends_the_run_with_that_error() {
    let server = Server::start();
    let root = tempfile::tempdir().unwrap();
    server.fail("PROPFIND", "", 503, usize::MAX);

    let result = Engine::new(config(&server, root.path())).run(&NullSink, &CancelToken::new());

    assert!(
        matches!(result, Err(native_engine::Error::Http { status: 503, .. })),
        "{result:?}"
    );
}

/// #474: a server that cannot be reached at all (connection refused, timeout)
/// must surface the transport error instead of a summary with errors=1.
#[test]
fn an_unreachable_server_ends_the_run_with_a_transport_error() {
    let root = tempfile::tempdir().unwrap();
    let cfg = EngineConfig::new(
        Provider::Nextcloud,
        "http://127.0.0.1:1",
        "user",
        "secret",
        root.path(),
        "",
    );

    let result = Engine::new(cfg).run(&NullSink, &CancelToken::new());

    assert!(
        matches!(result, Err(native_engine::Error::Transport(_))),
        "{result:?}"
    );
}

/// #415: a rejection half way through a run must not lose the uploads that
/// already finished, or the next run re-plans them as conflicts.
#[test]
fn a_rejection_mid_run_does_not_lose_finished_uploads() {
    let server = Server::start();
    let root = tempfile::tempdir().unwrap();
    // A different mtime than the server reports makes a lost journal row read
    // as a conflict on the next run.
    write_local(root.path(), "a.txt", "a", MODIFIED_EPOCH + 1000);
    write_local(root.path(), "b.txt", "b", MODIFIED_EPOCH + 1000);
    server.fail("PUT", "b.txt", 401, 1);

    let result = Engine::new(config(&server, root.path())).run(&NullSink, &CancelToken::new());
    assert!(
        matches!(result, Err(native_engine::Error::Auth(_))),
        "{result:?}"
    );
    assert_eq!(server.read("a.txt").as_deref(), Some("a"));
    assert_eq!(server.read("b.txt"), None);

    // The next run uploads b.txt and leaves the finished a.txt alone.
    let second = sync(&server, root.path());
    assert_eq!((second.uploaded, second.conflicts), (1, 0));
    assert_eq!(server.read("a.txt").as_deref(), Some("a"));
    assert_eq!(server.read("b.txt").as_deref(), Some("b"));
    assert_idle(&server, root.path());
}

/// #478: the run says which server error made it fail, a refused change first.
/// A full quota (507) is not one that passes on its own.
#[test]
fn a_server_error_is_named_in_the_summary() {
    type Failures<'a> = &'a [(&'static str, &'a str, u16)];
    let cases: [(Failures, _); 7] = [
        (&[], None),
        (&[("PUT", "new.txt", 500)], Some((500, true))),
        (&[("PUT", "new.txt", 507)], None),
        (&[("PUT", "new.txt", 403)], None),
        (&[("MKCOL", "dir", 503)], Some((503, true))),
        (&[("PROPFIND", "docs", 500)], Some((500, false))),
        (
            &[("GET", "remote.txt", 502), ("PUT", "new.txt", 500)],
            Some((500, true)),
        ),
    ];
    for (failures, expected) in cases {
        let server = Server::start();
        server.mkdir("docs");
        server.write("remote.txt", "remote");
        for &(method, path, status) in failures {
            server.fail(method, path, status, 1);
        }
        let root = tempfile::tempdir().unwrap();
        write_local(root.path(), "new.txt", "new", MODIFIED_EPOCH);
        std::fs::create_dir(root.path().join("dir")).unwrap();

        let summary = sync(&server, root.path());
        let named = summary.server_failure.map(|f| (f.status, f.saving));
        assert_eq!(named, expected, "{failures:?}");
        assert_eq!(summary.errors > 0, !failures.is_empty(), "{failures:?}");

        assert_eq!(sync(&server, root.path()).server_failure, None);
    }
}

/// #478: the remote folder is missing and the server fails to create it. The
/// listing only says "not found".
#[test]
fn a_server_error_creating_the_remote_folder_is_named() {
    let server = Server::start();
    server.fail("MKCOL", "Backup", 500, 1);
    let root = tempfile::tempdir().unwrap();
    write_local(root.path(), "new.txt", "new", MODIFIED_EPOCH);
    let mut cfg = config(&server, root.path());
    cfg.remote_path = "Backup".to_string();
    let run = || {
        Engine::new(cfg.clone())
            .run(&NullSink, &CancelToken::new())
            .unwrap()
    };

    let summary = run();
    assert!(summary.errors > 0);
    let named = summary.server_failure.map(|f| (f.status, f.saving));
    assert_eq!(named, Some((500, true)));

    let summary = run();
    assert_eq!((summary.uploaded, summary.errors), (1, 0));
    assert_eq!(summary.server_failure, None);
}

/// #415: an existing remote folder must not be recreated when MKCOL is refused
/// (a space where folders cannot be created): PROPFIND first, MKCOL after 404.
#[test]
fn an_existing_remote_folder_is_not_recreated_when_mkcol_is_forbidden() {
    let server = Server::start();
    server.mkdir("Docs");
    server.write("Docs/a.txt", "remote");
    server.fail("MKCOL", "Docs", 403, usize::MAX);
    let root = tempfile::tempdir().unwrap();

    let mut cfg = config(&server, root.path());
    cfg.remote_path = "Docs".to_string();

    let summary = Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap();

    assert_eq!((summary.downloaded, summary.errors), (1, 0));
    assert_eq!(read(root.path(), "a.txt").as_deref(), Some("remote"));
    // PROPFIND first: the existing folder is never MKCOL'd.
    let log = server.take_log();
    assert!(!log.iter().any(|l| l == "MKCOL Docs"), "{log:?}");
}
