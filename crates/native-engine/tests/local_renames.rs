//! Whole engine runs against an in-memory server: a file renamed here is moved
//! on the server, and nothing is deleted there before its new name arrives
//! (#421).

mod support;

use native_engine::db::{DbEntry, StateDb};
use native_engine::{
    CancelToken, Engine, EngineConfig, Error, ExitState, NullSink, Progress, ProgressSink,
    Provider, SyncSummary,
};
use std::path::Path;
use std::sync::{Arc, Mutex};
use support::Server;

/// The deletion guard stays on, as in the application.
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
    cfg.exclude_patterns = vec!["*.tmp".to_string()];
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

fn write(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn rename(root: &Path, from: &str, to: &str) {
    let to = root.join(to);
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::rename(root.join(from), to).unwrap();
}

/// A synchronized tree; every file holds its own name.
fn synced(files: &[&str]) -> (Server, tempfile::TempDir) {
    let server = Server::start();
    for file in files {
        for (end, _) in file.match_indices('/') {
            if !server.exists(&file[..end]) {
                server.mkdir(&file[..end]);
            }
        }
        server.write(file, file);
    }
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());
    server.take_log();
    (server, root)
}

/// The requests that change something on the server or fetch a file.
fn work(server: &Server) -> Vec<String> {
    let mut log = server.take_log();
    log.retain(|line| !line.starts_with("PROPFIND"));
    log
}

/// One more run finds nothing to do.
fn assert_settled(server: &Server, root: &Path) {
    server.take_log();
    let summary = sync(server, root);
    assert_eq!(summary.exit, ExitState::Success);
    assert!(!summary.another_sync_needed);
    assert_eq!(work(server), [""; 0]);
    server.take_log();
    sync(server, root);
    assert_eq!(server.take_log(), ["PROPFIND "], "the journal is trusted");
}

#[test]
fn a_renamed_file_is_moved_and_keeps_its_identity() {
    let (server, root) = synced(&["a.txt", "keep.txt"]);
    let root = root.path();
    let id = server.id("a.txt");
    rename(root, "a.txt", "b ñ.txt");
    let summary = sync(&server, root);
    assert_eq!(summary.exit, ExitState::Success);
    assert_eq!((summary.uploaded, summary.deleted_remote), (0, 0));
    assert_eq!(work(&server), ["MOVE a.txt"]);
    assert!(!server.exists("a.txt"));
    assert_eq!(server.read("b ñ.txt").as_deref(), Some("a.txt"));
    assert_eq!(server.id("b ñ.txt"), id);
    assert_settled(&server, root);
}

#[test]
fn a_new_etag_after_the_move_is_journaled() {
    let (server, root) = synced(&["docs/a.txt"]);
    let root = root.path();
    server.change_etags_on_move();
    rename(root, "docs/a.txt", "docs/b.txt");
    sync(&server, root);
    assert_eq!(work(&server), ["MOVE docs/a.txt"]);
    assert_settled(&server, root);

    // And the next edit is a plain upload, not a conflict.
    write(root, "docs/b.txt", "edited");
    let summary = sync(&server, root);
    assert_eq!((summary.uploaded, summary.conflicts), (1, 0));
    assert_eq!(server.read("docs/b.txt").as_deref(), Some("edited"));
}

#[test]
fn a_file_moved_into_a_new_folder_finds_it_there() {
    let (server, root) = synced(&["a.txt"]);
    let root = root.path();
    rename(root, "a.txt", "new/deep/a.txt");
    assert_eq!(sync(&server, root).exit, ExitState::Success);
    assert_eq!(work(&server), ["MKCOL new", "MKCOL new/deep", "MOVE a.txt"]);
    assert_eq!(server.read("new/deep/a.txt").as_deref(), Some("a.txt"));
    assert_settled(&server, root);
}

