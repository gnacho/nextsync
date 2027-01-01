//! Whole engine runs against an in-memory server: a rename on the server must
//! never replace something else that already has the new name on this side.

mod support;

use native_engine::{
    CancelToken, Engine, EngineConfig, Error, ExitState, NullSink, Progress, ProgressSink,
    Provider, SyncSummary,
};
use std::path::Path;
use support::{Pace, Server};

/// The deletion guard stays on, as in the application.
fn try_sync(
    server: &Server,
    root: &Path,
    sink: &dyn ProgressSink,
) -> native_engine::Result<SyncSummary> {
    try_sync_until(server, root, sink, &CancelToken::new())
}

fn try_sync_until(
    server: &Server,
    root: &Path,
    sink: &dyn ProgressSink,
    cancel: &CancelToken,
) -> native_engine::Result<SyncSummary> {
    Engine::new(config(server, root)).run(sink, cancel)
}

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
    let result = try_sync(server, root, &NullSink);
    assert!(result.is_ok(), "the run was refused: {result:?}");
    result.unwrap()
}

/// `action path` of every progress event.
#[derive(Default)]
struct Events(std::sync::Mutex<Vec<String>>);

impl ProgressSink for Events {
    fn event(&self, p: Progress) {
        let line = format!("{} {}", p.action, p.path);
        self.0.lock().unwrap().push(line);
    }
}

fn read(root: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(root.join(rel)).ok()
}

fn write_local(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(1000, 0)).unwrap();
}

/// Name and content of every conflicted copy in `dir`.
fn copies(dir: &Path) -> Vec<(String, String)> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .map(|entry| (entry.file_name().into_string().unwrap(), entry.path()))
        .filter(|(name, _)| name.contains("conflicted copy"))
        .map(|(name, path)| (name, std::fs::read_to_string(path).unwrap()))
        .collect()
}

/// Upload what the last run left behind, then expect nothing else to do.
fn assert_settles(server: &Server, root: &Path) {
    sync(server, root);
    assert_idle(server, root);
}

fn assert_idle(server: &Server, root: &Path) {
    let last = sync(server, root);
    assert_eq!(
        (
            last.downloaded,
            last.uploaded,
            last.deleted_local,
            last.deleted_remote,
            last.conflicts,
            last.errors
        ),
        (0, 0, 0, 0, 0, 0),
        "nothing left to do"
    );
}

#[test]
fn a_remote_rename_to_a_free_name_moves_the_local_file() {
    let server = Server::start();
    server.write("draft.txt", "draft");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.rename("draft.txt", "final.txt");
    server.take_log();
    let summary = sync(&server, root.path());

    assert_eq!((summary.conflicts, summary.errors), (0, 0));
    assert_eq!(read(root.path(), "draft.txt"), None);
    assert_eq!(read(root.path(), "final.txt").as_deref(), Some("draft"));
    let log = server.take_log();
    assert!(!log.iter().any(|line| line.starts_with("GET")), "{log:?}");
    assert_settles(&server, root.path());
}

#[test]
fn a_remote_rename_keeps_a_local_file_that_has_the_new_name() {
    let server = Server::start();
    server.write("draft.txt", "draft");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    write_local(root.path(), "final.txt", "my own text");
    server.rename("draft.txt", "final.txt");
    let summary = sync(&server, root.path());

    let kept = copies(root.path());
    assert_eq!(kept.len(), 1, "one conflicted copy: {kept:?}");
    assert_eq!(kept[0].1, "my own text");
    assert_eq!((summary.conflicts, summary.errors), (1, 0));
    assert_eq!(read(root.path(), "final.txt").as_deref(), Some("draft"));
    assert_eq!(read(root.path(), "draft.txt"), None);
    assert_settles(&server, root.path());
    assert_eq!(server.read("final.txt").as_deref(), Some("draft"));
    assert_eq!(server.read(&kept[0].0).as_deref(), Some("my own text"));
}

/// The folder merges by name: only the files that collide leave a copy.
#[test]
fn a_remote_folder_rename_keeps_the_local_folder_that_has_the_new_name() {
    let server = Server::start();
    server.mkdir("old");
    server.write("old/a.txt", "server a");
    server.write("old/b.txt", "server b");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    write_local(root.path(), "new/a.txt", "my a");
    write_local(root.path(), "new/c.txt", "my c");
    server.rename("old", "new");
    let summary = sync(&server, root.path());

    let dir = root.path().join("new");
    let kept = copies(&dir);
    assert_eq!(kept.len(), 1, "one conflicted copy: {kept:?}");
    assert_eq!(kept[0].1, "my a");
    assert_eq!((summary.conflicts, summary.errors), (1, 0));
    assert_eq!(read(&dir, "a.txt").as_deref(), Some("server a"));
    assert_eq!(read(&dir, "b.txt").as_deref(), Some("server b"));
    assert_eq!(read(&dir, "c.txt").as_deref(), Some("my c"));
    assert!(!root.path().join("old").exists());
    assert_settles(&server, root.path());
    assert_eq!(server.read("new/c.txt").as_deref(), Some("my c"));
}

