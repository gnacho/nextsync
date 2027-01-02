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
