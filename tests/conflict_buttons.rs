//! The conflict window buttons, run against conflicts made by the real engine.

#[path = "../crates/native-engine/tests/support/mod.rs"]
mod support;

use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use native_engine::engine::Engine;
use native_engine::{CancelToken, ConflictPolicy, EngineConfig, NullSink, Provider};
use nextsync::core::conflict_files::{find_conflicts, keep, ConflictFile, Side};
use nextsync::core::exclusions::ExclusionMatcher;
use support::Server;
use tempfile::{tempdir, TempDir};

fn run(server: &Server, root: &Path, policy: ConflictPolicy) -> native_engine::Result<()> {
    let mut cfg = EngineConfig::new(Provider::Nextcloud, &server.url, "user", "pass", root, "");
    cfg.conflict_policy = policy;
    Engine::new(cfg).run(&NullSink, &CancelToken::new())?;
    Ok(())
}

fn sync(server: &Server, root: &Path) {
    run(server, root, ConflictPolicy::KeepBoth).expect("sync");
}

/// Sync and return the requests that changed or fetched something.
fn requests(server: &Server, root: &Path, policy: ConflictPolicy) -> Vec<String> {
    server.take_log();
    run(server, root, policy).expect("sync");
    let mut log = server.take_log();
    log.retain(|line| !line.starts_with("PROPFIND"));
    log
}

fn conflicted() -> (Server, TempDir) {
    let server = Server::start();
    server.write("informe.docx", "base");
    let root = tempdir().unwrap();
    sync(&server, root.path());
    fs::write(root.path().join("informe.docx"), "local change").unwrap();
    server.write("informe.docx", "server side change");
    sync(&server, root.path());
    (server, root)
}

fn matcher() -> ExclusionMatcher {
    ExclusionMatcher::new(Vec::<String>::new(), true)
}

fn conflicts(root: &Path) -> Vec<ConflictFile> {
    find_conflicts(root, &matcher())
}

/// Stands in for the system trash: the file is moved into `bin`.
fn into(bin: &TempDir) -> impl Fn(&Path) -> io::Result<()> + '_ {
    |path| fs::rename(path, bin.path().join(path.file_name().expect("a file")))
}

fn contents(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .filter(|path| !path.to_string_lossy().contains(".nextsync"))
        .map(|path| fs::read_to_string(path).unwrap())
        .collect();
    found.sort();
    found
}

/// Press a button, then sync: both ends must hold `kept` and nothing else.
fn press(side: Side, kept: &str, discarded: &str) {
    let (server, root) = conflicted();
    let bin = tempdir().unwrap();
    let found = conflicts(root.path());
    let copy = found[0]
        .path
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(fs::read_to_string(&found[0].path).unwrap(), "local change");
    // A later run uploads the copy too, so discarding it has to reach the server.
    sync(&server, root.path());

    assert_eq!(keep(side, &found, &into(&bin)), (1, 0));
    assert_eq!(contents(root.path()), [kept]);
    assert_eq!(contents(bin.path()), [discarded]);

    sync(&server, root.path());
    assert_eq!(contents(root.path()), [kept]);
    assert_eq!(server.read("informe.docx").unwrap(), kept);
    assert_eq!(server.read(&copy), None);
}

#[test]
fn keep_local_keeps_the_local_version() {
    press(Side::Local, "local change", "server side change");
}

#[test]
fn keep_remote_keeps_the_server_version() {
    press(Side::Remote, "server side change", "local change");
}

/// Two conflicts on the same file, the second one with the newer local change.
fn conflicted_twice() -> (Server, TempDir) {
    let (server, root) = conflicted();
    let first = conflicts(root.path()).remove(0).path;
    let older = root
        .path()
        .join("informe (Nextcloud conflicted copy 2020-01-01 00-00-00).docx");
    fs::rename(first, &older).unwrap();
    fs::File::options()
        .write(true)
        .open(&older)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    fs::write(root.path().join("informe.docx"), "newer local change").unwrap();
    server.write("informe.docx", "newer server side change");
    sync(&server, root.path());
    assert_eq!(conflicts(root.path()).len(), 2);
    (server, root)
}

#[test]
fn keep_local_for_all_promotes_the_newest_copy() {
    let (server, root) = conflicted_twice();
    let bin = tempdir().unwrap();
    let found = conflicts(root.path());
    assert_eq!(keep(Side::Local, &found, &into(&bin)), (1, 0));
    sync(&server, root.path());
    assert_eq!(contents(root.path()), ["newer local change"]);
    assert_eq!(server.read("informe.docx").unwrap(), "newer local change");
    assert_eq!(
        contents(bin.path()),
        ["local change", "newer server side change"]
    );
}