/// The renamed file was also edited here, so its old name holds text that is
/// nowhere else. It goes back to the server, also when the first try fails.
#[test]
fn a_local_edit_of_the_renamed_file_survives_when_the_new_name_is_taken() {
    for failure in [None, Some(("MKCOL", "old")), Some(("PUT", "old/a.txt"))] {
        let server = Server::start();
        server.mkdir("old");
        server.write("old/a.txt", "server a");
        let root = tempfile::tempdir().unwrap();
        sync(&server, root.path());

        write_local(root.path(), "old/a.txt", "my edit");
        write_local(root.path(), "new/a.txt", "my other file");
        server.rename("old", "new");
        if let Some((method, path)) = failure {
            server.fail(method, path, 500, 1);
        }
        sync(&server, root.path());
        assert_settles(&server, root.path());

        let kept = copies(&root.path().join("new"));
        assert_eq!(kept.len(), 1, "{failure:?}: {kept:?}");
        assert_eq!(kept[0].1, "my other file");
        assert_eq!(
            read(root.path(), "new/a.txt").as_deref(),
            Some("server a"),
            "{failure:?}"
        );
        assert_eq!(
            read(root.path(), "old/a.txt").as_deref(),
            Some("my edit"),
            "{failure:?}"
        );
        assert_eq!(server.read("old/a.txt").as_deref(), Some("my edit"));
    }
}

/// The new name was free when the run was planned. Creating `notes` on the
/// server comes before the moves, so the file appears in between.
#[test]
fn a_remote_rename_keeps_a_file_created_during_the_run() {
    let server = Server::start();
    server.write("draft.txt", "draft");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    std::fs::create_dir(root.path().join("notes")).unwrap();
    server.rename("draft.txt", "final.txt");
    let late = root.path().to_path_buf();
    server.on("MKCOL", "notes", move || {
        write_local(&late, "final.txt", "just written");
    });
    let events = Events::default();
    let summary = try_sync(&server, root.path(), &events).unwrap();

    let kept = copies(root.path());
    assert_eq!(kept.len(), 1, "one conflicted copy: {kept:?}");
    assert_eq!(kept[0].1, "just written");
    assert_eq!((summary.conflicts, summary.errors), (1, 0));
    assert_eq!(summary.exit, ExitState::Conflict);
    let events = events.0.into_inner().unwrap();
    assert!(
        events.contains(&"conflict final.txt".to_string()),
        "{events:?}"
    );
    assert_eq!(read(root.path(), "final.txt").as_deref(), Some("draft"));
    assert_eq!(read(root.path(), "draft.txt"), None);
    assert_settles(&server, root.path());
    assert_eq!(server.read(&kept[0].0).as_deref(), Some("just written"));
}

/// `dir` with ten files on the server, each with its own content.
fn write_folder(server: &Server, dir: &str) {
    server.mkdir(dir);
    for n in 0..10 {
        server.write(&format!("{dir}/f{n}.txt"), &format!("{dir} {n}"));
    }
}

#[test]
fn replacing_a_synchronized_folder_with_another_one_does_not_stop_the_sync() {
    let server = Server::start();
    write_folder(&server, "live");
    write_folder(&server, "next");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.remove("live");
    server.rename("next", "live");
    let summary = sync(&server, root.path());

    assert_eq!((summary.conflicts, summary.errors), (0, 0));
    for n in 0..10 {
        assert_eq!(
            read(root.path(), &format!("live/f{n}.txt")),
            Some(format!("next {n}"))
        );
    }
    assert!(!root.path().join("next").exists());
    assert_idle(&server, root.path());
}

