//! Whole engine runs with local names that cannot be synchronized (#451): a
//! file that is still here under such a name is never deleted on the server.

mod support;

use native_engine::db::{DbEntry, StateDb};
use native_engine::{
    CancelToken, Engine, EngineConfig, Error, ExitState, NullSink, Provider, SyncSummary,
};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use support::Server;

/// `ñ` in Latin-1, as an old archive or disk would bring it, and a backslash.
const BAD: [&[u8]; 2] = [b"a\xf1o", b"a\\o"];

/// The deletion guard stays on, as in the application.
fn config(server: &Server, root: &Path) -> EngineConfig {
    let url = server.url.clone();
    let mut cfg = EngineConfig::new(Provider::Nextcloud, url, "user", "secret", root, "");
    cfg.max_retries = 0;
    cfg.exclude_patterns = vec!["*.tmp".to_string()];
    cfg
}

fn try_sync(server: &Server, root: &Path) -> native_engine::Result<SyncSummary> {
    Engine::new(config(server, root)).run(&NullSink, &CancelToken::new())
}

fn sync(server: &Server, root: &Path) -> SyncSummary {
    try_sync(server, root).unwrap()
}

fn at(root: &Path, name: &[u8]) -> PathBuf {
    root.join(OsStr::from_bytes(name))
}

fn write(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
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

/// Two runs that do nothing at all, and do not complain either.
fn assert_idle(server: &Server, root: &Path) {
    for _ in 0..2 {
        let summary = sync(server, root);
        assert_eq!((summary.exit, summary.errors), (ExitState::Success, 0));
        assert!(!summary.another_sync_needed);
        assert_eq!(work(server), [""; 0]);
    }
}

#[test]
fn a_new_file_or_folder_with_a_bad_name_is_left_out() {
    for bad in BAD {
        let (server, root) = synced(&["keep.txt"]);
        let root = root.path();
        std::fs::write(at(root, bad), "x").unwrap();
        let folder = at(root, &[bad, b"-dir"].concat());
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("inside.txt"), "x").unwrap();
        assert_idle(&server, root);
        assert!(folder.join("inside.txt").exists());
    }
}

#[test]
fn a_backslash_does_not_stand_for_a_folder() {
    // Several, because which of the two used to win depended on the disk.
    let files: Vec<String> = (0..8).map(|i| format!("{i}/b")).collect();
    let names: Vec<&str> = files.iter().map(String::as_str).collect();
    let (server, root) = synced(&names);
    let root = root.path();
    for file in &files {
        std::fs::write(root.join(file.replace('/', "\\")), "another file").unwrap();
    }
    assert_idle(&server, root);
    for file in &files {
        assert_eq!(server.read(file).as_deref(), Some(file.as_str()));
    }
}

#[test]
fn a_file_renamed_to_a_bad_name_stays_on_the_server() {
    for bad in BAD {
        let (server, root) = synced(&["old.txt", "keep.txt"]);
        let root = root.path();
        std::fs::rename(root.join("old.txt"), at(root, bad)).unwrap();
        assert_idle(&server, root);
        assert_eq!(server.read("old.txt").as_deref(), Some("old.txt"));

        // A name that can be used ends the matter as a plain rename.
        std::fs::rename(at(root, bad), root.join("new.txt")).unwrap();
        sync(&server, root);
        assert_eq!(work(&server), ["MOVE old.txt"]);
        assert_idle(&server, root);
    }
}

#[test]
fn a_file_edited_after_it_got_a_bad_name_stays_on_the_server() {
    let (server, root) = synced(&["old.txt", "keep.txt"]);
    let root = root.path();
    let bad = at(root, BAD[0]);
    std::fs::rename(root.join("old.txt"), &bad).unwrap();
    use std::io::Write;
    let mut file = std::fs::File::options().append(true).open(&bad).unwrap();
    file.write_all(b" and more").unwrap();
    drop(file);
    assert_idle(&server, root);
    assert!(server.exists("old.txt"));
}

/// What a move from another disk does: a new inode with the same date.
#[test]
fn a_file_copied_to_a_bad_name_stays_on_the_server() {
    let (server, root) = synced(&["old.txt", "keep.txt"]);
    let root = root.path();
    let (old, bad) = (root.join("old.txt"), at(root, BAD[0]));
    let date = std::fs::metadata(&old).unwrap().modified().unwrap();
    std::fs::copy(&old, &bad).unwrap();
    let copy = std::fs::File::options().write(true).open(&bad).unwrap();
    copy.set_modified(date).unwrap();
    std::fs::remove_file(old).unwrap();
    assert_idle(&server, root);
    assert!(server.exists("old.txt"));
}

