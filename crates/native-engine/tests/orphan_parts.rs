//! Partial downloads whose file is gone from the server (#452).

mod support;

use native_engine::transfer::temp_path;
use native_engine::{CancelToken, Engine, EngineConfig, NullSink, Provider, SyncSummary};
use std::path::Path;
use std::time::Duration;
use support::{Pace, Server};

const NEW: &str = "0123456789";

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
    cfg.multipart_streams = 2;
    cfg.multipart_threshold = if ranges { 1 } else { u64::MAX };
    cfg
}

fn run(cfg: EngineConfig) -> SyncSummary {
    Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .unwrap()
}

fn sync(server: &Server, root: &Path) -> SyncSummary {
    run(config(server, root, false))
}

/// Every file below `root` but the journal and the bystanders, sorted.
fn files(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(dir) = open.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            if rel == ".nextsync" || rel.len() == 5 && rel.ends_with(".txt") {
                continue;
            }
            if path.is_dir() {
                open.push(path);
            } else {
                found.push(rel);
            }
        }
    }
    found.sort();
    found
}

fn temps(root: &Path) -> Vec<String> {
    let mut found = files(root);
    found.retain(|name| name.contains(".part"));
    found
}

/// Start downloading `rel` and have the server go silent after two bytes.
fn cut_download(server: &Server, root: &Path, rel: &str, ranges: bool) {
    server.pace(Some(Pace {
        piece: 2,
        gap: Duration::ZERO,
        silent_after: Some(2),
    }));
    let summary = run(config(server, root, ranges));
    server.pace(None);
    assert!(summary.errors > 0, "the download was not cut");
    let left = if ranges { 3 } else { 2 };
    assert!(temps(root).len() >= left - 1, "{:?}", temps(root));
    assert!(temp_path(&root.join(rel)).exists());
}

/// A synchronized `docs/keep.txt`, then `docs/video.mp4` cut half way.
fn cut_in_docs(ranges: bool) -> (Server, tempfile::TempDir) {
    let server = Server::start();
    server.mkdir("docs");
    server.write("docs/keep.txt", "keep");
    // Enough besides for the mass delete guard not to mind losing `docs`.
    for n in 0..9 {
        server.write(&format!("{n}.txt"), "other");
    }
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());
    server.write("docs/video.mp4", NEW);
    cut_download(&server, root.path(), "docs/video.mp4", ranges);
    (server, root)
}

/// Leave the files a cut download leaves, as something else than this journal
/// would have.
fn leave(part: &Path, etag: &str) {
    std::fs::write(part, "theirs").unwrap();
    std::fs::write(format!("{}.etag", part.display()), etag).unwrap();
}

#[test]
fn a_partial_download_goes_when_the_file_is_deleted_on_the_server() {
    let (server, root) = cut_in_docs(false);
    server.remove("docs/video.mp4");

    let summary = sync(&server, root.path());

    assert_eq!(files(root.path()), ["docs/keep.txt"]);
    assert_eq!(
        (
            summary.errors,
            summary.deleted_local,
            summary.deleted_remote
        ),
        (0, 0, 0)
    );
    assert!(summary.leftovers.is_empty());
}

#[test]
fn a_ranged_download_leaves_none_of_its_three_files() {
    let (server, root) = cut_in_docs(true);
    assert_eq!(temps(root.path()).len(), 2, "{:?}", temps(root.path()));
    // A range that did finish leaves its list behind.
    let part = temp_path(&root.path().join("docs/video.mp4"));
    std::fs::write(format!("{}.ranges", part.display()), "0-4\n").unwrap();
    server.remove("docs/video.mp4");

    run(config(&server, root.path(), true));

    assert_eq!(files(root.path()), ["docs/keep.txt"]);
}

#[test]
fn a_rename_on_the_server_takes_the_old_partial_download_away() {
    let (server, root) = cut_in_docs(false);
    server.rename("docs/video.mp4", "docs/film.mp4");

    sync(&server, root.path());

    assert_eq!(files(root.path()), ["docs/film.mp4", "docs/keep.txt"]);
}

#[test]
fn an_excluded_file_is_not_waited_for() {
    let (server, root) = cut_in_docs(false);
    let mut cfg = config(&server, root.path(), false);
    cfg.exclude_patterns = vec!["*.mp4".into()];

    run(cfg);

    assert_eq!(files(root.path()), ["docs/keep.txt"]);
}

