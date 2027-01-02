//! DAV paths are built with the user id the server reports. The login name
//! only signs in and names the account (#380).

mod support;

use native_engine::{CancelToken, Engine, EngineConfig, NullSink, Provider, Result, SyncSummary};
use std::path::Path;
use support::Server;

const EMAIL: &str = "alice@example.com";

fn config(server: &Server, login: &str, root: &Path, remote: &str) -> EngineConfig {
    let mut cfg = EngineConfig::new(
        Provider::Nextcloud,
        server.url.clone(),
        login,
        "secret",
        root,
        remote,
    );
    cfg.max_retries = 0;
    cfg
}

fn run(cfg: EngineConfig) -> Result<SyncSummary> {
    Engine::new(cfg).run(&NullSink, &CancelToken::new())
}

/// A run that could not list the server, and changed nothing.
fn assert_failed(result: Result<SyncSummary>) {
    if let Ok(summary) = result {
        assert_eq!(counts(&summary), [0, 0, 0, 0, 0, 1]);
    }
}

fn counts(summary: &SyncSummary) -> [u64; 6] {
    [
        summary.downloaded as u64,
        summary.uploaded as u64,
        summary.deleted_local as u64,
        summary.deleted_remote as u64,
        summary.conflicts as u64,
        summary.errors as u64,
    ]
}

#[test]
fn a_large_file_uploads_whatever_the_user_id_contains() {
    for user in ["ana lopez", "a@b+c", "50%41", "josé", "50%", "a#b?c"] {
        let server = Server::start_for(user);
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("big.bin"), "0123456789").unwrap();
        let mut cfg = config(&server, user, root.path(), "");
        cfg.chunk_threshold = 1;

        let summary = run(cfg).unwrap();

        assert_eq!(counts(&summary), [0, 1, 0, 0, 0, 0], "{user}");
        assert_eq!(server.read("big.bin").as_deref(), Some("0123456789"));
        let log = server.take_log();
        let moved = format!("MOVE remote.php/dav/uploads/{user}/");
        assert!(log.iter().any(|l| l.starts_with(&moved)), "{user}: {log:?}");
    }
}

#[test]
fn signing_in_by_email_syncs_the_folder_of_the_user_id() {
    for remote in ["", "/docs"] {
        let server = Server::start_for("alice");
        server.mkdir("docs");
        server.write("docs/a.txt", "theirs");
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("big.bin"), "mine").unwrap();
        let run = || {
            let mut cfg = config(&server, EMAIL, root.path(), remote);
            cfg.chunk_threshold = 1;
            run(cfg).unwrap()
        };

        assert_eq!(counts(&run()), [1, 1, 0, 0, 0, 0], "{remote}");
        assert_eq!(counts(&run()), [0; 6], "{remote}");
        let uploaded = format!("{}/big.bin", remote.trim_matches('/'));
        assert!(server.exists(uploaded.trim_matches('/')));
        assert_eq!(server.user_lookups(), 1, "the id is asked for once");
    }
}

/// Both ends of the move are below the folder of the id (#421).
#[test]
fn a_rename_signed_in_by_email_moves_within_the_folder_of_the_user_id() {
    for (user, encoded) in [("alice", "alice"), ("ana lopez", "ana%20lopez")] {
        for remote in ["", "/docs"] {
            let server = Server::start_for(user);
            server.mkdir("docs");
            let below = |name: &str| format!("{remote}/{name}").trim_matches('/').to_string();
            server.write(&below("old.txt"), "the same file");
            let id = server.id(&below("old.txt"));
            let root = tempfile::tempdir().unwrap();
            let run = || run(config(&server, EMAIL, root.path(), remote)).unwrap();
            run();
            run();
            server.take_log();
            std::fs::rename(root.path().join("old.txt"), root.path().join("new one.txt")).unwrap();

            assert_eq!(counts(&run()), [0; 6], "{user} {remote}");

            // The log only leaves out the folder of the user id.
            let mut log = server.take_log();
            log.retain(|l| !l.starts_with("PROPFIND"));
            assert_eq!(log, [format!("MOVE {}", below("old.txt"))]);
            let root_of_id = format!("{}/remote.php/dav/files/{encoded}", server.url);
            assert_eq!(
                server.destinations(),
                [format!("{root_of_id}{remote}/new%20one.txt")]
            );
            assert_eq!(server.id(&below("new one.txt")), id);
            assert_eq!(counts(&run()), [0; 6]);
        }
    }
}

/// The upgrade path: the folder was synced by a version that put the email in
/// the path, which servers before 35.0.4 accepted. The journal goes on, and
/// the first run with the id neither transfers nor deletes anything.
#[test]
fn an_account_signed_in_by_email_keeps_its_journal() {
    let server = Server::start_for(EMAIL);
    server.user_endpoint(404);
    server.mkdir("docs");
    for n in 0..10 {
        server.write(&format!("docs/f{n}.txt"), "synced");
    }
    let root = tempfile::tempdir().unwrap();
    let journal = root.path().join(".nextsync/state.db");
    let run = || run(config(&server, EMAIL, root.path(), "/docs")).unwrap();
    assert_eq!(counts(&run()), [10, 0, 0, 0, 0, 0]);
    run();
    server.take_log();
    run();
    let quiet = server.take_log();
    let identity = || {
        let db = native_engine::StateDb::open(&journal).unwrap();
        (db.get_meta("identity").unwrap(), db.load_all().unwrap())
    };
    let before = identity();

    server.set_user("alice");
    server.user_endpoint(200);

    assert_eq!(counts(&run()), [0; 6]);
    assert_eq!(server.take_log(), quiet, "no extra request");
    assert_eq!(format!("{:?}", identity()), format!("{before:?}"));
    assert!(!journal.with_file_name("state.db.previous").exists());

    // Nor does the journal mistake a later change for anything else.
    server.write("docs/f0.txt", "changed there");
    std::fs::write(root.path().join("f1.txt"), "changed here").unwrap();
    assert_eq!(counts(&run()), [1, 1, 0, 0, 0, 0]);
}

/// Without an answer the login name is used, as before. Where it is not the
/// id the run fails, and the next one asks again.
#[test]
fn a_failed_lookup_never_deletes_and_is_repeated() {
    for remote in ["", "/docs"] {
        let server = Server::start_for("alice");
        server.mkdir("docs");
        server.write("docs/a.txt", "a");
        server.user_endpoint(503);
        let root = tempfile::tempdir().unwrap();
        let sync = || run(config(&server, EMAIL, root.path(), remote));
        std::fs::write(root.path().join("mine.txt"), "mine").unwrap();

        assert_failed(sync());
        assert!(root.path().join("mine.txt").exists());
        assert_eq!(server.user_lookups(), 1, "one answer for the whole run");

        server.user_endpoint(200);
        assert_eq!(counts(&sync().unwrap()), [1, 1, 0, 0, 0, 0], "{remote}");
    }
}

#[test]
fn an_id_that_would_leave_the_user_folder_is_not_used() {
    for id in ["..", ".", "", "alice/../bob", "a\\\\b"] {
        let server = Server::start_for(id);
        let root = tempfile::tempdir().unwrap();

        assert_failed(run(config(&server, "alice", root.path(), "")));

        let log = server.take_log();
        assert!(
            log.iter().all(|l| l.contains("/dav/files/alice")),
            "{id:?}: {log:?}"
        );
    }
}