#[test]
fn deleting_the_file_with_the_bad_name_deletes_the_old_one() {
    let (server, root) = synced(&["old.txt", "keep.txt"]);
    let root = root.path();
    let bad = at(root, BAD[0]);
    std::fs::rename(root.join("old.txt"), &bad).unwrap();
    assert_idle(&server, root);
    std::fs::remove_file(bad).unwrap();
    sync(&server, root);
    assert_eq!(work(&server), ["DELETE old.txt"]);
    assert_idle(&server, root);
}

#[test]
fn a_folder_renamed_to_a_bad_name_stays_whole_on_the_server() {
    let files = ["docs/a.txt", "docs/sub/b.txt", "keep.txt"];
    for bad in BAD {
        let (server, root) = synced(&files);
        let root = root.path();
        std::fs::rename(root.join("docs"), at(root, bad)).unwrap();
        // Also with what is no longer in it: nothing tells it from the rest.
        std::fs::remove_file(at(root, bad).join("sub/b.txt")).unwrap();
        assert_idle(&server, root);
        for file in files {
            assert!(server.exists(file), "{file}");
        }
        assert!(at(root, bad).join("a.txt").exists());
    }
}

/// The server changed one file meanwhile, so the folder comes back with it.
#[test]
fn a_folder_that_comes_back_does_not_give_up_the_rest() {
    let (server, root) = synced(&["docs/a.txt", "docs/sub/b.txt", "keep.txt"]);
    let root = root.path();
    std::fs::rename(root.join("docs"), at(root, BAD[0])).unwrap();
    server.write("docs/a.txt", "newer");
    sync(&server, root);
    assert_eq!(work(&server), ["GET docs/a.txt"]);
    assert_idle(&server, root);
    assert!(server.exists("docs/sub/b.txt"));
}

#[test]
fn a_file_moved_into_a_folder_with_a_bad_name_stays_on_the_server() {
    let (server, root) = synced(&["docs/a.txt", "docs/b.txt", "keep.txt"]);
    let root = root.path();
    let bad = at(root, BAD[0]);
    std::fs::create_dir(&bad).unwrap();
    std::fs::rename(root.join("docs/a.txt"), bad.join("a.txt")).unwrap();
    std::fs::remove_file(root.join("docs/b.txt")).unwrap();
    std::fs::remove_dir(root.join("docs")).unwrap();
    sync(&server, root);
    // The real deletion is applied, and not with the whole folder.
    assert_eq!(work(&server), ["DELETE docs/b.txt"]);
    assert!(server.exists("docs/a.txt"));
    assert_idle(&server, root);
}

#[test]
fn what_is_excluded_or_a_link_holds_nothing_back() {
    let (server, root) = synced(&["old.txt", "keep.txt"]);
    let root = root.path();
    std::fs::rename(root.join("old.txt"), at(root, b"\xff.tmp")).unwrap();
    std::os::unix::fs::symlink("keep.txt", at(root, b"\xff")).unwrap();
    sync(&server, root);
    assert_eq!(work(&server), ["DELETE old.txt"]);
}

/// Everything under a bad name is not an empty folder, and other files with
/// bad names do not make a mass deletion look small.
#[test]
fn the_deletion_guard_counts_what_is_really_deleted() {
    let files: Vec<String> = (0..20).map(|i| format!("docs/{i}.txt")).collect();
    let names: Vec<&str> = files.iter().map(String::as_str).collect();
    let (server, root) = synced(&names);
    let root = root.path();
    let bad = at(root, BAD[0]);
    std::fs::rename(root.join("docs"), &bad).unwrap();
    assert_idle(&server, root);

    std::fs::rename(&bad, root.join("docs")).unwrap();
    assert_idle(&server, root);
    // First, so that none takes the inode of a file deleted below.
    for i in 0..100 {
        std::fs::write(at(root, format!("\\{i}").as_bytes()), "other").unwrap();
    }
    for file in &files[..18] {
        std::fs::remove_file(root.join(file)).unwrap();
    }
    assert!(matches!(try_sync(&server, root), Err(Error::Safety(_))));
    assert_eq!(work(&server), [""; 0]);
}

