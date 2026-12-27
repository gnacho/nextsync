//! Whole engine runs against an in-memory server: a rename on the server must
//! never replace something else that already has the new name on this side.

mod support;

use native_engine::{CancelToken, Engine, EngineConfig, NullSink, Provider, SyncSummary};
use std::path::Path;
use support::Server;

fn sync(server: &Server, root: &Path) -> SyncSummary {
    let mut cfg = EngineConfig::new(
        Provider::Nextcloud,
        server.url.clone(),
        "user",
        "secret",
        root,
        "",
    );
    cfg.max_retries = 0;
    cfg.delete_guard.enabled = false;
    Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap()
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
    let summary = sync(&server, root.path());

    let kept = copies(root.path());
    assert_eq!(kept.len(), 1, "one conflicted copy: {kept:?}");
    assert_eq!(kept[0].1, "just written");
    assert_eq!(summary.errors, 0);
    assert_eq!(read(root.path(), "final.txt").as_deref(), Some("draft"));
    assert_eq!(read(root.path(), "draft.txt"), None);
    assert_settles(&server, root.path());
    assert_eq!(server.read(&kept[0].0).as_deref(), Some("just written"));
}
