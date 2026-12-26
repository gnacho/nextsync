//! The walk of the server tree: several directories at once, same result.

mod support;

use native_engine::{CancelToken, Engine, EngineConfig, Error, Progress, ProgressSink, Provider};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use support::Server;

#[derive(Default)]
struct Recorder(Mutex<Vec<Progress>>);

impl ProgressSink for Recorder {
    fn event(&self, progress: Progress) {
        self.0.lock().unwrap().push(progress);
    }
}

fn engine(server: &Server, root: &Path) -> Engine {
    let mut cfg = EngineConfig::new(
        Provider::Nextcloud,
        server.url.clone(),
        "user",
        "secret",
        root,
        "",
    );
    cfg.max_retries = 0;
    Engine::new(cfg)
}

/// 4 directories with 3 inside each, and a file in every one: 17 listings
/// counting the root.
fn tree() -> Server {
    let server = Server::start();
    for a in 0..4 {
        server.mkdir(&format!("d{a}"));
        server.write(&format!("d{a}/f.txt"), "x");
        for b in 0..3 {
            server.mkdir(&format!("d{a}/s{b}"));
            server.write(&format!("d{a}/s{b}/f.txt"), "x");
        }
    }
    server.slow_listings(Duration::from_millis(40));
    server
}

#[test]
fn directories_are_listed_in_parallel_and_counted() {
    let server = tree();
    let root = tempfile::tempdir().unwrap();
    let seen = Recorder::default();

    let summary = engine(&server, root.path())
        .run(&seen, &CancelToken::new())
        .unwrap();

    assert_eq!((summary.downloaded, summary.errors), (16, 0));
    let peak = server.peak_listings();
    assert!((2..=4).contains(&peak), "{peak} listings at once");
    let mut counts: Vec<u32> = seen
        .0
        .into_inner()
        .unwrap()
        .iter()
        .filter(|p| p.action == "checking" && p.processed > 0)
        .map(|p| p.processed)
        .collect();
    counts.sort_unstable();
    assert_eq!(counts, (1..=17).collect::<Vec<_>>());
}

#[test]
fn losing_the_session_half_way_ends_the_run_without_transfers() {
    let server = tree();
    server.fail("PROPFIND", "d2/s1", 401, usize::MAX);
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("mine.txt"), "local").unwrap();

    let result = engine(&server, root.path()).run(&Recorder::default(), &CancelToken::new());

    assert!(matches!(result, Err(Error::Auth(_))), "{result:?}");
    assert_eq!(server.read("mine.txt"), None);
    assert!(!root.path().join("d0").exists());
}

#[test]
fn cancelling_the_walk_ends_the_run_without_transfers() {
    struct CancelAfterThree(CancelToken);
    impl ProgressSink for CancelAfterThree {
        fn event(&self, p: Progress) {
            if p.processed == 3 {
                self.0.cancel();
            }
        }
    }
    let server = tree();
    let root = tempfile::tempdir().unwrap();
    let cancel = CancelToken::new();

    let result = engine(&server, root.path()).run(&CancelAfterThree(cancel.clone()), &cancel);

    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert!(!root.path().join("d0").exists());
}