/// Earlier versions created the folder on the server under a broken name.
#[test]
fn a_folder_sent_by_an_earlier_version_is_not_deleted() {
    for (bad, sent) in [(BAD[0], vec!["a\u{fffd}o"]), (BAD[1], vec!["a", "a/o"])] {
        let (server, root) = synced(&["keep.txt"]);
        let root = root.path();
        std::fs::create_dir(at(root, bad)).unwrap();
        for path in &sent {
            server.mkdir(path);
        }
        let last = sent.last().unwrap();
        if sent.len() > 1 {
            std::fs::create_dir(root.join(sent[0])).unwrap();
        }
        let db = StateDb::open(&root.join(".nextsync/state.db")).unwrap();
        db.upsert(&DbEntry {
            path: last.to_string(),
            is_dir: true,
            size: 0,
            mtime: 0,
            inode: std::fs::metadata(at(root, bad)).unwrap().ino(),
            etag: server.etag(last),
            fileid: Some(server.id(last).to_string()),
        })
        .unwrap();
        drop(db);
        assert_idle(&server, root);
        assert!(server.exists(last));
    }
}

/// Not a name that is odd here: the server refuses it, move and upload alike.
#[test]
fn a_file_renamed_to_a_name_the_server_refuses_stays_there() {
    let (server, root) = synced(&["old.txt", "keep.txt"]);
    let root = root.path();
    server.fail("MOVE", "old.txt", 400, usize::MAX);
    server.fail("PUT", "con:.txt", 400, usize::MAX);
    std::fs::rename(root.join("old.txt"), root.join("con:.txt")).unwrap();
    for _ in 0..6 {
        sync(&server, root);
        assert!(server.exists("old.txt"));
    }
    write(root, "other.txt", "x");
    sync(&server, root);
    assert!(server.exists("other.txt") && server.exists("old.txt"));
}

#[test]
fn a_bad_name_is_reported_once_and_again_when_it_changes() {
    let (server, root) = synced(&["keep.txt"]);
    let root = root.path();
    let told = || sync(&server, root).not_synced_local;
    std::fs::write(at(root, BAD[0]), "x").unwrap();
    std::fs::create_dir(at(root, b"d\xff")).unwrap();
    std::fs::write(at(root, b"d\xff/\xfe"), "x").unwrap();
    assert_eq!(told(), ["a\\xF1o", "d\\xFF"]);
    assert_eq!(told(), [""; 0]);
    std::fs::write(at(root, b"d\xff/more"), "x").unwrap();
    std::fs::write(at(root, BAD[1]), "x").unwrap();
    assert_eq!(told(), ["a\\o"]);
    std::fs::write(at(root, BAD[0]), "longer").unwrap();
    assert_eq!(told(), ["a\\xF1o"]);
    assert_eq!(told(), [""; 0]);
    std::fs::remove_file(at(root, BAD[0])).unwrap();
    assert_eq!(told(), [""; 0]);
}

/// The folder goes on the server, and the file the engine leaves out is the
/// only copy there is.
#[test]
fn a_folder_deleted_on_the_server_keeps_the_file_with_the_bad_name() {
    for bad in BAD {
        let (server, root) = synced(&["docs/a.txt", "docs/sub/b.txt", "keep.txt"]);
        let root = root.path();
        let odd = at(&root.join("docs/sub"), bad);
        std::fs::write(&odd, "only copy").unwrap();
        assert_idle(&server, root);
        server.remove("docs");
        for _ in 0..3 {
            sync(&server, root);
            assert_eq!(std::fs::read(&odd).unwrap(), b"only copy");
        }
        assert!(!root.join("docs/a.txt").exists());
    }
}

/// Nothing can be synchronized here any more, but the folder is not empty.
#[test]
fn a_deletion_next_to_only_bad_names_is_applied() {
    let (server, root) = synced(&["old.txt", "gone.txt"]);
    let root = root.path();
    std::fs::rename(root.join("old.txt"), at(root, BAD[0])).unwrap();
    std::fs::remove_file(root.join("gone.txt")).unwrap();
    sync(&server, root);
    assert_eq!(work(&server), ["DELETE gone.txt"]);
    assert_idle(&server, root);
}