#[test]
fn a_large_folder_collision_does_not_stop_the_sync() {
    let server = Server::start();
    write_folder(&server, "old");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    for n in 0..10 {
        write_local(root.path(), &format!("new/f{n}.txt"), &format!("mine {n}"));
    }
    server.rename("old", "new");
    let summary = sync(&server, root.path());

    assert_eq!((summary.conflicts, summary.errors), (10, 0));
    let mut kept: Vec<String> = copies(&root.path().join("new"))
        .into_iter()
        .map(|(_, content)| content)
        .collect();
    kept.sort();
    let mine: Vec<String> = (0..10).map(|n| format!("mine {n}")).collect();
    assert_eq!(kept, mine);
    for n in 0..10 {
        assert_eq!(
            read(root.path(), &format!("new/f{n}.txt")),
            Some(format!("old {n}"))
        );
    }
    assert_settles(&server, root.path());
}

#[test]
fn a_mass_deletion_next_to_a_replaced_folder_is_still_refused() {
    let server = Server::start();
    for dir in ["live", "next", "gone"] {
        write_folder(&server, dir);
    }
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.remove("live");
    server.rename("next", "live");
    server.remove("gone");
    let result = try_sync(&server, root.path(), &NullSink);

    assert!(matches!(result, Err(Error::Safety(_))), "{result:?}");
    for n in 0..10 {
        for dir in ["live", "next", "gone"] {
            assert_eq!(
                read(root.path(), &format!("{dir}/f{n}.txt")),
                Some(format!("{dir} {n}"))
            );
        }
    }
}

#[test]
fn local_edits_in_a_large_folder_collision_are_uploaded_not_deleted() {
    let server = Server::start();
    write_folder(&server, "old");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    for n in 0..10 {
        write_local(root.path(), &format!("old/f{n}.txt"), &format!("edit {n}"));
        write_local(root.path(), &format!("new/f{n}.txt"), &format!("mine {n}"));
    }
    server.rename("old", "new");
    let summary = sync(&server, root.path());

    assert_eq!((summary.deleted_local, summary.errors), (0, 0));
    for n in 0..10 {
        let edited = format!("old/f{n}.txt");
        assert_eq!(read(root.path(), &edited), Some(format!("edit {n}")));
        assert_eq!(server.read(&edited), Some(format!("edit {n}")));
    }
    assert_eq!(copies(&root.path().join("new")).len(), 10);
    assert_settles(&server, root.path());
}

#[test]
fn a_local_edit_survives_when_its_folder_is_renamed_to_the_name_of_a_file() {
    let server = Server::start();
    server.mkdir("old");
    server.write("old/a.txt", "server a");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    write_local(root.path(), "old/a.txt", "my edit");
    write_local(root.path(), "new", "my file");
    server.rename("old", "new");
    let summary = try_sync(&server, root.path(), &NullSink).unwrap();

    assert_eq!(
        read(root.path(), "old/a.txt").as_deref(),
        Some("my edit"),
        "{summary:?}"
    );
    assert_eq!((summary.conflicts, summary.errors), (1, 0));
    assert_eq!(server.read("old/a.txt").as_deref(), Some("my edit"));
    let kept = copies(root.path());
    assert_eq!(kept.len(), 1, "one conflicted copy: {kept:?}");
    assert_eq!(kept[0].1, "my file");

    assert_settles(&server, root.path());
    assert_eq!(read(root.path(), "new/a.txt").as_deref(), Some("server a"));
    assert_eq!(read(root.path(), "old/a.txt").as_deref(), Some("my edit"));
}

#[test]
fn a_folder_renamed_to_the_name_of_a_file_is_downloaded_next_to_the_copy() {
    let server = Server::start();
    server.mkdir("old");
    server.write("old/a.txt", "server a");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    write_local(root.path(), "new", "my file");
    server.rename("old", "new");
    let summary = sync(&server, root.path());

    assert_eq!((summary.conflicts, summary.errors), (1, 0));
    assert_settles(&server, root.path());
    assert_eq!(read(root.path(), "new/a.txt").as_deref(), Some("server a"));
    assert_eq!(copies(root.path())[0].1, "my file");
    assert!(!root.path().join("old").exists());
}

/// The server can list one file at two places. When one of them goes, so does
/// its local copy, and the other place keeps the file on both sides.
#[test]
fn losing_one_of_two_places_of_the_same_files_keeps_the_other_complete() {
    let server = Server::start();
    write_folder(&server, "one");
    write_folder(&server, "two");
    for n in 0..10 {
        server.share_id(&format!("two/f{n}.txt"), &format!("one/f{n}.txt"));
    }
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.remove("one");
    server.take_log();
    let summary = sync(&server, root.path());

    assert_eq!((summary.conflicts, summary.errors), (0, 0));
    let writes: Vec<String> = server
        .take_log()
        .into_iter()
        .filter(|line| !line.starts_with("PROPFIND") && !line.starts_with("GET"))
        .collect();
    assert!(writes.is_empty(), "{writes:?}");
    for n in 0..10 {
        let (name, content) = (format!("two/f{n}.txt"), Some(format!("two {n}")));
        assert_eq!(read(root.path(), &name), content);
        assert_eq!(server.read(&name), content);
    }
    assert!(!root.path().join("one").exists());
    assert_idle(&server, root.path());
}