#[test]
fn keep_remote_for_all_discards_every_copy() {
    let (server, root) = conflicted_twice();
    let bin = tempdir().unwrap();
    let found = conflicts(root.path());
    assert_eq!(keep(Side::Remote, &found, &into(&bin)), (1, 0));
    sync(&server, root.path());
    assert_eq!(contents(root.path()), ["newer server side change"]);
    assert_eq!(
        server.read("informe.docx").unwrap(),
        "newer server side change"
    );
    assert_eq!(contents(bin.path()), ["local change", "newer local change"]);
}

/// After a button, one run sends what is left to send and the next does nothing.
#[test]
fn immediate_buttons_and_idle_second_run() {
    for policy in [ConflictPolicy::KeepBoth, ConflictPolicy::KeepNewest] {
        for (side, kept) in [
            (Side::Local, "local change"),
            (Side::Remote, "server side change"),
        ] {
            let (server, root) = conflicted();
            let bin = tempdir().unwrap();
            let found = conflicts(root.path());
            assert_eq!(keep(side, &found, &into(&bin)), (1, 0));
            let first = requests(&server, root.path(), policy);
            let second = requests(&server, root.path(), policy);
            assert_eq!(contents(root.path()), [kept]);
            assert_eq!(server.read("informe.docx").unwrap(), kept);
            assert!(conflicts(root.path()).is_empty());
            assert!(second.is_empty(), "{side:?} {policy:?}: {second:?}");
            match side {
                Side::Local => assert_eq!(first.len(), 1, "{first:?}"),
                Side::Remote => assert!(first.is_empty(), "{first:?}"),
            }
        }
    }
}

/// A conflict whose two versions have the same size and modification second.
fn conflicted_alike() -> (Server, TempDir) {
    let server = Server::start();
    server.write("informe.docx", "base");
    let root = tempdir().unwrap();
    sync(&server, root.path());
    fs::write(root.path().join("informe.docx"), "AAAA local").unwrap();
    server.write("informe.docx", "BBBB remot");
    sync(&server, root.path());
    let second = fs::metadata(root.path().join("informe.docx"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    fs::File::open(&conflicts(root.path())[0].path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(second))
        .unwrap();
    (server, root)
}

#[test]
fn same_size_and_second_is_uploaded() {
    let (server, root) = conflicted_alike();
    let bin = tempdir().unwrap();
    let found = conflicts(root.path());
    let date = || {
        let meta = fs::metadata(root.path().join("informe.docx")).unwrap();
        meta.modified().unwrap()
    };
    let before = date();
    assert_eq!(keep(Side::Local, &found, &into(&bin)), (1, 0));
    // FAT keeps the date in steps of two seconds.
    assert!(date() >= before + Duration::from_secs(2));
    sync(&server, root.path());
    assert_eq!(server.read("informe.docx").unwrap(), "AAAA local");
}

#[test]
fn same_size_and_second_survives_a_later_server_change() {
    let (server, root) = conflicted_alike();
    let bin = tempdir().unwrap();
    let found = conflicts(root.path());
    assert_eq!(keep(Side::Local, &found, &into(&bin)), (1, 0));
    // The server moves on before the next run: that has to be a conflict.
    server.write("informe.docx", "third version");
    sync(&server, root.path());
    let kept = contents(root.path());
    assert!(
        kept.iter().any(|text| text == "AAAA local"),
        "local version lost: {kept:?}"
    );
}

#[test]
fn doubled_extension_after_a_failed_download() {
    let server = Server::start();
    server.write("foto.jpg", "unrelated");
    server.write("foto.jpg.jpg", "base");
    let root = tempdir().unwrap();
    let bin = tempdir().unwrap();
    sync(&server, root.path());
    fs::write(root.path().join("foto.jpg.jpg"), "mine changed").unwrap();
    server.write("foto.jpg.jpg", "server side change");
    server.fail("GET", "foto.jpg.jpg", 500, 50);
    // The run reports the failed download; the local file is already aside.
    let _ = run(&server, root.path(), ConflictPolicy::KeepBoth);
    let found = conflicts(root.path());
    assert_eq!(found.len(), 1);
    keep(Side::Local, &found, &into(&bin));
    let _ = run(&server, root.path(), ConflictPolicy::KeepBoth);
    assert_eq!(server.read("foto.jpg").unwrap(), "unrelated");
}