/// What most editors do: a new file, which then takes the name.
fn save(path: &Path, content: &str) {
    let new = path.parent().unwrap().join("save.tmp");
    std::fs::write(&new, content).unwrap();
    std::fs::rename(new, path).unwrap();
}

/// `old.txt` is here as the first bad name, and was saved since.
fn saved_under_a_bad_name(files: &[&str]) -> (Server, tempfile::TempDir, PathBuf) {
    let (server, root) = synced(files);
    let bad = at(root.path(), BAD[0]);
    std::fs::rename(root.path().join("old.txt"), &bad).unwrap();
    assert_idle(&server, root.path());
    save(&bad, "saved with another length");
    (server, root, bad)
}

fn journal(root: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(root.join(".nextsync/state.db")).unwrap()
}

fn remembered(root: &Path) -> String {
    let query = "SELECT value FROM meta WHERE key = 'held_by_local_name'";
    journal(root)
        .query_row(query, [], |row| row.get(0))
        .unwrap()
}

#[test]
fn a_file_saved_by_an_editor_under_a_bad_name_stays_on_the_server() {
    for bad in BAD {
        for saves in [1, 10] {
            let (server, root) = synced(&["old.txt", "keep.txt"]);
            let root = root.path();
            let bad = at(root, bad);
            std::fs::rename(root.join("old.txt"), &bad).unwrap();
            assert_idle(&server, root);
            for i in 0..saves {
                save(&bad, &"x".repeat(20 + i));
                assert_idle(&server, root);
            }
            assert_eq!(server.read("old.txt").as_deref(), Some("old.txt"));

            // With a name that can be used it is a new file.
            std::fs::rename(&bad, root.join("new.txt")).unwrap();
            sync(&server, root);
            assert_eq!(work(&server), ["PUT new.txt", "DELETE old.txt"]);
            assert_idle(&server, root);
        }
    }
}

#[test]
fn deleting_the_saved_file_with_the_bad_name_deletes_the_old_one() {
    let (server, root, bad) = saved_under_a_bad_name(&["old.txt", "keep.txt"]);
    assert_idle(&server, root.path());
    assert!(remembered(root.path()).contains("old.txt"));
    std::fs::remove_file(bad).unwrap();
    sync(&server, root.path());
    assert_eq!(work(&server), ["DELETE old.txt"]);
    assert_idle(&server, root.path());
    // What is remembered goes with it.
    assert!(!remembered(root.path()).contains("old.txt"));
}

#[test]
fn a_saved_file_that_changes_to_another_bad_name_stays_on_the_server() {
    // Renamed, copied at once, and copied some runs before the first one goes.
    for way in 0..3 {
        let (server, root, first) = saved_under_a_bad_name(&["old.txt", "keep.txt"]);
        let root = root.path();
        assert_idle(&server, root);
        let second = at(root, b"second\xff");
        if way == 0 {
            std::fs::rename(&first, &second).unwrap();
        } else {
            std::fs::copy(&first, &second).unwrap();
            if way == 2 {
                assert_idle(&server, root);
            }
            std::fs::remove_file(&first).unwrap();
        }
        assert_idle(&server, root);
        save(&second, "and saved again");
        assert_idle(&server, root);
        assert!(server.exists("old.txt"), "{way}");
        std::fs::remove_file(second).unwrap();
        sync(&server, root);
        assert_eq!(work(&server), ["DELETE old.txt"], "{way}");
    }
}

#[test]
fn only_the_bad_name_that_holds_a_file_keeps_it() {
    for other_goes_first in [true, false] {
        let (server, root) = synced(&["old.txt", "keep.txt"]);
        let root = root.path();
        let other = at(root, b"other\xff");
        std::fs::write(&other, "another matter").unwrap();
        let bad = at(root, BAD[0]);
        std::fs::rename(root.join("old.txt"), &bad).unwrap();
        assert_idle(&server, root);
        save(&bad, "saved");
        assert_idle(&server, root);
        if other_goes_first {
            std::fs::remove_file(other).unwrap();
            assert_idle(&server, root);
        }
        std::fs::remove_file(bad).unwrap();
        sync(&server, root);
        assert_eq!(work(&server), ["DELETE old.txt"]);
    }
}