#[test]
fn a_large_folder_collision_that_was_interrupted_can_be_finished() {
    let server = Server::start();
    write_folder(&server, "old");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    for n in 0..10 {
        write_local(root.path(), &format!("new/f{n}.txt"), &format!("mine {n}"));
    }
    server.rename("old", "new");
    let cancel = CancelToken::new();
    let stop = cancel.clone();
    server.on("GET", "new/f9.txt", move || stop.cancel());
    let result = try_sync_until(&server, root.path(), &NullSink, &cancel);
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");

    assert_settles(&server, root.path());
    for n in 0..10 {
        assert_eq!(
            read(root.path(), &format!("new/f{n}.txt")),
            Some(format!("old {n}"))
        );
    }
    assert_eq!(copies(&root.path().join("new")).len(), 10);
    assert!(!root.path().join("old").exists());
}

/// A pass with a folder that cannot be listed downloads the new names and
/// deletes nothing. The next one has to be able to finish the job.
#[test]
fn a_renamed_folder_seen_with_an_incomplete_listing_is_finished_later() {
    let server = Server::start();
    write_folder(&server, "old");
    write_folder(&server, "other");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.rename("old", "new");
    server.write("other/f0.txt", "changed");
    server.fail("PROPFIND", "other", 500, 1);
    assert_eq!(sync(&server, root.path()).errors, 1);

    sync(&server, root.path());
    assert!(!root.path().join("old").exists());
    for n in 0..10 {
        assert_eq!(
            read(root.path(), &format!("new/f{n}.txt")),
            Some(format!("old {n}"))
        );
    }
    assert_settles(&server, root.path());
}

/// The server is listed folder by folder, so a rename in the middle can show
/// the files at both names. The old ones only go in the next pass.
#[test]
fn a_folder_renamed_while_the_server_is_listed_is_finished_later() {
    let server = Server::start();
    write_folder(&server, "old");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.mkdir("new");
    for n in 0..10 {
        let name = format!("new/f{n}.txt");
        server.write(&name, &format!("old {n}"));
        server.share_id(&name, &format!("old/f{n}.txt"));
    }
    sync(&server, root.path());
    assert!(root.path().join("old").exists());

    server.remove("old");
    sync(&server, root.path());
    assert!(!root.path().join("old").exists());
    for n in 0..10 {
        assert_eq!(
            read(root.path(), &format!("new/f{n}.txt")),
            Some(format!("old {n}"))
        );
    }
    assert_idle(&server, root.path());
}

/// The new names were already here and the user deleted them, while the old
/// ones were still waiting to go. Both deletions together take the last copy.
#[test]
fn deleting_the_new_names_does_not_excuse_the_old_ones() {
    let server = Server::start();
    write_folder(&server, "a");
    write_folder(&server, "other");
    for dir in ["rest1", "rest2", "rest3", "rest4"] {
        write_folder(&server, dir);
    }
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.rename("a", "b");
    server.write("other/f0.txt", "changed");
    server.fail("PROPFIND", "other", 500, 1);
    assert_eq!(sync(&server, root.path()).errors, 1);
    std::fs::remove_dir_all(root.path().join("b")).unwrap();
    let result = try_sync(&server, root.path(), &NullSink);

    assert!(matches!(result, Err(Error::Safety(_))), "{result:?}");
    assert_eq!(read(root.path(), "a/f0.txt").as_deref(), Some("a 0"));
    assert_eq!(server.read("b/f0.txt").as_deref(), Some("a 0"));
}

/// Files that moved into a folder the user deleted here are not taken with it:
/// the folder is not deleted recursively, the files survive on the server and
/// are downloaded (#412). The guard does not trip, because it is no longer a
/// mass deletion.
#[test]
fn files_moved_into_a_deleted_folder_are_not_taken_with_it() {
    let server = Server::start();
    for dir in ["a", "other", "rest"] {
        write_folder(&server, dir);
    }
    server.mkdir("b");
    server.write("b/first.txt", "first");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    server.rename("a", "c");
    server.write("other/f0.txt", "changed");
    server.fail("PROPFIND", "other", 500, 1);
    assert_eq!(sync(&server, root.path()).errors, 1);
    for n in 0..10 {
        server.rename(&format!("c/f{n}.txt"), &format!("b/f{n}.txt"));
    }
    server.remove("c");
    std::fs::remove_dir_all(root.path().join("b")).unwrap();
    std::fs::remove_dir_all(root.path().join("c")).unwrap();
    let result = try_sync(&server, root.path(), &NullSink);

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(server.read("b/f0.txt").as_deref(), Some("a 0"));
    assert_eq!(read(root.path(), "b/f0.txt").as_deref(), Some("a 0"));
    assert!(!server.exists("b/first.txt"));
}

