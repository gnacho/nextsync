//! Registry of the local paths the sync engine wrote during the current run.
//!
//! The engine materializes downloads, applies server deletions and creates
//! directories inside the watched folder, so its own writes reach the
//! filesystem watcher exactly like a user edit. The scheduler must ignore only
//! those paths while a run is in flight (issue #374), mirroring the official
//! client's `Folder::wasFileTouched`. The runner records paths on the engine
//! thread while the scheduler consults them on the main loop, so the set is
//! behind a mutex. Paths are absolute local paths.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Shared set of absolute local paths the engine wrote during the current run.
#[derive(Clone, Default)]
pub struct EngineWrites {
    inner: Arc<Mutex<HashSet<PathBuf>>>,
}

impl EngineWrites {
    /// Record a local path the engine wrote.
    pub fn record(&self, path: PathBuf) {
        self.inner
            .lock()
            .expect("engine-writes lock is not poisoned")
            .insert(path);
    }

    /// Whether the engine wrote `path` during the current run.
    pub fn contains(&self, path: &Path) -> bool {
        self.inner
            .lock()
            .expect("engine-writes lock is not poisoned")
            .contains(path)
    }

    /// Forget every recorded path (the start of a fresh run).
    pub fn clear(&self) {
        self.inner
            .lock()
            .expect("engine-writes lock is not poisoned")
            .clear();
    }
}