/// The folder is known by its inode, which a copy does not keep.
#[test]
fn a_copied_folder_with_a_bad_name_stays_whole_on_the_server() {
    let files = ["docs/a.txt", "docs/sub/b.txt", "keep.txt"];
    let (server, root) = synced(&files);
    let root = root.path();
    let bad = at(root, BAD[0]);
    std::fs::rename(root.join("docs"), &bad).unwrap();
    assert_idle(&server, root);
    let copy = at(root, b"copy\xff");
    std::fs::create_dir_all(copy.join("sub")).unwrap();
    std::fs::write(copy.join("a.txt"), "edited").unwrap();
    std::fs::remove_dir_all(bad).unwrap();
    assert_idle(&server, root);
    for file in files {
        assert!(server.exists(file), "{file}");
    }
    // A folder made again by the user has nothing to do with the old one.
    write(root, "docs/new.txt", "x");
    sync(&server, root);
    assert_eq!(work(&server), ["PUT docs/new.txt"]);
    std::fs::remove_file(root.join("docs/new.txt")).unwrap();
    sync(&server, root);
    assert_eq!(work(&server), ["DELETE docs/new.txt"]);
    assert!(server.exists("docs/a.txt") && server.exists("docs/sub/b.txt"));
}

#[test]
fn a_bad_name_that_was_there_holds_no_other_deletion() {
    for earlier_version in [false, true] {
        let (server, root) = synced(&["a.txt", "b.txt", "c.txt", "keep.txt"]);
        let root = root.path();
        std::fs::write(at(root, BAD[0]), "another matter").unwrap();
        assert_idle(&server, root);
        if earlier_version {
            // It stored nothing about this.
            let forget = "DELETE FROM meta WHERE key = 'held_by_local_name'";
            assert_eq!(journal(root).execute(forget, []).unwrap(), 1);
        }
        for file in ["a.txt", "b.txt", "c.txt"] {
            std::fs::remove_file(root.join(file)).unwrap();
        }
        sync(&server, root);
        let mut log = work(&server);
        log.sort();
        assert_eq!(log, ["DELETE a.txt", "DELETE b.txt", "DELETE c.txt"]);
    }
}

/// The name was there before, so only the inode says whose file it is now.
#[test]
fn a_saved_file_moved_over_another_bad_name_stays_on_the_server() {
    let (server, root) = synced(&["old.txt", "keep.txt"]);
    let root = root.path();
    let (bad, other) = (at(root, BAD[0]), at(root, b"other\xff"));
    std::fs::write(&other, "another matter").unwrap();
    assert_idle(&server, root);
    std::fs::rename(root.join("old.txt"), &bad).unwrap();
    assert_idle(&server, root);
    save(&bad, "saved");
    assert_idle(&server, root);
    std::fs::rename(bad, &other).unwrap();
    assert_idle(&server, root);
    assert!(server.exists("old.txt"));
    std::fs::remove_file(other).unwrap();
    sync(&server, root);
    assert_eq!(work(&server), ["DELETE old.txt"]);
}

/// It had the same tables, no inode for the folders it made, and nothing about
/// bad names.
#[test]
fn a_journal_of_the_version_before_is_used_without_syncing_again() {
    let (server, root) = synced(&["docs/a.txt", "old.txt", "keep.txt"]);
    let root = root.path();
    sync(&server, root);
    server.take_log();
    sync(&server, root);
    let quiet = server.take_log();
    let meta = |db: &rusqlite::Connection| -> Vec<(String, String)> {
        let query = "SELECT key, value FROM meta WHERE key NOT IN
                     ('held_by_local_name', 'unsynced_local', 'last_sync') ORDER BY key";
        let mut rows = db.prepare(query).unwrap();
        let rows = rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        rows.map(Result::unwrap).collect()
    };
    let db = journal(root);
    db.execute(
        "DELETE FROM meta WHERE key IN ('held_by_local_name', 'unsynced_local')",
        [],
    )
    .unwrap();
    db.execute("UPDATE entries SET inode = 0 WHERE is_dir = 1", [])
        .unwrap();
    let before = meta(&db);
    assert!(before.iter().any(|(key, _)| key == "user_id"));
    drop(db);

    sync(&server, root);
    assert_eq!(server.take_log(), quiet, "no extra request");
    assert_eq!(meta(&journal(root)), before);
    assert!(!root.join(".nextsync/state.db.previous").exists());

    // And it protects from then on.
    let bad = at(root, BAD[0]);
    std::fs::rename(root.join("old.txt"), &bad).unwrap();
    assert_idle(&server, root);
    save(&bad, "saved");
    assert_idle(&server, root);
    assert!(server.exists("old.txt"));
}