#[test]
fn a_folder_deleted_on_the_server_goes_with_its_partial_download() {
    let (server, root) = cut_in_docs(false);
    server.remove("docs/video.mp4");
    server.remove("docs/keep.txt");
    server.remove("docs");

    let summary = sync(&server, root.path());

    assert_eq!(summary.errors, 0);
    assert!(!root.path().join("docs").exists());
    assert!(!server.exists("docs"));
}

/// Both sides renamed the folder: the download goes on under the new name.
#[test]
fn a_partial_download_that_moved_with_its_folder_is_resumed() {
    let (server, root) = cut_in_docs(false);
    let root = root.path();
    server.rename("docs", "papers");
    std::fs::rename(root.join("docs"), root.join("papers")).unwrap();
    // The first run under the new name fails too: the part has to wait for it.
    server.fail("GET", "papers/video.mp4", 500, 1);

    sync(&server, root);
    assert!(temp_path(&root.join("papers/video.mp4")).exists());
    sync(&server, root);

    assert_eq!(files(root), ["papers/keep.txt", "papers/video.mp4"]);
}

#[test]
fn a_partial_download_of_a_file_that_is_still_there_is_resumed() {
    for changed in [false, true] {
        let (server, root) = cut_in_docs(false);
        if changed {
            server.write("docs/video.mp4", "abcdefghij");
        }

        let summary = sync(&server, root.path());

        assert_eq!(summary.downloaded, 1);
        assert_eq!(temps(root.path()), Vec::<String>::new());
    }
}

/// A file never downloaded has no journal row, so a listing taken from the
/// journal lacks it. The server is asked about it, not the listing.
#[test]
fn a_listing_without_the_file_is_not_enough() {
    let (server, root) = cut_in_docs(false);
    // Nothing moved: these runs take the whole tree from the journal or from
    // the ETag of the folder, and the download keeps failing.
    server.fail("GET", "docs/video.mp4", 500, 3);
    for _ in 0..3 {
        sync(&server, root.path());
        assert!(temp_path(&root.path().join("docs/video.mp4")).exists());
    }
}

#[test]
fn a_server_that_cannot_be_asked_removes_nothing() {
    for (method, path) in [("PROPFIND", "docs/video.mp4"), ("PROPFIND", "docs")] {
        let (server, root) = cut_in_docs(false);
        server.remove("docs/video.mp4");
        server.fail(method, path, 503, 10);

        let _ =
            Engine::new(config(&server, root.path(), false)).run(&NullSink, &CancelToken::new());

        assert!(
            temp_path(&root.path().join("docs/video.mp4")).exists(),
            "removed with {method} {path} failing"
        );
    }
}

/// Only what the journal says this engine started is removed.
#[test]
fn files_that_look_like_partial_downloads_of_others_stay() {
    let (server, root) = cut_in_docs(false);
    let root = root.path();
    server.remove("docs/video.mp4");
    // A browser or a torrent client, then the same names the engine uses.
    std::fs::write(root.join("docs/video.mp4.part"), "theirs").unwrap();
    let named = temp_path(&root.join("docs/setup.iso"));
    leave(&named, "\"e1\"");
    // The name of the cut download, but another version in it.
    let reused = temp_path(&root.join("docs/video.mp4"));
    leave(&reused, "\"another\"");
    // Its file is on the server: nothing to say about this one.
    leave(&temp_path(&root.join("docs/keep.txt")), "\"e1\"");

    let first = sync(&server, root);

    assert!(root.join("docs/video.mp4.part").exists());
    for part in [&named, &reused] {
        assert_eq!(std::fs::read_to_string(part).unwrap(), "theirs");
    }
    assert_eq!(first.leftovers.len(), 2, "{:?}", first.leftovers);
    // A warning is not a deletion.
    assert_eq!((first.deleted_local, first.deleted_remote), (0, 0));
    // Said once.
    assert!(sync(&server, root).leftovers.is_empty());
}

