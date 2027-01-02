//! The journal belongs to one user of the server. When the same login answers
//! for another one, the run stops before it plans anything (#396).

mod support;

use native_engine::{
    user_id, CancelToken, Engine, EngineConfig, NullSink, Provider, Result, StateDb, SyncSummary,
};
use std::collections::BTreeMap;
use std::path::Path;
use support::Server;

const LOGIN: &str = "team@example.com";

fn config(provider: Provider, server: &Server, root: &Path, remote: &str) -> EngineConfig {
    let mut cfg = EngineConfig::new(provider, server.url.clone(), LOGIN, "secret", root, remote);
    cfg.max_retries = 0;
    cfg
}

fn run(cfg: EngineConfig) -> Result<SyncSummary> {
    Engine::new(cfg).run(&NullSink, &CancelToken::new())
}

fn sync(server: &Server, root: &Path) -> Result<SyncSummary> {
    run(config(Provider::Nextcloud, server, root, "/docs"))
}

fn assert_stopped(result: Result<SyncSummary>) {
    let error = result.expect_err("it must stop").to_string();
    assert!(error.contains("another user"), "{error}");
}

/// A new process knows no user id.
fn restart(server: &Server) {
    user_id::forget(&server.url, LOGIN);
}

fn sync_with_siblings(server: &Server, root: &Path, siblings: &[&Path]) -> Result<SyncSummary> {
    let mut cfg = config(Provider::Nextcloud, server, root, "/docs");
    cfg.sibling_journals = siblings
        .iter()
        .map(|root| native_engine::journal_path(root))
        .collect();
    run(cfg)
}

fn files(root: &Path) -> BTreeMap<String, String> {
    std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "txt"))
        .map(|e| {
            let name = e.file_name().into_string().unwrap();
            (name, std::fs::read_to_string(e.path()).unwrap())
        })
        .collect()
}

/// Everything the journal says.
fn journal(root: &Path) -> String {
    let db = rusqlite::Connection::open(native_engine::journal_path(root)).unwrap();
    let mut all = String::new();
    for query in [
        "SELECT path || etag || size FROM entries ORDER BY path",
        "SELECT key || value FROM meta ORDER BY key",
    ] {
        let mut stmt = db.prepare(query).unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
        rows.for_each(|row| all.push_str(&(row.unwrap() + "\n")));
    }
    all
}

fn user_of(root: &Path) -> Option<String> {
    let db = StateDb::open(&native_engine::journal_path(root)).unwrap();
    db.get_meta("user_id").unwrap()
}

fn forget_user(root: &Path) {
    rusqlite::Connection::open(native_engine::journal_path(root))
        .unwrap()
        .execute("DELETE FROM meta WHERE key = 'user_id'", [])
        .unwrap();
}

fn fill(server: &Server) {
    server.mkdir("docs");
    for n in 0..3 {
        server.write(&format!("docs/f{n}.txt"), "ana");
    }
}

/// Ana's folder, synced.
fn synced() -> (Server, tempfile::TempDir) {
    let server = Server::start_for("ana");
    fill(&server);
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path()).unwrap();
    (server, root)
}

/// The login is Eve's now, and so are the files.
fn becomes_eve(server: &Server, file: &str) {
    server.remove("docs");
    server.mkdir("docs");
    server.write(file, "eve");
    server.set_user("eve");
}