/// A rebuilt journal keeps what was remembered. If that is what was lost, no
/// deletion can be told from a bad name until those are gone.
#[test]
fn a_rebuilt_journal_deletes_nothing_it_cannot_explain() {
    for lost in [false, true] {
        let files = ["old.txt", "gone.txt", "keep.txt"];
        let (server, root, bad) = saved_under_a_bad_name(&files);
        let root = root.path();
        std::fs::remove_file(root.join("gone.txt")).unwrap();
        let db = journal(root);
        db.execute("INSERT INTO meta VALUES('rebuilt', '')", [])
            .unwrap();
        if lost {
            db.execute("DELETE FROM meta WHERE key = 'held_by_local_name'", [])
                .unwrap();
        }
        drop(db);
        sync(&server, root);
        let log = work(&server);
        assert_eq!(log.contains(&"DELETE gone.txt".to_string()), !lost);
        assert_idle(&server, root);
        assert!(server.exists("old.txt"));
        assert_eq!(server.exists("gone.txt"), lost);
        std::fs::remove_file(bad).unwrap();
        sync(&server, root);
        assert!(!server.exists("old.txt") && !server.exists("gone.txt"));
    }
}

/// The server may still take the upload back (#383) when the file gets a name
/// that cannot travel. It stays there, and is deleted once that name is gone.
#[test]
fn an_upload_to_confirm_that_gets_a_bad_name_stays_on_the_server() {
    for processed in [false, true] {
        let (server, root) = synced(&["old.txt", "keep.txt"]);
        let root = root.path();
        let sync = || {
            let mut cfg = config(&server, root);
            cfg.provider = Provider::OpenCloud;
            cfg.space_id = Some("space".to_string());
            let run = Engine::new(cfg).run(&NullSink, &CancelToken::new());
            assert_eq!(run.unwrap().errors, 0);
        };
        server.set_space("space");
        std::fs::remove_dir_all(root.join(".nextsync")).unwrap();
        sync();
        server.process_uploads();
        write(root, "old.txt", "edited, and longer");
        sync();
        let bad = at(root, BAD[0]);
        std::fs::rename(root.join("old.txt"), &bad).unwrap();
        server.set_processing("old.txt", !processed);
        server.take_log();
        for _ in 0..2 {
            sync();
            save(&bad, "saved");
        }
        server.set_processing("old.txt", false);
        sync();
        assert_eq!(work(&server), [""; 0], "{processed}");
        assert_eq!(
            server.read("old.txt").as_deref(),
            Some("edited, and longer")
        );
        std::fs::remove_file(bad).unwrap();
        sync();
        assert_eq!(work(&server), ["DELETE old.txt"], "{processed}");
    }
}

#[test]
fn without_a_journal_the_old_file_comes_back() {
    let (server, root, bad) = saved_under_a_bad_name(&["old.txt", "keep.txt"]);
    let root = root.path();
    std::fs::remove_dir_all(root.join(".nextsync")).unwrap();
    sync(&server, root);
    assert!(server.exists("old.txt") && root.join("old.txt").exists());
    assert!(bad.exists());
    assert_idle_after_fetch(&server, root);
}

/// A lost journal takes what it remembered with it (#485). Nothing is deleted
/// for that, and the one of another server, set aside here, is not asked.
#[test]
fn a_lost_journal_does_not_take_over_what_another_one_held() {
    let files = ["old.txt", "keep.txt"];
    let (first, root, bad) = saved_under_a_bad_name(&files);
    let root = root.path();
    let lose_the_journal = || {
        for end in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(root.join(format!(".nextsync/state.db{end}")));
        }
    };
    assert!(remembered(root).contains("old.txt"));
    let second = Server::start();
    for file in files {
        second.write(file, file);
    }
    sync(&second, root);
    assert!(!remembered(root).contains("old.txt"));
    std::fs::remove_file(root.join("old.txt")).unwrap();
    second.take_log();

    lose_the_journal();
    assert!(sync(&second, root).journal_rebuilt.is_some());
    assert_eq!(work(&second), ["GET old.txt"]);
    assert!(!remembered(root).contains("old.txt"));
    assert!(bad.exists());
    assert_idle(&second, root);

    std::fs::remove_file(root.join("old.txt")).unwrap();
    sync(&second, root);
    assert_eq!(work(&second), ["DELETE old.txt"]);
    assert_eq!(work(&first), [""; 0]);
    assert!(first.exists("old.txt"));
}

