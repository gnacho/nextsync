mod support;
use native_engine::{CancelToken, Engine, EngineConfig, NullSink, Provider};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use support::Server;

fn sh(args: &[&str]) {
    assert!(std::process::Command::new(args[0]).args(&args[1..]).status().unwrap().success(), "{args:?}");
}
fn tmpfs(at: &Path) { sh(&["mount", "-t", "tmpfs", "probe", at.to_str().unwrap()]); }
fn umount(at: &Path) { sh(&["umount", at.to_str().unwrap()]); }

struct P { server: Server, root: PathBuf, _tmp: tempfile::TempDir }
impl P {
    fn new() -> Self {
        let server = Server::start();
        server.mkdir("docs"); server.mkdir("docs/sub");
        for i in 0..9 { server.write(&format!("docs/sub/f{i}"), &"x".repeat(i + 1)); }
        for i in 0..100 { server.write(&format!("docs/o{i}"), "y"); }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sync");
        std::fs::create_dir(&root).unwrap();
        Self { server, root, _tmp: tmp }
    }
    fn sub(&self) -> PathBuf { self.root.join("sub") }
    fn run(&self, label: &str) {
        let mut cfg = EngineConfig::new(Provider::Nextcloud, self.server.url.clone(), "user", "secret", &self.root, "docs");
        cfg.max_retries = 0;
        let got = Engine::new(cfg).run(&NullSink, &CancelToken::new())
            .map(|s| { let t = format!("{s:?}"); let told = t.split("mounts_changed: ").nth(1).and_then(|t| t.split(']').next()).map(|t| format!("{t}]"));
                format!("down={} up={} del_local={} del_remote={} errors={} told={told:?}", s.downloaded, s.uploaded, s.deleted_local, s.deleted_remote, s.errors) })
            .map_err(|e| e.to_string());
        let left = (0..9).filter(|i| self.server.exists(&format!("docs/sub/f{i}"))).count();
        println!("PROBE {label}: {got:?}; server keeps {left}/9");
    }
}

#[test]
#[ignore]
fn real_mounts() {
    let p = P::new();
    p.run("A first sync, plain folder");
    tmpfs(&p.sub());
    std::fs::write(p.sub().join("stranger"), "s").unwrap();
    for n in 1..=3 { p.run(&format!("A tmpfs over sub, run {n}")); }
    println!("PROBE A stranger uploaded: {}", p.server.exists("docs/sub/stranger"));
    umount(&p.sub());
    for n in 1..=2 { p.run(&format!("A unmounted again, run {n}")); }

    for rmdir in [false, true] {
        let p = P::new();
        std::fs::create_dir(p.sub()).unwrap();
        tmpfs(&p.sub());
        let l = if rmdir { "C disk gone, folder too" } else { "B disk gone, folder stays" };
        p.run(&format!("{l}: first sync on the disk"));
        p.run(&format!("{l}: second sync"));
        let (hold, dev) = (p._tmp.path().join("hold"), std::fs::metadata(p.sub()).unwrap().dev());
        std::fs::create_dir(&hold).unwrap();
        sh(&["cp", "-a", &format!("{}/.", p.sub().display()), hold.to_str().unwrap()]);
        umount(&p.sub());
        if rmdir { std::fs::remove_dir(p.sub()).unwrap(); }
        for n in 1..=2 { p.run(&format!("{l}, run {n}")); }
        // Back with another device number, as after a restart.
        if rmdir { std::fs::create_dir(p.sub()).unwrap(); }
        let spare = p._tmp.path().join("spare");
        std::fs::create_dir(&spare).unwrap(); tmpfs(&spare); tmpfs(&p.sub());
        sh(&["cp", "-a", &format!("{}/.", hold.display()), p.sub().to_str().unwrap()]);
        println!("PROBE {l}: back, st_dev changed: {}", dev != std::fs::metadata(p.sub()).unwrap().dev());
        for n in 1..=2 { p.run(&format!("{l}: back, run {n}")); }
        std::fs::remove_file(p.sub().join("f0")).unwrap();
        p.run(&format!("{l}: one file deleted on the disk"));
        umount(&p.sub()); umount(&spare);
    }

    let p = P::new();
    p.run("D first sync, plain folder");
    sh(&["mount", "--bind", p.sub().to_str().unwrap(), p.sub().to_str().unwrap()]);
    p.run("D the same folder bound onto itself");
    umount(&p.sub());
    p.run("D and not any more");

    let p = P::new();
    p.run("E first sync, plain folder");
    tmpfs(&p.sub());
    p.run("E tmpfs over sub");
    for i in 0..9 { p.server.remove(&format!("docs/sub/f{i}")); }
    for n in 1..=2 { p.run(&format!("E files deleted on the server, run {n}")); }
    std::fs::write(p.sub().join("fresh"), "s").unwrap();
    p.run("E a new file on the disk");
    umount(&p.sub());

    let p = P::new();
    p.run("F first sync, plain folder");
    tmpfs(&p.sub());
    p.run("F tmpfs over sub");
    p.server.remove("docs/sub");
    for n in 1..=3 { p.run(&format!("F folder deleted on the server, run {n}")); }
    umount(&p.sub());

    let p = P::new();
    std::fs::create_dir(p.sub()).unwrap(); tmpfs(&p.sub());
    p.run("H first sync on the disk");
    p.server.remove("docs/sub");
    for n in 1..=2 { p.run(&format!("H always a mount, folder deleted on the server, run {n}")); }
    umount(&p.sub());

    // A restart that changes the device number, with a real deletion meanwhile.
    let p = P::new();
    std::fs::create_dir(p.sub()).unwrap(); tmpfs(&p.sub());
    p.run("I first sync on the disk");
    let hold = p._tmp.path().join("hold"); std::fs::create_dir(&hold).unwrap();
    let dev = std::fs::metadata(p.sub()).unwrap().dev();
    sh(&["cp", "-a", &format!("{}/.", p.sub().display()), hold.to_str().unwrap()]);
    let spare = p._tmp.path().join("spare"); std::fs::create_dir(&spare).unwrap();
    umount(&p.sub()); tmpfs(&spare); tmpfs(&p.sub());
    sh(&["cp", "-a", &format!("{}/.", hold.display()), p.sub().to_str().unwrap()]);
    std::fs::remove_file(p.sub().join("f0")).unwrap();
    println!("PROBE I st_dev changed: {}", dev != std::fs::metadata(p.sub()).unwrap().dev());
    p.run("I same disk after a restart, one file deleted");
    umount(&p.sub()); umount(&spare);

    // A journal of an earlier version.
    let p = P::new();
    std::fs::create_dir(p.sub()).unwrap(); tmpfs(&p.sub());
    p.run("G first sync on the disk");
    sh(&["python3", "-c", &format!("import sqlite3;c=sqlite3.connect('{}');c.execute(\"DELETE FROM meta WHERE key='mounts'\");c.commit()", p.root.join(".nextsync/state.db").display())]);
    p.run("G journal without the memory");
    umount(&p.sub());
    p.run("G disk gone after it");
}