/// After repeated refusals the download is skipped for a while (#416). The
/// local file stays in its copy, and the new name arrives after the wait.
#[test]
fn a_skipped_download_of_the_new_name_arrives_after_the_wait() {
    let server = Server::start();
    server.write("draft.txt", "draft");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    write_local(root.path(), "final.txt", "my own text");
    server.rename("draft.txt", "final.txt");
    // The first failure belongs to the conflict and does not count.
    server.fail("GET", "final.txt", 400, 4);
    for _ in 0..4 {
        assert_eq!(sync(&server, root.path()).errors, 1);
    }
    server.take_log();
    assert_eq!(sync(&server, root.path()).errors, 1);
    let log = server.take_log();
    assert!(!log.iter().any(|line| line.starts_with("GET")), "{log:?}");
    assert_eq!(server.read("final.txt").as_deref(), Some("draft"));
    assert_eq!(copies(root.path())[0].1, "my own text");

    rusqlite::Connection::open(root.path().join(".nextsync/state.db"))
        .unwrap()
        .execute("UPDATE failures SET at = at - 3601", [])
        .unwrap();
    assert_eq!(sync(&server, root.path()).downloaded, 1);
    assert_eq!(read(root.path(), "final.txt").as_deref(), Some("draft"));
    let kept = copies(root.path());
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].1, "my own text");
    assert_settles(&server, root.path());
}

/// A download cut halfway leaves a part (#419). Going on with it must not take
/// a file created at the new name in between.
#[test]
fn a_resumed_download_keeps_a_file_created_at_the_new_name() {
    let server = Server::start();
    server.write("draft.txt", "0123456789");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    write_local(root.path(), "final.txt", "first");
    server.rename("draft.txt", "final.txt");
    server.pace(Some(Pace {
        piece: 4,
        gap: std::time::Duration::ZERO,
        silent_after: Some(4),
    }));
    let mut cfg = config(&server, root.path());
    cfg.timeout = std::time::Duration::from_secs(1);
    let cut = Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap();
    assert_eq!(cut.errors, 1);
    let part = native_engine::transfer::temp_path(&root.path().join("final.txt"));
    assert_eq!(std::fs::read_to_string(&part).unwrap(), "0123");

    write_local(root.path(), "final.txt", "second");
    server.pace(None);
    assert_eq!(sync(&server, root.path()).conflicts, 1);

    assert_eq!(
        read(root.path(), "final.txt").as_deref(),
        Some("0123456789")
    );
    let mut kept: Vec<String> = copies(root.path()).into_iter().map(|c| c.1).collect();
    kept.sort();
    assert_eq!(kept, ["first", "second"]);
    assert!(!part.exists());
    assert_settles(&server, root.path());
}

/// A folder renamed on the server whose new name is partly taken here. What was
/// never uploaded keeps the old folder and goes up in the next run (#411 with
/// #417).
#[test]
fn an_unsent_file_survives_a_partial_folder_collision() {
    let server = Server::start();
    server.mkdir("old");
    server.write("old/a.txt", "server a");
    server.write("old/b.txt", "server b");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());

    write_local(root.path(), "old/unsent.txt", "only here");
    write_local(root.path(), "new/a.txt", "my a");
    server.rename("old", "new");
    let summary = sync(&server, root.path());

    assert_eq!((summary.conflicts, summary.errors), (1, 0));
    assert!(summary.another_sync_needed);
    assert_eq!(
        read(root.path(), "old/unsent.txt").as_deref(),
        Some("only here")
    );
    assert!(!root.path().join("old/a.txt").exists());
    assert_settles(&server, root.path());
    assert_eq!(server.read("old/unsent.txt").as_deref(), Some("only here"));
    assert_eq!(read(root.path(), "new/a.txt").as_deref(), Some("server a"));
    assert_eq!(read(root.path(), "new/b.txt").as_deref(), Some("server b"));
    assert_eq!(copies(&root.path().join("new"))[0].1, "my a");
}