/// A disk that is not mounted looks empty. The run is refused, and what was
/// remembered is still there when the disk is back.
#[test]
fn a_refused_run_forgets_nothing() {
    let (server, root, bad) = saved_under_a_bad_name(&["old.txt", "a.txt", "b.txt"]);
    let root = root.path();
    let away = tempfile::tempdir_in(root.parent().unwrap()).unwrap();
    let mine = [root.join("a.txt"), root.join("b.txt"), bad];
    for path in &mine {
        std::fs::rename(path, away.path().join(path.file_name().unwrap())).unwrap();
    }
    assert!(matches!(try_sync(&server, root), Err(Error::Safety(_))));
    for path in &mine {
        std::fs::rename(away.path().join(path.file_name().unwrap()), path).unwrap();
    }
    assert_idle(&server, root);
    assert!(server.exists("old.txt"));
}

/// Same size and date, but another file: nothing tells them apart.
#[test]
fn a_deletion_that_waits_is_reported_once() {
    let (server, root) = synced(&["old.txt", "second.txt", "keep.txt"]);
    let root = root.path();
    let held_by = || sync(&server, root).deletions_held_by;
    let twin = |of: &str, name: &[u8]| {
        let date = std::fs::metadata(root.join(of)).unwrap().modified();
        std::fs::write(at(root, name), of.to_uppercase()).unwrap();
        let file = std::fs::File::options().write(true).open(at(root, name));
        file.unwrap().set_modified(date.unwrap()).unwrap();
    };
    twin("old.txt", b"twin\xff");
    assert_eq!(sync(&server, root).not_synced_local, ["twin\\xFF"]);
    assert_eq!(held_by(), [""; 0]);
    std::fs::remove_file(root.join("old.txt")).unwrap();
    assert_eq!(held_by(), ["twin\\xFF"]);
    assert_eq!(held_by(), [""; 0]);
    assert!(server.exists("old.txt"));
    std::fs::remove_file(at(root, b"twin\xff")).unwrap();
    assert_eq!(held_by(), [""; 0]);
    assert!(!server.exists("old.txt"));

    // One more deletion, one more notice.
    twin("second.txt", b"twin\xff");
    std::fs::remove_file(root.join("second.txt")).unwrap();
    assert_eq!(held_by(), ["twin\\xFF"]);
}

#[test]
fn a_partial_listing_does_not_repeat_what_was_reported() {
    let (server, root) = synced(&["docs/a.txt", "old.txt", "keep.txt"]);
    let root = root.path();
    std::fs::rename(root.join("old.txt"), at(root, BAD[0])).unwrap();
    assert_eq!(sync(&server, root).deletions_held_by, ["a\\xF1o"]);
    server.fail("PROPFIND", "docs", 403, 1);
    server.write("docs/b.txt", "b");
    let partial = sync(&server, root);
    assert_eq!(partial.unlisted.len(), 1);
    assert!(partial.deletions_held_by.is_empty());
    let summary = sync(&server, root);
    assert!(summary.unlisted.is_empty() && summary.deletions_held_by.is_empty());
    assert!(server.exists("old.txt"));
}

/// All empty files look the same, so they say nothing about each other.
#[test]
fn an_empty_file_with_a_bad_name_holds_no_other_empty_file() {
    let (server, root) = synced(&["keep.txt"]);
    let root = root.path();
    server.write("empty.txt", "");
    sync(&server, root);
    let date = std::fs::metadata(root.join("empty.txt")).unwrap();
    let bad = std::fs::File::create(at(root, BAD[0])).unwrap();
    bad.set_modified(date.modified().unwrap()).unwrap();
    assert_idle_after_fetch(&server, root);
    std::fs::remove_file(root.join("empty.txt")).unwrap();
    sync(&server, root);
    assert_eq!(work(&server), ["DELETE empty.txt"]);
}

fn assert_idle_after_fetch(server: &Server, root: &Path) {
    server.take_log();
    assert_idle(server, root);
}
