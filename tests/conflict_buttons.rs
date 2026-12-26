//! The conflict window buttons, run against conflicts made by the real engine.

#[path = "../crates/native-engine/tests/support/mod.rs"]
mod support;

use std::fs;
use std::io;
use std::path::Path;

use native_engine::engine::Engine;
use native_engine::{CancelToken, EngineConfig, NullSink, Provider};
use nextsync::core::conflict_files::{find_conflicts, keep, ConflictFile, Side};
use nextsync::core::exclusions::ExclusionMatcher;
use support::Server;
use tempfile::{tempdir, TempDir};

fn sync(server: &Server, root: &Path) {
    let cfg = EngineConfig::new(Provider::Nextcloud, &server.url, "user", "pass", root, "");
    Engine::new(cfg)
        .run(&NullSink, &CancelToken::new())
        .expect("sync");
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