/// A copy of the engine's own partial download belongs to whoever made it,
/// whatever becomes of the original and wherever its folder sorts.
#[test]
fn a_copy_of_a_partial_download_stays() {
    for folder in ["backup", "zbackup"] {
        for then in ["deleted on the server", "downloaded", "deleted here"] {
            let (server, root) = cut_in_docs(false);
            let root = root.path();
            let part = temp_path(&root.join("docs/video.mp4"));
            let copy = root.join(folder).join(part.file_name().unwrap());
            std::fs::create_dir(root.join(folder)).unwrap();
            for suffix in ["", ".etag"] {
                std::fs::copy(
                    format!("{}{suffix}", part.display()),
                    format!("{}{suffix}", copy.display()),
                )
                .unwrap();
            }
            match then {
                "deleted on the server" => server.remove("docs/video.mp4"),
                "deleted here" => std::fs::remove_dir_all(root.join("docs")).unwrap(),
                _ => {}
            }

            for pass in 1..=3 {
                let _ =
                    Engine::new(config(&server, root, false)).run(&NullSink, &CancelToken::new());
                assert!(copy.exists(), "{folder}, {then}: gone in pass {pass}");
            }
            if then != "deleted here" {
                assert!(!part.exists(), "{folder}, {then}: the original stayed");
            }
        }
    }
}

#[test]
fn after_the_journal_is_lost_nothing_is_removed_and_the_user_is_told() {
    let (server, root) = cut_in_docs(false);
    let root = root.path();
    let foreign = temp_path(&root.join("docs/setup.iso"));
    leave(&foreign, "\"e1\"");
    server.remove("docs/video.mp4");
    std::fs::remove_dir_all(root.join(".nextsync")).unwrap();

    let summary = sync(&server, root);

    assert!(temp_path(&root.join("docs/video.mp4")).exists());
    assert!(foreign.exists());
    assert_eq!(summary.leftovers.len(), 2, "{:?}", summary.leftovers);
}

/// 0.44.24 named its temporary file `<name>.part` and kept no record of it.
#[test]
fn the_partial_download_of_an_older_version_is_named_not_removed() {
    let server = Server::start();
    server.write("keep.txt", "keep");
    server.write("there.mp4", NEW);
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    sync(&server, root);
    leave(&root.join("gone.mp4.part"), "\"e1\"");
    leave(&root.join("there.mp4.part"), "\"e1\"");

    let summary = sync(&server, root);

    assert_eq!(summary.leftovers, ["gone.mp4.part"]);
    assert_eq!(temps(root).len(), 4);
}

/// A folder that became a link leads out of the synchronized folder.
#[test]
fn nothing_is_removed_through_a_link() {
    let (server, root) = cut_in_docs(false);
    let outside = tempfile::tempdir().unwrap();
    let moved = outside.path().join("docs");
    std::fs::rename(root.path().join("docs"), &moved).unwrap();
    std::os::unix::fs::symlink(&moved, root.path().join("docs")).unwrap();
    server.remove("docs/video.mp4");

    let _ = Engine::new(config(&server, root.path(), false)).run(&NullSink, &CancelToken::new());

    assert!(temp_path(&moved.join("video.mp4")).exists());
}

/// Only the path noted in the journal proves ownership: a part that travelled
/// with a renamed folder cannot be told from a copy. It stays and is named.
#[test]
fn a_part_moved_with_a_local_folder_stays_and_is_named_once() {
    let (server, root) = cut_in_docs(false);
    let root = root.path();
    std::fs::rename(root.join("docs"), root.join("papers")).unwrap();
    let moved = temp_path(&root.join("papers/video.mp4"));

    let said: usize = (0..3).map(|_| sync(&server, root).leftovers.len()).sum();

    assert!(moved.exists());
    assert_eq!(said, 1);
    assert!(
        root.join("docs/video.mp4").exists(),
        "the file stayed on the server under its old name"
    );
}

#[test]
fn a_link_in_place_of_the_part_stays() {
    let (server, root) = cut_in_docs(false);
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("mine");
    std::fs::write(&target, "mine").unwrap();
    let part = temp_path(&root.path().join("docs/video.mp4"));
    std::fs::remove_file(&part).unwrap();
    std::os::unix::fs::symlink(&target, &part).unwrap();
    server.remove("docs/video.mp4");

    sync(&server, root.path());

    assert!(part.symlink_metadata().is_ok());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine");
}