#[test]
fn another_user_changes_nothing_on_either_side() {
    for restarted in [true, false] {
        // Other names would delete Ana's files, and the same ones overwrite them.
        for file in ["docs/eve.txt", "docs/f0.txt"] {
            let (server, root) = synced();
            becomes_eve(&server, file);
            std::fs::write(root.path().join("new.txt"), "not uploaded yet").unwrap();
            std::fs::write(root.path().join("f1.txt"), "edited").unwrap();
            let (disk, before) = (files(root.path()), journal(root.path()));
            server.take_log();

            for _ in 0..2 {
                if restarted {
                    restart(&server);
                }
                assert_stopped(sync(&server, root.path()));
            }

            let log = server.take_log();
            if restarted {
                assert_eq!(log, [""; 0], "nothing was even listed");
            }
            // The answer of a moment ago only leads to Ana's own folder.
            let looked = |line: &String| line == "PROPFIND remote.php/dav/files/ana/docs";
            assert!(log.iter().all(looked), "{log:?}");
            assert_eq!(files(root.path()), disk);
            assert_eq!(journal(root.path()), before);
        }
    }
}

#[test]
fn a_dry_run_stops_too() {
    let (server, root) = synced();
    becomes_eve(&server, "docs/eve.txt");
    restart(&server);
    let mut cfg = config(Provider::Nextcloud, &server, root.path(), "/docs");
    cfg.dry_run = true;
    assert_stopped(run(cfg));
}

#[test]
fn it_goes_on_when_the_right_user_is_back() {
    let (server, root) = synced();
    server.set_user("eve");
    assert_stopped(sync(&server, root.path()));

    server.set_user("Ana");
    server.write("docs/f3.txt", "ana");
    std::fs::write(root.path().join("new.txt"), "new").unwrap();
    let summary = sync(&server, root.path()).unwrap();

    assert_eq!((summary.downloaded, summary.uploaded), (1, 1));
    assert_eq!((summary.deleted_local, summary.conflicts), (0, 0));
    assert_eq!(user_of(root.path()).as_deref(), Some("ana"));
}

/// Journals made before the id was kept take it from their next run, which has
/// nothing else to do.
#[test]
fn a_journal_without_a_user_adopts_the_current_one() {
    let (server, root) = synced();
    sync(&server, root.path()).unwrap();
    forget_user(root.path());
    restart(&server);

    let summary = sync(&server, root.path()).unwrap();

    assert_eq!((summary.downloaded, summary.uploaded), (0, 0));
    assert_eq!(user_of(root.path()).as_deref(), Some("ana"));
    server.set_user("eve");
    assert_stopped(sync(&server, root.path()));
}

/// The tables the journal has for the uploads, each with its rows.
fn upload_tables(root: &Path) -> Vec<(String, i64)> {
    let db = rusqlite::Connection::open(native_engine::journal_path(root)).unwrap();
    ["sent", "uploads"]
        .into_iter()
        .filter_map(|table| {
            let count = format!("SELECT COUNT(*) FROM {table}");
            let rows = db.query_row(&count, [], |r| r.get(0)).ok()?;
            Some((table.to_string(), rows))
        })
        .collect()
}

fn in_journal(root: &Path, statements: &str) {
    rusqlite::Connection::open(native_engine::journal_path(root))
        .unwrap()
        .execute_batch(statements)
        .unwrap();
}

/// A journal made before the uploads were kept apart knows its user already.
#[test]
fn a_journal_without_uploads_goes_on_with_its_user() {
    let (server, root) = synced();
    sync(&server, root.path()).unwrap();
    in_journal(root.path(), "DROP TABLE uploads; DROP TABLE sent;");

    // The user is checked before the tables are there.
    server.set_user("eve");
    restart(&server);
    assert_stopped(sync(&server, root.path()));
    assert_eq!(upload_tables(root.path()), []);

    server.set_user("ana");
    restart(&server);
    server.take_log();
    let summary = sync(&server, root.path()).unwrap();
    assert_eq!((summary.downloaded, summary.uploaded), (0, 0));
    let log = server.take_log();
    assert!(!log.iter().any(|line| line.starts_with("GET")), "{log:?}");
    assert_eq!(log.len(), 2, "the tree is not listed again: {log:?}");
    assert_eq!(user_of(root.path()).as_deref(), Some("ana"));
    let empty = [("sent".to_string(), 0), ("uploads".to_string(), 0)];
    assert_eq!(upload_tables(root.path()), empty);
}