#[test]
fn a_name_taken_meanwhile_is_not_replaced() {
    let (server, root) = synced(&["a.txt", "keep.txt"]);
    let root = root.path();
    rename(root, "a.txt", "b.txt");
    // Somebody takes the name after the listing.
    server.fail("MOVE", "a.txt", 412, 1);
    assert_eq!(sync(&server, root).exit, ExitState::Failed);
    assert_eq!(work(&server), ["MOVE a.txt"]);
    server.write("b.txt", "somebody else's");

    for _ in 0..3 {
        sync(&server, root);
    }
    // Theirs keeps the name; ours follows as a conflict copy, still the same
    // file on the server.
    assert_eq!(server.read("b.txt").as_deref(), Some("somebody else's"));
    assert_eq!(read(root, "b.txt").as_deref(), Some("somebody else's"));
    assert!(!server.exists("a.txt"));
    let log = work(&server);
    assert!(log.contains(&"MOVE a.txt".to_string()), "{log:?}");
    assert!(!log.iter().any(|l| l.starts_with("DELETE")), "{log:?}");
    assert_settled(&server, root);
}

#[test]
fn the_move_itself_does_not_overwrite() {
    let (server, root) = synced(&["a.txt", "docs/x"]);
    let root = root.path();
    rename(root, "a.txt", "docs/b.txt");
    let shared = Arc::new(server);
    let late = Arc::clone(&shared);
    let sink = OnEvent::new("move", move || late.write("docs/b.txt", "theirs"));
    let summary = Engine::new(config(&shared, root))
        .run(&sink, &CancelToken::new())
        .unwrap();
    assert_eq!(summary.exit, ExitState::Failed);
    assert_eq!(shared.read("docs/b.txt").as_deref(), Some("theirs"));
    assert_eq!(shared.read("a.txt").as_deref(), Some("a.txt"));
}