/// A version marker alone does not make a file the engine's (#432).
#[test]
fn a_folder_deleted_on_the_server_keeps_part_files_of_others() {
    let (server, root) = cut_in_docs(false);
    let root = root.path();
    let old = root.join("docs/old.part");
    leave(&old, "whatever");
    // The engine's name, but no download of this journal.
    let named = temp_path(&root.join("docs/setup.iso"));
    leave(&named, "whatever");
    for gone in ["docs/video.mp4", "docs/keep.txt", "docs"] {
        server.remove(gone);
    }

    for _ in 0..3 {
        let summary = sync(&server, root);
        assert_eq!(summary.errors, 0);
    }

    for part in [&old, &named] {
        assert_eq!(std::fs::read_to_string(part).unwrap(), "theirs");
    }
    assert!(!temp_path(&root.join("docs/video.mp4")).exists());
    assert!(!root.join("docs/keep.txt").exists());
    assert!(!server.exists("docs"), "the folder went up again");
}

/// The path of a noted download, but not the version noted there.
#[test]
fn a_folder_deleted_on_the_server_keeps_a_part_with_another_version() {
    let (server, root) = cut_in_docs(false);
    let part = temp_path(&root.path().join("docs/video.mp4"));
    leave(&part, "\"another\"");
    for gone in ["docs/video.mp4", "docs/keep.txt", "docs"] {
        server.remove(gone);
    }

    sync(&server, root.path());

    assert_eq!(std::fs::read_to_string(&part).unwrap(), "theirs");
}

/// The server cannot be asked about the file, but it did delete the folder.
#[test]
fn a_deleted_folder_takes_its_own_part_when_the_file_cannot_be_asked_about() {
    let (server, root) = cut_in_docs(false);
    for gone in ["docs/video.mp4", "docs/keep.txt", "docs"] {
        server.remove(gone);
    }
    server.fail("PROPFIND", "docs/video.mp4", 503, 10);

    sync(&server, root.path());

    assert!(!root.path().join("docs").exists());
}

/// A run that ends in an error shows no summary, so it has told nothing.
#[test]
fn a_leftover_is_named_again_after_a_run_that_failed() {
    let server = Server::start();
    server.write("keep.txt", "keep");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());
    leave(&root.path().join("gone.mp4.part"), "e1");
    server.write("new.txt", "new");
    server.fail("GET", "new.txt", 401, 1);

    let first =
        Engine::new(config(&server, root.path(), false)).run(&NullSink, &CancelToken::new());

    assert!(first.is_err());
    assert_eq!(sync(&server, root.path()).leftovers, ["gone.mp4.part"]);
    assert!(sync(&server, root.path()).leftovers.is_empty());
}

/// The same when it is cancelled half way.
#[test]
fn a_leftover_is_named_again_after_a_cancelled_run() {
    let server = Server::start();
    server.write("keep.txt", "keep");
    let root = tempfile::tempdir().unwrap();
    sync(&server, root.path());
    leave(&root.path().join("gone.mp4.part"), "e1");
    server.write("new.txt", "new");
    let cancel = CancelToken::new();
    let stop = cancel.clone();
    server.on("GET", "new.txt", move || stop.cancel());

    let _ = Engine::new(config(&server, root.path(), false)).run(&NullSink, &cancel);

    assert_eq!(sync(&server, root.path()).leftovers, ["gone.mp4.part"]);
}

/// A failed request says nothing, and the note has to outlast it.
#[test]
fn a_part_goes_once_the_server_answers_again() {
    let (server, root) = cut_in_docs(false);
    server.remove("docs/video.mp4");
    server.fail("PROPFIND", "docs/video.mp4", 503, 2);

    for _ in 0..2 {
        sync(&server, root.path());
        assert_eq!(temps(root.path()).len(), 2);
    }
    sync(&server, root.path());

    assert!(temps(root.path()).is_empty());
}

#[test]
fn a_dry_run_removes_nothing() {
    let (server, root) = cut_in_docs(false);
    server.remove("docs/video.mp4");
    let mut cfg = config(&server, root.path(), false);
    cfg.dry_run = true;

    run(cfg);

    assert_eq!(temps(root.path()).len(), 2);
}