/// What was sent as Ana is not looked for among the files of Eve.
#[test]
fn another_user_does_not_settle_the_uploads_left() {
    for restarted in [true, false] {
        let (server, root) = synced();
        in_journal(
            root.path(),
            "INSERT INTO uploads VALUES('f0.txt');
            INSERT INTO sent VALUES('f1.txt', 3, 1, 'f');",
        );
        becomes_eve(&server, "docs/f0.txt");
        server.write("docs/f1.txt", "eve");
        if restarted {
            restart(&server);
        }
        assert_stopped(sync(&server, root.path()));
        let left = [("sent".to_string(), 1), ("uploads".to_string(), 1)];
        assert_eq!(upload_tables(root.path()), left);
    }
}

/// Servers that never say who the user is work as before, and the login name
/// is not taken for an id.
#[test]
fn an_unknown_user_is_not_adopted() {
    let server = Server::start_for(LOGIN);
    server.user_endpoint(404);
    fill(&server);
    let root = tempfile::tempdir().unwrap();
    assert_eq!(sync(&server, root.path()).unwrap().downloaded, 3);
    assert_eq!(user_of(root.path()), None);
    server.write("docs/f3.txt", "ana");
    assert_eq!(sync(&server, root.path()).unwrap().downloaded, 1);
}

/// The id is asked for again in each run. When that fails the one in the
/// journal still leads to the right folder, also after a restart.
#[test]
fn a_failed_lookup_does_not_stop_a_known_user() {
    let (server, root) = synced();
    restart(&server);
    server.user_endpoint(503);
    server.write("docs/f3.txt", "ana");
    assert_eq!(sync(&server, root.path()).unwrap().downloaded, 1);
    assert_eq!(files(root.path()).len(), 4);
}

/// Nextcloud shows the folder of another user as an empty one. With the lookup
/// failing as well, that must not read as if everything had been deleted.
#[test]
fn the_folder_of_another_user_is_not_an_empty_one() {
    for known in [true, false] {
        let server = Server::start_for(if known { "ana" } else { LOGIN });
        server.write("a.txt", "ana");
        server.write("b.txt", "ana");
        server.show_others_as_empty();
        let root = tempfile::tempdir().unwrap();
        let sync = || {
            let mut cfg = config(Provider::Nextcloud, &server, root.path(), "");
            // It would stop this one, but offers to go on and delete them.
            cfg.delete_guard.enabled = false;
            run(cfg)
        };
        if !known {
            server.user_endpoint(503);
        }
        assert_eq!(sync().unwrap().downloaded, 2);
        restart(&server);
        server.user_endpoint(503);
        server.set_user("eve");

        for _ in 0..2 {
            sync().expect_err("it must stop");
        }

        assert_eq!(files(root.path()).len(), 2, "{known}");
    }
}

/// Removing the folder from the app sets its journal aside. Adding it again
/// with the same files, for a user whose id changed, moves nothing.
#[test]
fn adding_the_folder_again_keeps_the_files() {
    let (server, root) = synced();
    std::fs::write(root.path().join("new.txt"), "not uploaded yet").unwrap();
    server.set_user("ana2");
    assert_stopped(sync(&server, root.path()));

    native_engine::db::set_aside(&native_engine::journal_path(root.path())).unwrap();
    server.take_log();
    let summary = sync(&server, root.path()).unwrap();

    assert_eq!((summary.uploaded, summary.deleted_local), (1, 0));
    assert_eq!((summary.deleted_remote, summary.conflicts), (0, 0));
    assert_eq!(files(root.path()).len(), 4);
    assert_eq!(server.read("docs/new.txt").unwrap(), "not uploaded yet");
    assert_eq!(user_of(root.path()).as_deref(), Some("ana2"));
}