/// Calls `run` at the first event of `action`, before the request goes out.
struct OnEvent {
    action: &'static str,
    run: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl OnEvent {
    fn new(action: &'static str, run: impl FnOnce() + Send + 'static) -> Self {
        Self {
            action,
            run: Mutex::new(Some(Box::new(run))),
        }
    }
}

impl ProgressSink for OnEvent {
    fn event(&self, p: Progress) {
        if p.action == self.action {
            if let Some(run) = self.run.lock().unwrap().take() {
                run();
            }
        }
    }
}

#[test]
fn a_version_saved_just_before_the_move_is_not_taken_for_ours() {
    for if_match_works in [true, false] {
        let (server, root) = synced(&["a.txt", "keep.txt"]);
        let root = root.path();
        rename(root, "a.txt", "b.txt");
        let server = Arc::new(server);
        let late = Arc::clone(&server);
        let sink = OnEvent::new("move", move || {
            if if_match_works {
                late.write("a.txt", "a newer version");
            } else {
                // As if the server had moved it without looking.
                late.write("a.txt", "a newer version");
                late.rename("a.txt", "b.txt");
            }
        });
        Engine::new(config(&server, root))
            .run(&sink, &CancelToken::new())
            .unwrap();
        for _ in 0..3 {
            sync(&server, root);
        }
        let name = if if_match_works { "a.txt" } else { "b.txt" };
        assert_eq!(server.read(name).as_deref(), Some("a newer version"));
        assert_eq!(read(root, name).as_deref(), Some("a newer version"));
        assert_settled(&server, root);
    }
}

#[test]
fn an_answer_lost_after_the_move_is_not_a_failure() {
    let (server, root) = synced(&["a.txt", "keep.txt"]);
    let root = root.path();
    rename(root, "a.txt", "b.txt");
    let server = Arc::new(server);
    let late = Arc::clone(&server);
    server.fail("MOVE", "a.txt", 502, 1);
    let sink = OnEvent::new("move", move || late.rename("a.txt", "b.txt"));
    let summary = Engine::new(config(&server, root))
        .run(&sink, &CancelToken::new())
        .unwrap();
    assert_eq!(summary.exit, ExitState::Success);
    assert_settled(&server, root);
}

#[test]
fn a_move_the_journal_never_heard_of_is_not_a_conflict() {
    let (server, root) = synced(&["a.txt", "keep.txt"]);
    let root = root.path();
    rename(root, "a.txt", "b.txt");
    let server = Arc::new(server);
    let late = Arc::clone(&server);
    server.fail("MOVE", "a.txt", 502, 1);
    server.fail("PROPFIND", "b.txt", 502, 1);
    let sink = OnEvent::new("move", move || late.rename("a.txt", "b.txt"));
    let summary = Engine::new(config(&server, root))
        .run(&sink, &CancelToken::new())
        .unwrap();
    assert_eq!(summary.exit, ExitState::Failed);
    assert_eq!(read(root, "b.txt").as_deref(), Some("a.txt"));
    assert_settled(&server, root);
}

#[test]
fn a_refused_move_travels_as_an_upload_next_time() {
    let (server, root) = synced(&["a.txt", "keep.txt"]);
    let root = root.path();
    rename(root, "a.txt", "b.txt");
    server.fail("MOVE", "a.txt", 403, usize::MAX);
    assert_eq!(sync(&server, root).exit, ExitState::Failed);
    assert_eq!(server.read("a.txt").as_deref(), Some("a.txt"));
    server.take_log();
    assert_eq!(sync(&server, root).exit, ExitState::Success);
    assert_eq!(work(&server), ["PUT b.txt", "DELETE a.txt"]);
    assert_settled(&server, root);
}

#[test]
fn a_move_that_keeps_failing_travels_as_an_upload_after_three_runs() {
    let (server, root) = synced(&["a.txt", "keep.txt"]);
    let root = root.path();
    rename(root, "a.txt", "b.txt");
    server.fail("MOVE", "a.txt", 500, usize::MAX);
    for _ in 0..3 {
        assert_eq!(sync(&server, root).exit, ExitState::Failed);
        assert_eq!(work(&server), ["MOVE a.txt"]);
    }
    assert_eq!(sync(&server, root).exit, ExitState::Success);
    assert_eq!(work(&server), ["PUT b.txt", "DELETE a.txt"]);
    assert_settled(&server, root);
}

/// #478: a server error is named wherever a rename or a deletion meets it,
/// also in the look at a folder before it is deleted.
#[test]
fn a_server_error_in_a_rename_or_a_deletion_is_named() {
    for (method, path, status) in [
        ("MOVE", "a.txt", 500),
        ("DELETE", "docs", 503),
        ("PROPFIND", "docs", 500),
        ("PROPFIND", "docs/sub", 502),
    ] {
        let (server, root) = synced(&["a.txt", "docs/sub/b.txt", "keep.txt"]);
        let root = root.path();
        let kept = if method == "MOVE" {
            rename(root, "a.txt", "c.txt");
            "a.txt"
        } else {
            std::fs::remove_dir_all(root.join("docs")).unwrap();
            "docs"
        };
        server.fail(method, path, status, 1);

        let summary = sync(&server, root);
        assert_eq!(summary.exit, ExitState::Failed, "{method} {path}");
        let named = summary.server_failure.map(|f| (f.status, f.saving));
        assert_eq!(named, Some((status, true)), "{method} {path}");
        assert!(server.exists(kept), "{method} {path}");

        let summary = sync(&server, root);
        assert_eq!(summary.exit, ExitState::Success, "{method} {path}");
        assert_eq!(summary.server_failure, None);
        assert!(!server.exists(kept), "{method} {path}");
        assert_settled(&server, root);
    }
}

#[test]
fn a_locked_file_waits_for_its_move() {
    let (server, root) = synced(&["a.txt", "keep.txt"]);
    let root = root.path();
    rename(root, "a.txt", "b.txt");
    server.fail("MOVE", "a.txt", 423, 5);
    for _ in 0..5 {
        assert_eq!(sync(&server, root).exit, ExitState::Failed);
    }
    server.take_log();
    assert_eq!(sync(&server, root).exit, ExitState::Success);
    assert_eq!(work(&server), ["MOVE a.txt"]);
    assert_settled(&server, root);
}

#[test]
fn a_rename_that_was_undone_does_not_count_against_the_next() {
    let (server, root) = synced(&["a.txt", "keep.txt"]);
    let root = root.path();
    server.fail("MOVE", "a.txt", 500, 4);
    for _ in 0..2 {
        rename(root, "a.txt", "b.txt");
        sync(&server, root);
        sync(&server, root);
        rename(root, "b.txt", "a.txt");
        assert_eq!(sync(&server, root).exit, ExitState::Success);
    }
    server.take_log();
    rename(root, "a.txt", "b.txt");
    sync(&server, root);
    assert_eq!(work(&server), ["MOVE a.txt"]);
    assert_settled(&server, root);
}

/// An incomplete listing plans no renames, which does not mean that the rename
/// was undone.
#[test]
fn an_incomplete_listing_does_not_forget_a_refused_move() {
    let (server, root) = synced(&["a.txt", "docs/x"]);
    let root = root.path();
    rename(root, "a.txt", "b.txt");
    server.fail("MOVE", "a.txt", 403, usize::MAX);
    assert_eq!(sync(&server, root).exit, ExitState::Failed);

    server.write("docs/y", "makes the next run list the folder");
    server.fail("PROPFIND", "docs", 500, 1);
    server.fail("PUT", "b.txt", 500, 1);
    assert_eq!(sync(&server, root).exit, ExitState::Failed);
    assert!(server.exists("a.txt") && !server.exists("b.txt"));

    server.take_log();
    assert_eq!(sync(&server, root).exit, ExitState::Success);
    let log = work(&server);
    assert!(log.contains(&"PUT b.txt".to_string()), "{log:?}");
    assert!(!log.contains(&"MOVE a.txt".to_string()), "{log:?}");
}

/// Renamed and edited, so it travels as an upload plus a deletion.
fn rename_and_edit(root: &Path, from: &str, to: &str) {
    rename(root, from, to);
    write(root, to, "renamed and edited");
}

#[test]
fn a_rejected_upload_leaves_the_old_copy_until_it_works() {
    let (server, root) = synced(&["docs/a.txt", "keep.txt"]);
    let root = root.path();
    rename_and_edit(root, "docs/a.txt", "papers/b.txt");
    std::fs::remove_dir(root.join("docs")).unwrap();
    server.fail("PUT", "papers/b.txt", 500, 1);
    assert_eq!(sync(&server, root).exit, ExitState::Failed);
    assert_eq!(server.read("docs/a.txt").as_deref(), Some("docs/a.txt"));

    server.take_log();
    assert_eq!(sync(&server, root).exit, ExitState::Success);
    assert_eq!(work(&server), ["PUT papers/b.txt", "DELETE docs"]);
    assert_eq!(
        server.read("papers/b.txt").as_deref(),
        Some("renamed and edited")
    );
    assert!(!server.exists("docs"));
    assert_settled(&server, root);
}

#[test]
fn a_name_the_server_never_takes_keeps_the_old_copy_there() {
    let (server, root) = synced(&["a.txt", "keep.txt"]);
    let root = root.path();
    rename_and_edit(root, "a.txt", "b.txt");
    server.fail("PUT", "b.txt", 400, usize::MAX);
    for _ in 0..5 {
        let summary = sync(&server, root);
        assert_eq!(summary.exit, ExitState::Failed);
        assert!(!summary.another_sync_needed);
        assert!(server.exists("a.txt"));
    }
    // A name it does take frees the deletion.
    rename(root, "b.txt", "c.txt");
    assert_eq!(sync(&server, root).exit, ExitState::Success);
    assert!(server.exists("c.txt") && !server.exists("a.txt"));
    assert_settled(&server, root);
}

#[test]
fn a_lookalike_that_never_uploads_does_not_hold_a_deletion_for_good() {
    let (server, root) = synced(&["a.txt", "keep.txt"]);
    let root = root.path();
    // Same size and date, but another file: a.txt was really deleted.
    std::fs::copy(root.join("a.txt"), root.join("b.txt")).unwrap();
    let time = std::fs::metadata(root.join("a.txt"))
        .unwrap()
        .modified()
        .unwrap();
    std::fs::File::options()
        .write(true)
        .open(root.join("b.txt"))
        .unwrap()
        .set_modified(time)
        .unwrap();
    std::fs::remove_file(root.join("a.txt")).unwrap();
    server.fail("PUT", "b.txt", 400, usize::MAX);
    for _ in 0..3 {
        sync(&server, root);
        assert!(server.exists("a.txt"));
    }
    sync(&server, root);
    assert!(!server.exists("a.txt"));
}

#[test]
fn unrelated_deletions_do_not_wait_for_a_failed_upload() {
    let (server, root) = synced(&["gone.txt", "keep.txt"]);
    let root = root.path();
    // Created first: some file systems give a new file the inode of the last
    // one deleted, and then it could be that one, renamed and edited.
    write(root, "new.txt", "something else entirely");
    std::fs::remove_file(root.join("gone.txt")).unwrap();
    server.fail("PUT", "new.txt", 500, 1);
    sync(&server, root);
    assert_eq!(work(&server), ["PUT new.txt", "DELETE gone.txt"]);
}

/// Only the file that has the inode of the failed upload waits for it, whether
/// it was renamed and edited or a new file took the inode of a deleted one:
/// both look the same here.
#[test]
fn a_failed_upload_only_holds_back_the_deletion_with_its_inode() {
    let (server, root) = synced(&["a.txt", "gone.txt", "keep.txt"]);
    let root = root.path();
    rename_and_edit(root, "a.txt", "b.txt");
    std::fs::remove_file(root.join("gone.txt")).unwrap();
    server.fail("PUT", "b.txt", 507, 2);
    for sent in [
        vec!["PUT b.txt", "DELETE gone.txt"],
        vec!["PUT b.txt"],
        vec!["PUT b.txt", "DELETE a.txt"],
    ] {
        assert!(server.exists("a.txt"));
        sync(&server, root);
        assert_eq!(work(&server), sent);
    }
    assert!(!server.exists("a.txt"));
    assert_settled(&server, root);
}

#[test]
fn a_moved_folder_arrives_whole_and_the_old_one_goes_last() {
    let (server, root) = synced(&["docs/a", "docs/sub/b", "docs/sub/c", "keep.txt"]);
    let root = root.path();
    std::fs::rename(root.join("docs"), root.join("papers")).unwrap();
    let summary = sync(&server, root);
    assert_eq!(summary.exit, ExitState::Success);
    assert_eq!(
        work(&server),
        [
            "MKCOL papers",
            "MKCOL papers/sub",
            "MOVE docs/a",
            "MOVE docs/sub/b",
            "MOVE docs/sub/c",
            "DELETE docs"
        ]
    );
    assert!(!server.exists("docs"));
    assert_eq!(server.read("papers/sub/c").as_deref(), Some("docs/sub/c"));
    assert_settled(&server, root);
}

#[test]
fn a_folder_stays_while_one_of_its_files_could_not_be_moved() {
    let (server, root) = synced(&["docs/a", "docs/sub/b", "keep.txt"]);
    let root = root.path();
    std::fs::rename(root.join("docs"), root.join("papers")).unwrap();
    server.fail("MOVE", "docs/sub/b", 500, 1);
    assert_eq!(sync(&server, root).exit, ExitState::Failed);
    assert_eq!(server.read("docs/sub/b").as_deref(), Some("docs/sub/b"));
    assert_eq!(sync(&server, root).exit, ExitState::Success);
    assert!(!server.exists("docs"));
    assert_eq!(server.read("papers/sub/b").as_deref(), Some("docs/sub/b"));
    assert_settled(&server, root);
}

#[test]
fn a_file_that_arrives_in_the_old_folder_meanwhile_survives() {
    let (server, root) = synced(&["docs/a", "docs/sub/b", "keep.txt"]);
    let root = root.path();
    std::fs::rename(root.join("docs"), root.join("papers")).unwrap();
    let server = Arc::new(server);
    let late = Arc::clone(&server);
    let sink = OnEvent::new("move", move || late.write("docs/sub/new", "theirs"));
    let summary = Engine::new(config(&server, root))
        .run(&sink, &CancelToken::new())
        .unwrap();
    assert!(summary.another_sync_needed);
    for _ in 0..2 {
        sync(&server, root);
    }
    assert_eq!(server.read("docs/sub/new").as_deref(), Some("theirs"));
    assert_eq!(read(root, "docs/sub/new").as_deref(), Some("theirs"));
    assert_settled(&server, root);
}

#[test]
fn what_is_never_listed_keeps_the_old_folder() {
    let (server, root) = synced(&["docs/a", "keep.txt"]);
    let root = root.path();
    server.write("docs/theirs.tmp", "excluded here");
    sync(&server, root);
    sync(&server, root);
    std::fs::rename(root.join("docs"), root.join("papers")).unwrap();
    for _ in 0..3 {
        sync(&server, root);
    }
    assert_eq!(server.read("papers/a").as_deref(), Some("docs/a"));
    assert_eq!(
        server.read("docs/theirs.tmp").as_deref(),
        Some("excluded here")
    );
    assert_settled(&server, root);
}

#[test]
fn a_failed_upload_does_not_cost_the_old_folder_what_is_never_listed() {
    let (server, root) = synced(&["docs/a", "docs/b", "keep.txt"]);
    let root = root.path();
    server.write("docs/theirs.tmp", "excluded here");
    sync(&server, root);
    sync(&server, root);
    std::fs::rename(root.join("docs"), root.join("papers")).unwrap();
    write(root, "papers/b", "renamed and edited");
    server.fail("PUT", "papers/b", 500, 1);
    assert_eq!(sync(&server, root).exit, ExitState::Failed);
    for _ in 0..3 {
        sync(&server, root);
    }
    assert_eq!(
        server.read("docs/theirs.tmp").as_deref(),
        Some("excluded here")
    );
    assert_eq!(
        server.read("papers/b").as_deref(),
        Some("renamed and edited")
    );
    assert!(!server.exists("docs/a") && !server.exists("docs/b"));
    assert_settled(&server, root);
}

/// Without any transfer in the run, and with the excluded file further down.
#[test]
fn deleting_a_folder_keeps_what_is_never_listed() {
    // Enough files for the guard to let the folder go.
    let keep: Vec<String> = (0..40).map(|n| format!("keep{n}")).collect();
    let mut files = vec!["docs/a", "docs/sub/b", "docs/clean/c"];
    files.extend(keep.iter().map(String::as_str));
    let (server, root) = synced(&files);
    let root = root.path();
    server.write("docs/sub/theirs.tmp", "excluded here");
    sync(&server, root);
    sync(&server, root);
    server.take_log();
    std::fs::remove_dir_all(root.join("docs")).unwrap();
    assert!(sync(&server, root).another_sync_needed);
    assert_eq!(
        work(&server),
        ["DELETE docs/a", "DELETE docs/clean", "DELETE docs/sub/b"]
    );
    // The folder still exists there, so it comes back once, empty, and stays.
    sync(&server, root);
    assert!(root.join("docs/sub").is_dir() && !root.join("docs/clean").exists());
    assert_settled(&server, root);
    assert_eq!(
        server.read("docs/sub/theirs.tmp").as_deref(),
        Some("excluded here")
    );

    // Once nothing else is there, the deletion goes through.
    server.remove("docs/sub/theirs.tmp");
    sync(&server, root);
    std::fs::remove_dir_all(root.join("docs")).unwrap();
    sync(&server, root);
    assert!(!server.exists("docs"));
    assert_settled(&server, root);
    assert!(!root.join("docs").exists());
}

/// How many of `runs` runs in a row ask for another one.
fn runs_asking_for_more(server: &Server, root: &Path, runs: usize) -> usize {
    (0..runs)
        .filter(|_| sync_unguarded(server, root).another_sync_needed)
        .count()
}

/// For trees so small that the guard would stop the deletion.
fn sync_unguarded(server: &Server, root: &Path) -> SyncSummary {
    let mut cfg = config(server, root);
    cfg.delete_guard.enabled = false;
    Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap()
}

#[test]
fn a_folder_replaced_by_a_link_does_not_ask_for_runs_without_end() {
    let (server, root) = synced(&["docs/sub/b", "keep.txt"]);
    let root = root.path();
    server.write("docs/.h", "hidden here");
    sync(&server, root);
    sync(&server, root);
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::rename(root.join("docs"), elsewhere.path().join("docs")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path().join("docs"), root.join("docs")).unwrap();
    assert_eq!(runs_asking_for_more(&server, root, 12), 1);
    assert_eq!(server.read("docs/.h").as_deref(), Some("hidden here"));
    assert!(!server.exists("docs/sub"), "what left the folder is gone");
    assert_eq!(
        read(elsewhere.path(), "docs/sub/b").as_deref(),
        Some("docs/sub/b")
    );
}

/// The folder comes back empty once, and deleting it again is a new request.
#[test]
fn deleting_a_kept_folder_again_is_explained_again() {
    let (server, root) = synced(&["docs/a", "keep.txt"]);
    let root = root.path();
    server.write("docs/.h", "hidden here");
    sync(&server, root);
    sync(&server, root);
    for _ in 0..3 {
        std::fs::remove_dir_all(root.join("docs")).unwrap();
        assert_eq!(runs_asking_for_more(&server, root, 5), 1);
        assert!(root.join("docs").is_dir() && server.exists("docs/.h"));
    }
}

/// The scan does not list the file, so it is not the folder coming back.
#[test]
fn an_excluded_file_with_the_name_of_a_folder_is_not_the_folder() {
    let (server, root) = synced(&["old.part/a", "keep.txt"]);
    let root = root.path();
    std::fs::remove_dir_all(root.join("old.part")).unwrap();
    write(root, "old.part", "a partial download");
    assert_eq!(runs_asking_for_more(&server, root, 6), 0);
    assert!(!server.exists("old.part"));
}

/// The PROPFINDs of the run that follows deleting `folder`.
fn listings_to_delete(server: &Server, root: &Path, folder: &str) -> usize {
    std::fs::remove_dir_all(root.join(folder)).unwrap();
    server.take_log();
    sync_unguarded(server, root);
    let log = server.take_log();
    log.iter().filter(|l| l.starts_with("PROPFIND")).count()
}

#[test]
fn looking_for_what_stays_costs_a_few_requests_per_folder() {
    const DEPTH: usize = 50;
    let deepest = vec!["d"; DEPTH].join("/");
    let file = format!("{deepest}/a");
    for fails in [false, true] {
        let (server, root) = synced(&[&file, "keep.txt"]);
        let root = root.path();
        if fails {
            server.fail("PROPFIND", &deepest, 500, usize::MAX);
        } else {
            server.write(&format!("{deepest}/.h"), "hidden here");
            sync(&server, root);
            sync(&server, root);
        }
        let listings = listings_to_delete(&server, root, "d");
        assert!(listings <= 4 * DEPTH + 10, "{listings} (fails: {fails})");
        assert!(server.exists(&deepest));
    }
}

#[test]
fn what_arrives_after_a_refused_deletion_survives() {
    let (server, root) = synced(&["docs/sub/b", "docs/other/c", "keep.txt"]);
    let root = root.path();
    std::fs::remove_dir_all(root.join("docs")).unwrap();
    server.fail("DELETE", "docs", 423, 1);
    let server = Arc::new(server);
    let late = Arc::clone(&server);
    // The folder was looked at and nothing in it had to stay.
    let sink = OnEvent::new("delete", move || late.write("docs/sub/.h", "hidden here"));
    let mut cfg = config(&server, root);
    cfg.delete_guard.enabled = false;
    Engine::new(cfg).run(&sink, &CancelToken::new()).unwrap();
    for _ in 0..3 {
        sync_unguarded(&server, root);
    }
    assert_eq!(server.read("docs/sub/.h").as_deref(), Some("hidden here"));
    assert!(!server.exists("docs/other"));
    assert_settled(&server, root);
}

/// An ETag that did not move does not prove that nothing changed further down,
/// so every folder is walked right before its own deletion.
#[test]
fn what_arrives_deep_after_a_refused_deletion_survives_without_new_etags() {
    for late_file in ["docs/sub/new", "docs/sub/x/y/new", "docs/sub/x/y/.h"] {
        let (server, root) = synced(&["docs/sub/x/y/b", "keep.txt"]);
        let root = root.path();
        server.keep_etags_above();
        std::fs::remove_dir_all(root.join("docs")).unwrap();
        server.fail("DELETE", "docs", 423, 1);
        let server = Arc::new(server);
        let late = Arc::clone(&server);
        let sink = OnEvent::new("delete", move || late.write(late_file, "only there"));
        let mut cfg = config(&server, root);
        cfg.delete_guard.enabled = false;
        Engine::new(cfg).run(&sink, &CancelToken::new()).unwrap();
        assert!(server.take_log().contains(&"DELETE docs".to_string()));
        for run in 0..4 {
            assert_eq!(
                server.read(late_file).as_deref(),
                Some("only there"),
                "{late_file}, run {run}"
            );
            sync_unguarded(&server, root);
        }
    }
}

/// An older version uploaded the state of a folder configured inside this one,
/// and the journal still lists it (#428).
#[test]
fn a_moved_folder_leaves_an_uploaded_state_folder_alone() {
    let (server, root) = synced(&["docs/a", "keep.txt"]);
    let root = root.path();
    server.mkdir("docs/.nextsync");
    server.write("docs/.nextsync/state.db", "uploaded long ago");
    write(root, "docs/.nextsync/state.db", "the one in use");
    let meta = std::fs::metadata(root.join("docs/.nextsync/state.db")).unwrap();
    let db = StateDb::open(&native_engine::journal_path(root)).unwrap();
    db.upsert(&DbEntry {
        path: "docs/.nextsync/state.db".into(),
        is_dir: false,
        size: meta.len(),
        mtime: std::os::unix::fs::MetadataExt::mtime(&meta),
        etag: server.etag("docs/.nextsync/state.db"),
        fileid: None,
        inode: std::os::unix::fs::MetadataExt::ino(&meta),
    })
    .unwrap();
    drop(db);
    sync(&server, root);
    server.take_log();

    // One file of the state also leaves it, with its inode and date.
    std::fs::rename(root.join("docs"), root.join("papers")).unwrap();
    rename(root, "papers/.nextsync/state.db", "copy");
    sync(&server, root);

    let mut log = work(&server);
    log.sort();
    assert_eq!(log, ["MKCOL papers", "MOVE docs/a", "PUT copy"]);
    for _ in 0..2 {
        sync(&server, root);
    }
    assert_eq!(
        server.read("docs/.nextsync/state.db").as_deref(),
        Some("uploaded long ago")
    );
    assert!(!server.exists("papers/.nextsync"));
    assert_settled(&server, root);
}

#[test]
fn a_file_edited_on_the_server_during_the_transfers_is_not_deleted() {
    let (server, root) = synced(&["gone.txt", "keep.txt"]);
    let root = root.path();
    std::fs::remove_file(root.join("gone.txt")).unwrap();
    write(root, "new.txt", "something else entirely");
    let server = Arc::new(server);
    let late = Arc::clone(&server);
    let sink = OnEvent::new("upload", move || late.write("gone.txt", "edited there"));
    let summary = Engine::new(config(&server, root))
        .run(&sink, &CancelToken::new())
        .unwrap();
    assert!(summary.another_sync_needed);
    sync(&server, root);
    assert_eq!(server.read("gone.txt").as_deref(), Some("edited there"));
    assert_eq!(read(root, "gone.txt").as_deref(), Some("edited there"));
    assert_settled(&server, root);
}

#[test]
fn losing_the_session_at_the_deletions_keeps_the_uploads() {
    let (server, root) = synced(&["gone.txt", "keep.txt"]);
    let root = root.path();
    std::fs::remove_file(root.join("gone.txt")).unwrap();
    write(root, "new.txt", "something else entirely");
    server.fail("DELETE", "gone.txt", 401, 1);
    let result = Engine::new(config(&server, root)).run(&NullSink, &CancelToken::new());
    assert!(matches!(result, Err(Error::Auth(_))), "{result:?}");
    let summary = sync(&server, root);
    assert_eq!((summary.uploaded, summary.conflicts), (0, 0));
    assert!(!server.exists("gone.txt"));
    assert_settled(&server, root);
}

#[test]
fn a_mass_rename_does_not_trip_the_guard() {
    let names: Vec<String> = (0..60).map(|n| format!("f{n:02}")).collect();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let (server, root) = synced(&files);
    let root = root.path();
    for file in &files {
        rename(root, file, &format!("renamed-{file}"));
    }
    let summary = sync(&server, root);
    assert_eq!(summary.exit, ExitState::Success);
    assert!(work(&server).iter().all(|line| line.starts_with("MOVE")));
    assert_settled(&server, root);
}

/// A path that changed kind is left alone on both sides, as before.
#[test]
fn a_path_that_changed_kind_loses_nothing() {
    let (server, root) = synced(&["thing", "box/x", "keep.txt"]);
    let root = root.path();
    // The file becomes a folder that holds it, and the folder becomes a file.
    rename(root, "thing", "aside");
    rename(root, "aside", "thing/inside");
    rename(root, "box/x", "x");
    std::fs::remove_dir(root.join("box")).unwrap();
    write(root, "box", "now a file");
    for _ in 0..4 {
        sync(&server, root);
    }
    assert_eq!(server.read("thing").as_deref(), Some("thing"));
    assert_eq!(read(root, "thing/inside").as_deref(), Some("thing"));
    assert_eq!(server.read("x").as_deref(), Some("box/x"));
}