/// The folder was given to another account on purpose: its journal is of
/// another remote folder, as before (#371).
#[test]
fn another_login_still_starts_over() {
    let (server, root) = synced();
    server.set_user("eve");
    let mut cfg = config(Provider::Nextcloud, &server, root.path(), "/docs");
    cfg.username = "eve@example.com".into();
    assert_eq!(run(cfg).unwrap().deleted_local, 0);
    assert_eq!(user_of(root.path()).as_deref(), Some("eve"));
}

/// Another personal space would be a first sync that mixes the files of both.
#[test]
fn another_user_of_opencloud_changes_nothing() {
    for fixed in [None, Some("project".to_string())] {
        let server = Server::start_for("id-ana");
        server.set_space(fixed.as_deref().unwrap_or("space-ana"));
        fill(&server);
        let root = tempfile::tempdir().unwrap();
        let sync = || {
            let mut cfg = config(Provider::OpenCloud, &server, root.path(), "/docs");
            cfg.space_id = fixed.clone();
            run(cfg)
        };
        assert_eq!(sync().unwrap().downloaded, 3);
        assert_eq!(sync().unwrap().downloaded, 0);
        becomes_eve(&server, "docs/eve.txt");
        if fixed.is_none() {
            server.set_space("space-eve");
        }
        std::fs::write(root.path().join("new.txt"), "not uploaded yet").unwrap();
        let (disk, before) = (files(root.path()), journal(root.path()));
        server.take_log();

        for _ in 0..2 {
            restart(&server);
            assert_stopped(sync());
        }

        assert_eq!(server.take_log(), [""; 0]);
        assert_eq!(files(root.path()), disk);
        assert_eq!(journal(root.path()), before);
    }
}

/// Some folder did not run since before the id was kept. The journals of the
/// others in the account say whose files it has.
#[test]
fn a_journal_without_a_user_asks_its_siblings() {
    let (server, ana) = synced();
    let late = tempfile::tempdir().unwrap();
    sync(&server, late.path()).unwrap();
    forget_user(late.path());
    let sync = || sync_with_siblings(&server, late.path(), &[ana.path()]);
    becomes_eve(&server, "docs/eve.txt");
    let (disk, before) = (files(late.path()), journal(late.path()));
    server.take_log();

    for restarted in [false, true] {
        if restarted {
            restart(&server);
        }
        assert_stopped(sync());
    }

    assert_eq!(server.take_log(), [""; 0]);
    assert_eq!(files(late.path()), disk);
    assert_eq!(journal(late.path()), before);

    // Nobody to compare with the siblings: it waits for the next run.
    server.user_endpoint(503);
    let error = sync().expect_err("it must wait").to_string();
    assert!(error.contains("did not say which user"), "{error}");
    assert_eq!(files(late.path()), disk);

    server.user_endpoint(200);
    server.set_user("ana");
    sync().unwrap();
    assert_eq!(user_of(late.path()).as_deref(), Some("ana"));
}

#[test]
fn siblings_that_disagree_stop_a_journal_without_a_user() {
    let (server, ana) = synced();
    let (eve, late) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    sync(&server, late.path()).unwrap();
    forget_user(late.path());
    server.set_user("eve");
    sync(&server, eve.path()).unwrap();
    let siblings = [ana.path(), eve.path()];

    for (user, status) in [("ana", 200), ("eve", 200), ("eve", 503)] {
        server.set_user(user);
        server.user_endpoint(status);
        restart(&server);
        assert_stopped(sync_with_siblings(&server, late.path(), &siblings));
        assert_eq!(user_of(late.path()), None);
    }

    // One that knows its own user does not depend on them.
    server.set_user("ana");
    server.user_endpoint(200);
    sync_with_siblings(&server, ana.path(), &[eve.path()]).unwrap();
}

/// The folders of an account run one after another and share one answer.
#[test]
fn the_folders_of_an_account_ask_once() {
    for (provider, lookups) in [(Provider::Nextcloud, 1), (Provider::OpenCloud, 4)] {
        let server = Server::start_for("ana");
        if provider == Provider::OpenCloud {
            server.set_space("space");
        }
        fill(&server);
        let roots = [(); 4].map(|()| tempfile::tempdir().unwrap());
        let sync = |root: &tempfile::TempDir, password: &str| {
            let mut cfg = config(provider, &server, root.path(), "/docs");
            cfg.password = password.into();
            run(cfg).unwrap();
        };
        roots.iter().for_each(|root| sync(root, "secret"));
        restart(&server);
        let before = server.user_lookups();
        server.take_log();

        roots.iter().for_each(|root| sync(root, "secret"));

        assert_eq!(server.user_lookups() - before, lookups, "{provider:?}");
        let idle = server.take_log();
        let listed = idle.iter().filter(|l| l.starts_with("PROPFIND")).count();
        assert_eq!(listed, 2 * roots.len(), "{idle:?}");

        let before = server.user_lookups();
        sync(&roots[0], "another password");
        assert_eq!(server.user_lookups() - before, 1);
    }
}

/// The user changed right after another folder asked. Theirs looks empty, so
/// the server is asked again before anything is planned.
#[test]
fn a_shared_answer_does_not_hide_another_user() {
    for remote in ["", "/docs"] {
        let server = Server::start_for("ana");
        fill(&server);
        server.show_others_as_empty();
        let root = tempfile::tempdir().unwrap();
        let sync = || {
            let mut cfg = config(Provider::Nextcloud, &server, root.path(), remote);
            cfg.delete_guard.enabled = false;
            run(cfg)
        };
        sync().unwrap();
        std::fs::write(root.path().join("new.txt"), "not uploaded yet").unwrap();
        server.set_user("eve");
        let (disk, before) = (files(root.path()), journal(root.path()));
        server.take_log();

        assert_stopped(sync());

        let log = server.take_log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].starts_with("PROPFIND "), "{log:?}");
        assert_eq!(files(root.path()), disk);
        assert_eq!(journal(root.path()), before);
    }
}

/// A portal in front of the server answers in its place. None of it is an id,
/// so the next run has nothing wrong to compare with.
#[test]
fn an_answer_of_something_else_is_not_an_id() {
    for body in [r#"{"id":"session-8f2"}"#, "<html>sign in</html>", "{}"] {
        let (server, root) = synced();
        for known in [true, false] {
            if !known {
                forget_user(root.path());
            }
            restart(&server);
            server.user_answer(Some(body));
            let _ = sync(&server, root.path());
            assert_eq!(user_of(root.path()).is_some(), known, "{body}");
            assert_eq!(files(root.path()).len(), 3);

            server.user_answer(None);
            restart(&server);
            sync(&server, root.path()).unwrap();
            assert_eq!(user_of(root.path()).as_deref(), Some("ana"), "{body}");
        }
    }
}

/// Without the check a folder of OpenCloud would start over in the space of
/// another user, as its path does not hold the id.
#[test]
fn siblings_hold_a_journal_while_the_server_does_not_answer() {
    let server = Server::start_for("ana");
    server.set_space("space-ana");
    fill(&server);
    let (ana, late) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let sync = |root: &Path| {
        let mut cfg = config(Provider::OpenCloud, &server, root, "/docs");
        cfg.sibling_journals = vec![native_engine::journal_path(ana.path())];
        run(cfg)
    };
    sync(ana.path()).unwrap();
    sync(late.path()).unwrap();
    forget_user(late.path());
    becomes_eve(&server, "docs/eve.txt");
    server.set_space("space-eve");
    server.user_endpoint(503);
    let before = journal(late.path());
    server.take_log();

    sync(late.path()).expect_err("it must wait");

    assert_eq!(server.take_log(), [""; 0]);
    assert_eq!(files(late.path()).len(), 3);
    assert_eq!(journal(late.path()), before);
}
