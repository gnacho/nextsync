//! Lightweight mass-deletion guard.
//!
//! Fase 3 (Task 3.1): `nextcloudcmd --non-interactive` never blocks a mass
//! local deletion (verified in `nextcloud/desktop`: `handleMassDeletion`
//! disables its confirm dialog when `isCmd()`), so the app keeps its own
//! safety net. [`DeleteGuard`] records the last locally verified file set in
//! a [`DeleteGuardManifest`] (a sorted path list, no content hashes) and
//! compares it before every sync: when a previously populated folder lost too
//! many files the guard produces a [`DeleteAlert`] that blocks the scheduler.
//!
//! Reference implementation: `core/delete_guard.py`. The guard only cares
//! about regular files disappearing: directories, symlinks, special files,
//! `nextcloudcmd` journal databases and excluded names are all skipped, so the
//! manifest matches what the engine itself sees.
//!
//! [`DeleteAlert`]: crate::core::scheduler::DeleteAlert

use gio::prelude::*;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use native_engine::db::DbEntry;
use native_engine::mounts::{covers, is_mount_point, Found};
pub use native_engine::scope::is_sync_database_name;
use native_engine::unsynced_local::{can_travel, key, Trace};
use serde::{Deserialize, Serialize};

use crate::core::exclusions::ExclusionMatcher;
use crate::core::scheduler::DeleteAlert;
use crate::storage::config::{
    ensure_private_directory, expanduser, folder_fingerprint, AccountConfig, DeleteGuardConfig,
    FolderConfig,
};
use crate::util::i18n::t;
use crate::util::paths::state_dir;

/// Version of the manifest layout. Manifests with another format are ignored.
pub const GUARD_FORMAT: u32 = 2;

const MESSAGE_FOLDER_MISSING: &str = "The local synchronization folder is missing or unavailable.";
const MESSAGE_FOLDER_EMPTIED: &str = "A previously populated synchronization folder is now empty.";
const MESSAGE_MASS_DELETION: &str =
    "An unusual number of local files disappeared and could be deleted from Nextcloud.";

/// One regular file in the deletion-guard manifest: its relative path plus the
/// metadata the rename detector needs to tell a rename apart from a deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    /// Path relative to [`DeleteGuardManifestData::local_root`].
    pub path: String,
    /// File size in bytes.
    pub size: u64,
    /// Modification time in whole seconds since the Unix epoch.
    pub mtime: u64,
}

/// Serialized content of one deletion-guard manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteGuardManifestData {
    /// Layout version (see [`GUARD_FORMAT`]).
    pub format: u32,
    /// Folder fingerprint the manifest belongs to (server+login+local+remote).
    pub account_fingerprint: String,
    /// Absolute local root the file list refers to.
    pub local_root: String,
    /// Sorted files of the last locally verified file set.
    pub files: Vec<ManifestFile>,
    /// No run has ended well since a rescan, so `files` lacks what came back.
    /// Meanwhile the engine's journal is the baseline (#370).
    #[serde(default)]
    pub rescanned: bool,
}

/// Per-folder record of the last locally verified file set.
///
/// The lightweight counterpart to `nextcloudcmd`'s own journal: only the
/// sorted list of local file paths, so the app can notice a mass local
/// deletion before the engine propagates it to the server.
#[derive(Debug, Clone)]
pub struct DeleteGuardManifest {
    path: PathBuf,
}

impl DeleteGuardManifest {
    /// A manifest stored at an explicit path (used by tests).
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// The default per-folder manifest path in the XDG state directory:
    /// `$XDG_STATE_HOME/nextsync/delete-guard-<fingerprint>.json`.
    pub fn for_folder(
        server_url: &str,
        login_name: &str,
        local_root: &str,
        remote_path: &str,
    ) -> Self {
        let fingerprint = folder_fingerprint(server_url, login_name, local_root, remote_path);
        Self::new(state_dir().join(format!("delete-guard-{fingerprint}.json")))
    }

    /// The file this manifest is stored in.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load the manifest, returning `None` when missing, corrupt or written
    /// with a different format.
    pub fn load(&self) -> Option<DeleteGuardManifestData> {
        let text = fs::read_to_string(&self.path).ok()?;
        let payload: DeleteGuardManifestData = serde_json::from_str(&text).ok()?;
        if payload.format != GUARD_FORMAT {
            return None;
        }
        Some(payload)
    }

    /// Atomically write the manifest (temp file + rename, mode 0600, fsync).
    pub fn save(
        &self,
        fingerprint: &str,
        local_root: &Path,
        files: &[ManifestFile],
    ) -> io::Result<()> {
        self.write(fingerprint, local_root, files, false)
    }

    fn write(
        &self,
        fingerprint: &str,
        local_root: &Path,
        files: &[ManifestFile],
        rescanned: bool,
    ) -> io::Result<()> {
        let payload = DeleteGuardManifestData {
            format: GUARD_FORMAT,
            account_fingerprint: fingerprint.to_string(),
            local_root: local_root.to_string_lossy().into_owned(),
            files: {
                let mut sorted = files.to_vec();
                sorted.sort_by(|a, b| a.path.cmp(&b.path));
                sorted
            },
            rescanned,
        };
        let parent = self.path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "manifest path has no parent")
        })?;
        ensure_private_directory(parent)?;
        let temporary = self.path.with_extension("tmp");
        let write_result = (|| -> io::Result<()> {
            let mut handle = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temporary)?;
            serde_json::to_writer(&mut handle, &payload).map_err(io::Error::other)?;
            handle.write_all(b"\n")?;
            handle.sync_all()?;
            drop(handle);
            fs::rename(&temporary, &self.path)
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        write_result
    }
}

/// The `nextcloudcmd` journal files at the top of a sync folder, sorted by
/// name. Missing/unreadable folders yield an empty list.
pub fn find_sync_databases(root: &Path) -> Vec<PathBuf> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        })
        .filter(|entry| is_sync_database_name(&entry.file_name().to_string_lossy()))
        .map(|entry| entry.path())
        .collect();
    found.sort_by_key(|path| path.file_name().unwrap_or_default().to_owned());
    found
}

/// Walk a sync folder and return each regular file's relative path, size and
/// modification time.
///
/// Directories, symlinks and special files are skipped (the guard only cares
/// about regular files disappearing), and so is what the engine leaves out
/// (issue #384).
///
/// Neither are files with a name that cannot be synchronized, or in a folder
/// with one: [`scan_known_files`] tells what they used to be (issue #451).
pub fn scan_local_files_with_meta(root: &Path, matcher: &ExclusionMatcher) -> Vec<ManifestFile> {
    scan_tree(root, matcher).files
}

#[derive(Default)]
struct Tree {
    files: Vec<ManifestFile>,
    /// What identifies everything that is left out because of its name.
    left_out: Vec<Trace>,
    /// The folders that are mount points.
    mounts: BTreeSet<String>,
}

fn scan_tree(root: &Path, matcher: &ExclusionMatcher) -> Tree {
    let root = PathBuf::from(root);
    let mut tree = Tree::default();
    if !root.is_dir() {
        return tree;
    }
    let Tree {
        files,
        left_out,
        mounts,
    } = &mut tree;
    let mut stack: Vec<(PathBuf, String, bool)> = vec![(root.clone(), String::new(), true)];
    while let Some((directory, relative_directory, travels)) = stack.pop() {
        let children = match fs::read_dir(&directory) {
            Ok(children) => children,
            Err(_) => continue,
        };
        for child in children.flatten() {
            let name = child.file_name().to_string_lossy().into_owned();
            let relative = if relative_directory.is_empty() {
                name.clone()
            } else {
                format!("{relative_directory}/{name}")
            };
            let kind = match child.file_type() {
                Ok(kind) => kind,
                Err(_) => continue,
            };
            if matcher.excludes(&relative, kind.is_dir()) {
                continue;
            }
            let travels = travels && can_travel(&child.file_name());
            if !travels && (kind.is_dir() || kind.is_file()) {
                if let Ok(meta) = child.metadata() {
                    left_out.push(Trace {
                        key: key(child.path().strip_prefix(&root).unwrap_or(&child.path())),
                        is_dir: kind.is_dir(),
                        inode: meta.ino(),
                        size: if kind.is_dir() { 0 } else { meta.len() },
                        mtime: meta.mtime().max(0),
                    });
                }
            }
            if kind.is_dir() {
                if travels && is_mount_point(&child.path()).unwrap_or(false) {
                    mounts.insert(relative.clone());
                }
                stack.push((child.path(), relative, travels));
            } else if !travels {
                continue;
            } else if kind.is_file() {
                let metadata = child.metadata().ok();
                let size = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
                let mtime = metadata
                    .as_ref()
                    .and_then(|meta| meta.modified().ok())
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_secs())
                    .unwrap_or(0);
                files.push(ManifestFile {
                    path: relative,
                    size,
                    mtime,
                });
            }
        }
    }
    tree
}

/// The regular files plus the synchronized ones that are still here under a
/// name that cannot be synchronized, or in a folder where a disk was mounted or
/// removed. The engine does not delete those on the server, so they are not
/// missing (issues #451 and #506).
pub fn scan_known_files(root: &Path, matcher: &ExclusionMatcher) -> Vec<ManifestFile> {
    let Tree {
        mut files,
        left_out,
        mounts,
    } = scan_tree(root, matcher);
    let journal = root.join(".nextsync").join("state.db");
    if !journal.is_file() {
        return files;
    }
    let before = native_engine::db::peek_mounts(&journal).ok().flatten();
    let before = before.filter(|before| !before.is_settled(&mounts));
    if left_out.is_empty() && before.is_none() {
        return files;
    }
    let (Ok(entries), Ok(memory)) = (
        native_engine::db::peek(&journal),
        native_engine::db::peek_held_by_local_name(&journal),
    ) else {
        // They count as missing, and the engine does not trust it either.
        return files;
    };
    if let Some(before) = before {
        let left_alone = before.changed(&mounts, &entries, |row| {
            if matcher.excludes(&row.path, row.is_dir) {
                return Found::Gone;
            }
            match fs::symlink_metadata(root.join(&row.path)) {
                Ok(file) if file.is_file() => {
                    Found::at_its_path(row, file.ino(), file.len(), file.mtime())
                }
                _ => Found::Missing,
            }
        });
        files.retain(|file| !covers(&left_alone, &file.path));
        let hidden = |row: &&DbEntry| {
            let in_scope = !row.is_dir && !matcher.excludes(&row.path, false);
            in_scope && covers(&left_alone, &row.path)
        };
        files.extend(entries.iter().filter(hidden).map(journaled));
    }
    let rows = entries.iter().map(|row| (row.path.as_str(), row)).collect();
    let on_disk: HashSet<String> = files.iter().map(|file| file.path.clone()).collect();
    let missing = |path: &str| !on_disk.contains(path) && !root.join(path).is_dir();
    let memory = memory.update(&left_out, &rows, missing);
    let here = memory.paths();
    files.extend(
        entries
            .iter()
            .filter(|row| !row.is_dir && here.contains(row.path.as_str()))
            .map(journaled),
    );
    files
}

fn journaled(row: &DbEntry) -> ManifestFile {
    ManifestFile {
        path: row.path.clone(),
        size: row.size,
        mtime: row.mtime.max(0) as u64,
    }
}

/// Walk a sync folder and return relative file paths.
pub fn scan_local_files(root: &Path, matcher: &ExclusionMatcher) -> Vec<String> {
    scan_local_files_with_meta(root, matcher)
        .into_iter()
        .map(|file| file.path)
        .collect()
}

/// Runs the deletion-guard policy before a reconciliation. Implemented by
/// [`DeleteGuard`]; the scheduler holds it as an injectable box so the guard
/// can be faked in tests.
pub trait GuardCheck {
    /// Compare the current tree against the last manifest and return an alert
    /// when a mass deletion is detected. Expensive (filesystem walk).
    fn check(&mut self) -> Option<DeleteAlert>;

    /// Record the current tree as the new baseline.
    fn record_current(&mut self) -> bool;

    /// The same for a run that failed after deleting something.
    fn record_deletions(&mut self) -> bool {
        self.record_current()
    }

    /// Make the engine forget what is missing locally, so the next run
    /// downloads it, and record a fresh baseline so the guard stops blocking.
    /// Returns the number of forgotten entries. After an error nothing may
    /// run: the engine would still delete the missing files on the server.
    fn restore_from_server(&mut self) -> native_engine::Result<usize>;

    /// Make the engine forget these absolute paths, all of them or none, so
    /// it takes what is about to be restored there as new files.
    fn forget(&mut self, paths: &[PathBuf]) -> native_engine::Result<()>;
}

/// Block a sync when the local tree lost too many previously known files.
#[derive(Debug, Clone)]
pub struct DeleteGuard {
    fingerprint: String,
    local_root: PathBuf,
    matcher: ExclusionMatcher,
    config: DeleteGuardConfig,
    manifest: DeleteGuardManifest,
}

impl DeleteGuard {
    /// Build the guard for one configured folder pair.
    pub fn for_folder(account: &AccountConfig, folder: &FolderConfig) -> Self {
        Self::new(
            folder_fingerprint(
                &account.server_url,
                &account.login_name,
                &folder.local_root,
                &folder.remote_path,
            ),
            &folder.local_root,
            ExclusionMatcher::for_sync(&account.sync),
            account.delete_guard.clone(),
            DeleteGuardManifest::for_folder(
                &account.server_url,
                &account.login_name,
                &folder.local_root,
                &folder.remote_path,
            ),
        )
    }

    /// Build the guard from its parts (used by tests).
    pub fn new(
        fingerprint: String,
        local_root: impl AsRef<Path>,
        matcher: ExclusionMatcher,
        config: DeleteGuardConfig,
        manifest: DeleteGuardManifest,
    ) -> Self {
        Self {
            fingerprint,
            local_root: local_root.as_ref().to_path_buf(),
            matcher,
            config,
            manifest,
        }
    }

    /// The absolute local root this guard protects.
    pub fn local_root(&self) -> PathBuf {
        absolute_root(&self.local_root)
    }

    /// Compare the current local tree against the last manifest.
    pub fn check(&self) -> Option<DeleteAlert> {
        if !self.config.enabled {
            return None;
        }
        let manifest = self.manifest.load()?;
        if manifest.account_fingerprint != self.fingerprint {
            return None;
        }
        let root = self.local_root();
        if !root.exists() || !root.is_dir() {
            return Some(DeleteAlert {
                reason: "folder_missing".to_string(),
                message: t(MESSAGE_FOLDER_MISSING).to_string(),
                missing_paths: Vec::new(),
                previous_count: manifest.files.len(),
                current_count: 0,
                can_approve_once: false,
            });
        }

        let current: Vec<ManifestFile> = scan_known_files(&root, &self.matcher);
        let journaled = if manifest.rescanned {
            // Without a readable journal the engine stops before deleting.
            self.journaled_files().unwrap_or(None)
        } else {
            None
        };
        let mut previous: Vec<ManifestFile> = journaled.unwrap_or(manifest.files);
        // The baseline may be older than the filters, or than the rule. The
        // engine deletes nothing that is out of scope (issue #384).
        previous.retain(|file| !self.matcher.excludes(&file.path, false));
        self.drop_never_synchronized(&mut previous);

        let current_by_path: HashMap<&str, &ManifestFile> = current
            .iter()
            .map(|file| (file.path.as_str(), file))
            .collect();
        let previous_by_path: HashMap<&str, &ManifestFile> = previous
            .iter()
            .map(|file| (file.path.as_str(), file))
            .collect();

        let missing: Vec<&ManifestFile> = previous
            .iter()
            .filter(|file| !current_by_path.contains_key(file.path.as_str()))
            .collect();
        let created: Vec<&ManifestFile> = current
            .iter()
            .filter(|file| !previous_by_path.contains_key(file.path.as_str()))
            .collect();

        // A disappeared file whose (size, mtime) matches a freshly created file
        // is a rename, not a deletion: `mv` and metadata-preserving renames keep
        // both. Matching on size alone would risk hiding a real deletion that
        // coincides with an unrelated same-size creation.
        let mut created_by_signature: HashMap<(u64, u64), Vec<&ManifestFile>> = HashMap::new();
        for file in &created {
            created_by_signature
                .entry((file.size, file.mtime))
                .or_default()
                .push(file);
        }
        let mut truly_missing: Vec<String> = Vec::new();
        for file in &missing {
            let signature = (file.size, file.mtime);
            let mut is_rename = false;
            if let Some(bucket) = created_by_signature.get_mut(&signature) {
                if bucket.pop().is_some() {
                    is_rename = true;
                }
            }
            if !is_rename {
                truly_missing.push(file.path.clone());
            }
        }
        truly_missing.sort();

        let previous_count = previous.len();
        let current_count = current.len();

        if previous_count > 0 && current_count == 0 {
            return Some(DeleteAlert {
                reason: "folder_emptied".to_string(),
                message: t(MESSAGE_FOLDER_EMPTIED).to_string(),
                missing_paths: truly_missing,
                previous_count,
                current_count,
                can_approve_once: true,
            });
        }

        let count_limit = self.config.count_threshold.max(1) as usize;
        let percent_limit = self.config.percent_threshold.clamp(1, 100) as f64;
        let missing_percent = if previous_count > 0 {
            truly_missing.len() as f64 * 100.0 / previous_count as f64
        } else {
            0.0
        };
        if !truly_missing.is_empty()
            && (truly_missing.len() >= count_limit || missing_percent >= percent_limit)
        {
            return Some(DeleteAlert {
                reason: "mass_local_deletion".to_string(),
                message: t(MESSAGE_MASS_DELETION).to_string(),
                missing_paths: truly_missing,
                previous_count,
                current_count,
                can_approve_once: true,
            });
        }
        None
    }

    /// Record the baseline after a run ended (issue #375).
    ///
    /// The engine's journal knows what the run did and did not delete: a file
    /// that disappeared from the disk while the run was in flight is still
    /// journaled, so it stays in the baseline and the next run raises the
    /// review instead of silently deleting it on the server. An entry whose
    /// deletion reached the server is gone from the journal, so it is dropped
    /// here and small deletions never add up to a false review.
    pub fn record_current(&self) -> bool {
        self.record_after_run()
    }

    /// After a rescan the journal already lacks what the run deleted, and
    /// only a good run may replace it as the baseline.
    pub fn record_deletions(&self) -> bool {
        self.manifest.load().is_some_and(|m| m.rescanned) || self.record_current()
    }

    /// A plain disk scan (used when the journal is not the source of truth,
    /// e.g. right after a rescan: `record(true)`).
    fn record(&self, rescanned: bool) -> bool {
        let files = scan_known_files(&self.local_root(), &self.matcher);
        self.manifest
            .write(&self.fingerprint, &self.local_root, &files, rescanned)
            .is_ok()
    }

    /// Build the post-run baseline from the disk scan plus every previous
    /// entry that is missing on disk but still journaled: those disappeared
    /// mid-run and must still trip the guard (issue #375). Entries the run
    /// deleted reached the server and are gone from the journal, so they are
    /// not kept.
    fn record_after_run(&self) -> bool {
        let root = self.local_root();
        let current = scan_known_files(&root, &self.matcher);
        let journaled = match self.journaled_files() {
            Ok(Some(journaled)) => journaled,
            Ok(None) => {
                // First sync, or a run without a journal: the disk is the baseline.
                return self
                    .manifest
                    .write(&self.fingerprint, &root, &current, false)
                    .is_ok();
            }
            Err(error) => {
                // The disk would forget what went missing: the old baseline stays.
                eprintln!("deletion baseline not updated: {error}");
                return false;
            }
        };
        let manifest = self.manifest.load();
        let rescanned = manifest.as_ref().is_some_and(|m| m.rescanned);
        let previous: Vec<ManifestFile> = if rescanned {
            // The journal is the baseline until a run ends well (#370).
            journaled.clone()
        } else {
            manifest
                .filter(|m| m.account_fingerprint == self.fingerprint)
                .map(|m| m.files)
                .unwrap_or_default()
        };
        let on_disk: HashSet<String> = current.iter().map(|file| file.path.clone()).collect();
        let journaled_paths: HashSet<String> =
            journaled.iter().map(|file| file.path.clone()).collect();
        let mut baseline = current;
        for file in previous {
            // `journaled` has nothing that is out of scope.
            if !on_disk.contains(&file.path) && journaled_paths.contains(&file.path) {
                baseline.push(file);
            }
        }
        self.manifest
            .write(&self.fingerprint, &root, &baseline, false)
            .is_ok()
    }

    /// Earlier versions also counted files whose name cannot be synchronized.
    /// They are not missing now that they no longer count (issue #451).
    fn drop_never_synchronized(&self, previous: &mut Vec<ManifestFile>) {
        let odd = |file: &ManifestFile| file.path.contains(['\\', '\u{fffd}']);
        if !previous.iter().any(odd) {
            return;
        }
        if let Ok(Some(journaled)) = self.journaled_files() {
            let known: HashSet<String> = journaled.into_iter().map(|file| file.path).collect();
            previous.retain(|file| !odd(file) || known.contains(&file.path));
        }
    }

    /// The files in the engine's journal. One that comes back is there once the
    /// run has finished its downloads, and one that goes missing stays until
    /// the server no longer has it. This runs on the GTK thread, so it never
    /// checks or rebuilds the journal: the engine does, on its own (#467).
    fn journaled_files(&self) -> native_engine::Result<Option<Vec<ManifestFile>>> {
        let journal = self.local_root().join(".nextsync").join("state.db");
        if !journal.is_file() {
            return Ok(None);
        }
        let entries = native_engine::db::peek(&journal)?;
        Ok(Some(
            entries
                .into_iter()
                .filter(|entry| !entry.is_dir && !self.matcher.excludes(&entry.path, false))
                .map(|entry| ManifestFile {
                    path: entry.path,
                    size: entry.size,
                    mtime: entry.mtime.max(0) as u64,
                })
                .collect(),
        ))
    }

    /// Drop the missing files from the engine's journal so the next
    /// reconciliation downloads them, trash the leftover `nextcloudcmd`
    /// journals, then reset the baseline. Returns the number of entries the
    /// engine forgot.
    ///
    /// A missing root is `Error::NotFound`: it may be a disk that is not
    /// mounted, and the baseline has to survive until it is back.
    pub fn restore_from_server(&self) -> native_engine::Result<usize> {
        let root = self.local_root();
        if !root.is_dir() {
            return Err(native_engine::Error::NotFound(root.display().to_string()));
        }
        // Without a journal the next run is a first sync, which never deletes.
        let forgotten = change_journal(&root, |db| db.forget_missing(&root))?.unwrap_or(0);
        for database in find_sync_databases(&root) {
            let _ = gio::File::for_path(database).trash(None::<&gio::Cancellable>);
        }
        let _ = self.record(true);
        Ok(forgotten)
    }

    /// Drop `paths` from the engine's journal. The baseline stays.
    pub fn forget(&self, paths: &[PathBuf]) -> native_engine::Result<()> {
        let root = self.local_root();
        if !root.is_dir() {
            return Err(native_engine::Error::NotFound(root.display().to_string()));
        }
        let relative = paths
            .iter()
            .map(|path| match path.strip_prefix(&root) {
                Ok(relative) => Ok(relative.to_string_lossy().into_owned()),
                Err(_) => Err(native_engine::Error::Safety(format!(
                    "{} is outside the folder",
                    path.display()
                ))),
            })
            .collect::<native_engine::Result<Vec<_>>>()?;
        change_journal(&root, |db| db.forget(&relative))?;
        Ok(())
    }
}

impl GuardCheck for DeleteGuard {
    fn check(&mut self) -> Option<DeleteAlert> {
        <DeleteGuard>::check(self)
    }

    fn record_current(&mut self) -> bool {
        <DeleteGuard>::record_current(self)
    }

    fn record_deletions(&mut self) -> bool {
        <DeleteGuard>::record_deletions(self)
    }

    fn restore_from_server(&mut self) -> native_engine::Result<usize> {
        <DeleteGuard>::restore_from_server(self)
    }

    fn forget(&mut self, paths: &[PathBuf]) -> native_engine::Result<()> {
        <DeleteGuard>::forget(self, paths)
    }
}

/// Apply `change` to the journal of `root`, if there is one. This runs on the
/// GTK thread, so a damaged journal is an error that changes nothing. It is
/// rebuilt on another thread, because the folder is blocked and no run would:
/// the next attempt finds it repaired (#467).
fn change_journal<T>(
    root: &Path,
    change: impl FnOnce(&native_engine::StateDb) -> native_engine::Result<T>,
) -> native_engine::Result<Option<T>> {
    let journal = root.join(".nextsync").join("state.db");
    if !journal.try_exists()? {
        return Ok(None);
    }
    let changed = native_engine::StateDb::open_unchecked(&journal).and_then(|db| change(&db));
    if changed.as_ref().is_err_and(|e| e.is_damaged_journal()) {
        std::thread::spawn(move || {
            if let Err(error) = native_engine::StateDb::repair(&journal) {
                eprintln!("{error}");
            }
        });
    }
    changed.map(Some)
}

/// Absolute, `~`-expanded form of a local root.
fn absolute_root(path: &Path) -> PathBuf {
    let expanded = expanduser(&path.to_string_lossy());
    std::path::absolute(&expanded).unwrap_or(expanded)
}

/// Groups of missing paths for the deletion-review dialog (issue #182).
///
/// A mass deletion (a removed vendored SDK, a virtualenv, build caches)
/// disappears as thousands of paths under a handful of top-level
/// directories; a flat list of individual paths is unreadable in a small
/// dialog. Grouping by the first path component surfaces *what* is being
/// deleted at a glance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeletionReviewRow {
    /// A top-level directory with its missing-path count and the paths
    /// themselves (the UI caps how many it expands).
    Group {
        /// First path component shared by every path in the group.
        prefix: String,
        /// Missing paths under the prefix.
        count: usize,
        /// The grouped paths, sorted.
        paths: Vec<String>,
    },
    /// A single missing path shown on its own (loose root files and
    /// directories too small to be worth a group).
    File(String),
}

/// Groups with at most this many paths are flattened to individual rows
/// instead of getting a group row (issue #182).
pub const DELETION_GROUP_MIN: usize = 5;

/// Build the row model for the deletion-review dialog (issue #182):
/// one [`DeletionReviewRow::Group`] per top-level directory with more than
/// [`DELETION_GROUP_MIN`] missing paths, individual
/// [`DeletionReviewRow::File`] rows for everything else. Groups come first,
/// largest first (ties by name); files last, sorted.
pub fn deletion_review_rows(paths: &[String]) -> Vec<DeletionReviewRow> {
    let mut groups: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut loose: Vec<String> = Vec::new();
    for path in paths {
        match path.split_once('/') {
            Some((prefix, _)) if !prefix.is_empty() => groups
                .entry(prefix.to_string())
                .or_default()
                .push(path.clone()),
            _ => loose.push(path.clone()),
        }
    }
    let mut grouped: Vec<DeletionReviewRow> = Vec::new();
    let mut small: Vec<String> = Vec::new();
    for (prefix, mut members) in groups {
        members.sort();
        if members.len() > DELETION_GROUP_MIN {
            grouped.push(DeletionReviewRow::Group {
                prefix,
                count: members.len(),
                paths: members,
            });
        } else {
            small.extend(members);
        }
    }
    grouped.sort_by(|a, b| {
        let (
            DeletionReviewRow::Group {
                prefix: pa,
                count: ca,
                ..
            },
            DeletionReviewRow::Group {
                prefix: pb,
                count: cb,
                ..
            },
        ) = (a, b)
        else {
            unreachable!("only groups are collected here");
        };
        cb.cmp(ca).then_with(|| pa.cmp(pb))
    });
    small.extend(loose);
    small.sort();
    grouped.extend(small.into_iter().map(DeletionReviewRow::File));
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{tempdir, TempDir};

    fn paths_of(row: &DeletionReviewRow) -> usize {
        match row {
            DeletionReviewRow::Group { count, .. } => *count,
            DeletionReviewRow::File(_) => 1,
        }
    }

    #[test]
    fn deletion_review_groups_by_top_level_directory() {
        let mut paths: Vec<String> = (0..10).map(|i| format!("sdk/src/file{i}.go")).collect();
        paths.extend((0..3).map(|i| format!("cache/build/obj{i}.o")));
        paths.push("notes.md".to_string());
        paths.push("cache/loose.txt".to_string());
        let rows = deletion_review_rows(&paths);
        // sdk/ has 10 paths -> group; cache/ has 4 -> flattened; loose file.
        let groups: Vec<&DeletionReviewRow> = rows
            .iter()
            .filter(|row| matches!(row, DeletionReviewRow::Group { .. }))
            .collect();
        assert_eq!(groups.len(), 1);
        let DeletionReviewRow::Group {
            prefix,
            count,
            paths,
        } = groups[0]
        else {
            unreachable!();
        };
        assert_eq!(prefix, "sdk");
        assert_eq!(count, &10);
        assert!(paths.iter().all(|path| path.starts_with("sdk/")));
        // Small group and the loose file appear as individual rows, sorted.
        let files: Vec<&String> = rows
            .iter()
            .filter_map(|row| match row {
                DeletionReviewRow::File(path) => Some(path),
                _ => None,
            })
            .collect();
        assert_eq!(files.len(), 5);
        assert!(files.contains(&&"notes.md".to_string()));
        assert!(files.contains(&&"cache/loose.txt".to_string()));
        // Totals are preserved.
        assert_eq!(rows.iter().map(paths_of).sum::<usize>(), 15);
    }

    #[test]
    fn deletion_review_sorts_groups_by_count_then_name() {
        let mut paths: Vec<String> = (0..9).map(|i| format!("bbb/{i}")).collect();
        paths.extend((0..20).map(|i| format!("aaa/{i}")));
        paths.extend((0..9).map(|i| format!("ccc/{i}")));
        let rows = deletion_review_rows(&paths);
        let prefixes: Vec<&str> = rows
            .iter()
            .filter_map(|row| match row {
                DeletionReviewRow::Group { prefix, .. } => Some(prefix.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(prefixes, vec!["aaa", "bbb", "ccc"]);
    }

    #[test]
    fn deletion_review_handles_empty_and_deep_paths() {
        assert!(deletion_review_rows(&[]).is_empty());
        let rows = deletion_review_rows(&["a/b/c/d/e.txt".to_string()]);
        assert_eq!(
            rows,
            vec![DeletionReviewRow::File("a/b/c/d/e.txt".to_string())]
        );
    }

    fn root() -> TempDir {
        tempdir().expect("tempdir works")
    }

    fn write_files(base: &Path, files: &[&str]) {
        for name in files {
            let path = base.join(name);
            fs::create_dir_all(path.parent().expect("has a parent")).expect("mkdir");
            fs::write(path, "x").expect("write");
        }
    }

    fn guard_for(base: &Path, guard: DeleteGuardConfig) -> (DeleteGuard, TempDir) {
        let manifest_dir = root();
        let manifest = DeleteGuardManifest::new(manifest_dir.path().join("guard.json"));
        let guard = DeleteGuard::new(
            "test-fingerprint".to_string(),
            base,
            ExclusionMatcher::new(vec!["*.swp".to_string()], true),
            guard,
            manifest,
        );
        (guard, manifest_dir)
    }

    fn guard_config(count: i64, percent: i64) -> DeleteGuardConfig {
        DeleteGuardConfig {
            enabled: true,
            count_threshold: count,
            percent_threshold: percent,
        }
    }

    // ---- scan_local_files ---------------------------------------------------

    #[test]
    fn scan_lists_regular_files_recursively() {
        let dir = root();
        write_files(dir.path(), &["a.txt", "sub/b.bin"]);
        let matcher = ExclusionMatcher::new(Vec::<String>::new(), true);
        let mut files = scan_local_files(dir.path(), &matcher);
        files.sort();
        assert_eq!(files, ["a.txt", "sub/b.bin"]);
    }

    #[test]
    fn scan_ignores_journal_and_excluded_names() {
        let dir = root();
        write_files(dir.path(), &[".sync_1.db", "junk.swp", "keep.txt"]);
        let matcher = ExclusionMatcher::new(["*.swp"], true);
        assert_eq!(scan_local_files(dir.path(), &matcher), ["keep.txt"]);
    }

    #[test]
    fn scan_missing_root_is_empty() {
        let matcher = ExclusionMatcher::new(Vec::<String>::new(), true);
        assert!(scan_local_files(Path::new("/nonexistent/guard-root"), &matcher).is_empty());
    }

    #[test]
    fn scan_skips_symlinks() {
        let dir = root();
        write_files(dir.path(), &["real.txt"]);
        let link = dir.path().join("linked.txt");
        let _ = std::os::unix::fs::symlink(dir.path().join("real.txt"), &link);
        let matcher = ExclusionMatcher::new(Vec::<String>::new(), true);
        assert_eq!(scan_local_files(dir.path(), &matcher), ["real.txt"]);
    }

    // ---- sync database names ------------------------------------------------

    #[test]
    fn sync_database_names() {
        for name in [
            ".sync_1.db",
            ".sync_0a1b2c3d4e5f.db",
            "._sync_0a1b2c3d4e5f.db",
            ".sync_0a1b2c3d4e5f.db-wal",
            ".sync_0a1b2c3d4e5f.db-shm",
            ".sync_0a1b2c3d4e5f.db-journal",
        ] {
            assert!(is_sync_database_name(name), "{name} is a journal");
        }
        for name in [
            "sync_clientes.db",
            "sync_1.db",
            "_sync_1.db",
            "syncthing.db",
            ".sync.db",
            ".sync_.db",
            ".sync_notes.db",
            ".sync_1.db.bak",
            "report.pdf",
            ".gitignore",
        ] {
            assert!(!is_sync_database_name(name), "{name} is not a journal");
        }
    }

    #[test]
    fn find_sync_databases_returns_only_top_level_journals() {
        let dir = root();
        write_files(dir.path(), &[".sync_1.db", ".sync_2.db", "sub/.sync_3.db"]);
        let found = find_sync_databases(dir.path());
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|path| path.parent() == Some(dir.path())));
    }

    // ---- manifest -----------------------------------------------------------

    #[test]
    fn manifest_paths_differ_per_folder() {
        let a =
            DeleteGuardManifest::for_folder("https://cloud.example.com", "alice", "/tmp/NC", "");
        let b =
            DeleteGuardManifest::for_folder("https://cloud.example.com", "alice", "/tmp/Other", "");
        assert_ne!(a.path(), b.path());
        assert!(a
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("delete-guard-"));
        assert!(a.path().to_string_lossy().ends_with(".json"));
    }

    #[test]
    fn manifest_save_and_load_round_trip() {
        let dir = root();
        let manifest = DeleteGuardManifest::new(dir.path().join("guard.json"));
        manifest
            .save(
                "fp",
                dir.path(),
                &[
                    ManifestFile {
                        path: "b.txt".into(),
                        size: 2,
                        mtime: 200,
                    },
                    ManifestFile {
                        path: "a.txt".into(),
                        size: 1,
                        mtime: 100,
                    },
                ],
            )
            .expect("save");
        let loaded = manifest.load().expect("load");
        let paths: Vec<&str> = loaded.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "b.txt"]);
        assert_eq!(loaded.account_fingerprint, "fp");
        let meta = fs::metadata(manifest.path()).expect("metadata");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn missing_or_corrupt_manifest_loads_none() {
        let dir = root();
        let manifest = DeleteGuardManifest::new(dir.path().join("guard.json"));
        assert!(manifest.load().is_none());
        fs::write(manifest.path(), "not json").expect("write");
        assert!(manifest.load().is_none());
    }

    #[test]
    fn wrong_format_manifest_loads_none() {
        let dir = root();
        let manifest = DeleteGuardManifest::new(dir.path().join("guard.json"));
        let payload = DeleteGuardManifestData {
            format: 99,
            account_fingerprint: "fp".into(),
            local_root: "/tmp".into(),
            files: vec![],
            rescanned: false,
        };
        let text = serde_json::to_string(&payload).unwrap();
        fs::write(manifest.path(), text).expect("write");
        assert!(manifest.load().is_none());
    }

    // ---- DeleteGuard behaviour ----------------------------------------------

    #[test]
    fn no_manifest_means_no_alert() {
        let dir = root();
        write_files(dir.path(), &["a.txt"]);
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.check().is_none());
    }

    #[test]
    fn mass_deletion_is_blocked() {
        let dir = root();
        write_files(dir.path(), &["a.txt", "b.txt", "c.txt", "d.txt"]);
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.record_current());
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::remove_file(dir.path().join(name)).expect("remove");
        }
        let alert = guard.check().expect("alert");
        assert_eq!(alert.reason, "mass_local_deletion");
        assert_eq!(alert.missing_paths.len(), 3);
        assert!(alert.can_approve_once);
        assert_eq!(alert.previous_count, 4);
        assert_eq!(alert.current_count, 1);
    }

    #[test]
    fn mass_rename_alone_stays_quiet() {
        let dir = root();
        for (name, bytes) in [
            ("a.txt", b"aaaa".as_slice()),
            ("b.txt", b"bbbbbb".as_slice()),
            ("c.txt", b"cccccccc".as_slice()),
            ("d.txt", b"dddddddddd".as_slice()),
        ] {
            fs::write(dir.path().join(name), bytes).expect("write");
        }
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.record_current());
        for (from, to) in [("a.txt", "x.txt"), ("b.txt", "y.txt"), ("c.txt", "z.txt")] {
            fs::rename(dir.path().join(from), dir.path().join(to)).expect("rename");
        }
        // Same files under new names: not a deletion, the guard stays quiet.
        assert!(guard.check().is_none());
    }

    /// A synchronized folder of ten files that got a name that is not text, with
    /// the journal the engine keeps for it.
    fn renamed_to_a_bad_name(base: &Path) -> (DeleteGuard, TempDir, PathBuf) {
        use std::os::unix::ffi::OsStrExt;
        let docs = base.join("docs");
        fs::create_dir(&docs).expect("mkdir");
        fs::create_dir(base.join(".nextsync")).expect("mkdir");
        let db = native_engine::StateDb::open(&base.join(".nextsync/state.db")).expect("db");
        let mut paths = vec!["docs".to_string()];
        for i in 0..10 {
            paths.push(format!("docs/{i}.txt"));
            fs::write(base.join(&paths[i + 1]), format!("{i}")).expect("write");
        }
        for path in &paths {
            let meta = fs::metadata(base.join(path)).expect("meta");
            db.upsert(&native_engine::db::DbEntry {
                path: path.clone(),
                is_dir: meta.is_dir(),
                size: if meta.is_dir() { 0 } else { meta.len() },
                mtime: meta.mtime(),
                inode: meta.ino(),
                etag: "e".into(),
                fileid: None,
            })
            .expect("upsert");
        }
        let (guard, manifest_dir) = guard_for(base, guard_config(3, 60));
        assert!(guard.record_current());
        let bad = base.join(std::ffi::OsStr::from_bytes(b"d\xf3cs"));
        fs::rename(docs, &bad).expect("rename");
        (guard, manifest_dir, bad)
    }

    /// Issue #451: the files stay on the server, in the journal and in the
    /// baseline, run after run, until they are really deleted.
    #[test]
    fn files_under_a_bad_name_are_not_missing_until_they_are_deleted() {
        let dir = root();
        let (guard, _manifest_dir, bad) = renamed_to_a_bad_name(dir.path());
        for _ in 0..3 {
            assert!(guard.check().is_none());
            assert!(guard.record_current());
        }
        fs::remove_dir_all(bad).expect("remove");
        let alert = guard.check().expect("alert");
        assert_eq!(alert.missing_paths.len(), 10);
    }

    /// Issue #506: the engine leaves that folder alone, so there is nothing to
    /// ask about, and the files stay in the baseline. What is there instead is
    /// not part of it.
    #[test]
    fn files_on_a_disk_that_was_removed_are_not_missing() {
        let dir = root();
        let (guard, _manifest_dir, bad) = renamed_to_a_bad_name(dir.path());
        assert!(guard.record_current());
        fs::remove_dir_all(&bad).expect("remove");
        assert_eq!(guard.check().expect("alert").missing_paths.len(), 10);

        let db = native_engine::StateDb::open(&dir.path().join(".nextsync/state.db")).expect("db");
        let rows = db.load_all().expect("entries");
        let folder = rows[0].path.split('/').next().expect("folder").to_string();
        let mounts = format!(r#"{{"folders":["{folder}"]}}"#);
        db.set_meta("mounts", &mounts).expect("mounts");
        for instead in [false, true] {
            if instead {
                fs::create_dir(dir.path().join(&folder)).expect("mkdir");
                fs::write(dir.path().join(&folder).join("stranger"), "another file")
                    .expect("write");
            }
            assert!(guard.check().is_none());
            assert!(guard.record_current());
            let baseline = guard.manifest.load().expect("manifest").files;
            assert!(!baseline.iter().any(|file| file.path.ends_with("stranger")));
            let hidden = baseline.iter().filter(|f| f.path.starts_with(&folder));
            assert_eq!(hidden.count(), 10);
        }

        // Nor after another disk took its place.
        let held = format!(r#"{{"folders":[],"held":["{folder}"]}}"#);
        db.set_meta("mounts", &held).expect("mounts");
        assert!(guard.check().is_none());

        db.set_meta("mounts", r#"{"folders":[]}"#).expect("mounts");
        assert_eq!(guard.check().expect("alert").missing_paths.len(), 10);
    }

    /// Issues #384 and #506: a folder whose disk is away and one that was just
    /// excluded, at the same time. Only what was deleted is missing.
    #[test]
    fn neither_a_removed_disk_nor_an_excluded_folder_is_missing() {
        let dir = root();
        let base = dir.path();
        fs::create_dir(base.join(".nextsync")).expect("mkdir");
        let db = native_engine::StateDb::open(&base.join(".nextsync/state.db")).expect("db");
        for folder in ["away", "away/out", "out", "k"] {
            fs::create_dir(base.join(folder)).expect("mkdir");
            for i in 0..5 {
                let path = format!("{folder}/{i}");
                fs::write(base.join(&path), "x").expect("write");
                let meta = fs::metadata(base.join(&path)).expect("meta");
                db.upsert(&native_engine::db::DbEntry {
                    path,
                    is_dir: false,
                    size: meta.len(),
                    mtime: meta.mtime(),
                    inode: meta.ino(),
                    etag: "e".into(),
                    fileid: None,
                })
                .expect("upsert");
            }
        }
        db.set_meta("mounts", r#"{"folders":["away"]}"#)
            .expect("mounts");
        let (mut guard, _manifest_dir) = guard_for(base, guard_config(1, 1));
        assert!(guard.record_current());
        guard.matcher = ExclusionMatcher::new(["out"], true);
        for gone in ["away", "out"] {
            fs::remove_dir_all(base.join(gone)).expect("remove");
        }
        assert!(guard.check().is_none());
        fs::remove_file(base.join("k/1")).expect("remove");
        fs::remove_file(base.join("k/2")).expect("remove");
        assert_eq!(guard.check().expect("alert").missing_paths, ["k/1", "k/2"]);

        // Without the rows of a folder that was excluded, as after a run.
        for entry in db.load_all().expect("rows") {
            if entry.path.starts_with("away") {
                db.remove(&entry.path).expect("remove");
            }
        }
        fs::create_dir(base.join("away")).expect("mkdir");
        fs::write(base.join("away/stranger"), "x").expect("write");
        let mounts = r#"{"folders":["away"],"held":["away"],"excluded":["away"]}"#;
        db.set_meta("mounts", mounts).expect("mounts");
        let known = scan_known_files(base, &guard.matcher);
        assert!(!known.iter().any(|file| file.path.starts_with("away")));
    }

    /// Issues #384 and #506: a file that is excluded, here by the folder above
    /// it, is not what a folder lacks after its disk was removed.
    #[test]
    fn an_excluded_file_does_not_leave_its_folder_alone() {
        let dir = root();
        let base = dir.path();
        fs::create_dir(base.join(".nextsync")).expect("mkdir");
        fs::create_dir_all(base.join("disk/out")).expect("mkdir");
        let db = native_engine::StateDb::open(&base.join(".nextsync/state.db")).expect("db");
        for path in ["disk/a", "disk/out/b"] {
            fs::write(base.join(path), "x").expect("write");
            let meta = fs::metadata(base.join(path)).expect("meta");
            db.upsert(&native_engine::db::DbEntry {
                path: path.into(),
                is_dir: false,
                size: meta.len(),
                mtime: meta.mtime(),
                inode: meta.ino(),
                etag: "e".into(),
                fileid: None,
            })
            .expect("upsert");
        }
        db.set_meta("mounts", r#"{"folders":["disk"]}"#)
            .expect("mounts");
        fs::remove_dir_all(base.join("disk/out")).expect("remove");
        fs::write(base.join("disk/new"), "x").expect("write");
        let paths = |matcher: &ExclusionMatcher| {
            let known = scan_known_files(base, matcher);
            let mut paths: Vec<String> = known.into_iter().map(|file| file.path).collect();
            paths.sort();
            paths
        };
        let all = ExclusionMatcher::new(Vec::<String>::new(), true);
        assert_eq!(paths(&all), ["disk/a", "disk/out/b"]);
        let without = ExclusionMatcher::new(["out"], true);
        assert_eq!(paths(&without), ["disk/a", "disk/new"]);
    }

    /// Issue #506: the real question to the system, which tests cannot mount on.
    #[test]
    fn the_scan_sees_mount_points() {
        let mounts = scan_tree(Path::new("/dev"), &ExclusionMatcher::new([""; 0], true)).mounts;
        let mounted = is_mount_point(Path::new("/dev/pts")).unwrap_or(false);
        assert_eq!(mounts.contains("pts"), mounted);
    }

    /// Issue #451: nothing in the folder is the file it was, and the engine
    /// remembers what it stands for.
    #[test]
    fn files_made_again_under_a_bad_name_are_not_missing() {
        let dir = root();
        let (guard, _manifest_dir, bad) = renamed_to_a_bad_name(dir.path());
        let db = native_engine::StateDb::open(&dir.path().join(".nextsync/state.db")).expect("db");
        let entries = db.load_all().expect("entries");
        let rows = entries.iter().map(|row| (row.path.as_str(), row)).collect();
        let left_out = scan_tree(dir.path(), &guard.matcher).left_out;
        let memory = db.held_by_local_name().expect("memory");
        db.hold_by_local_name(&memory.update(&left_out, &rows, |_| true))
            .expect("hold");

        let old = dir.path().join("old.swp");
        fs::rename(&bad, &old).expect("rename");
        fs::create_dir(&bad).expect("mkdir");
        fs::write(bad.join("other.txt"), "made again").expect("write");
        fs::remove_dir_all(old).expect("remove");
        assert!(guard.check().is_none());
        assert!(guard.record_current());
        fs::remove_dir_all(bad).expect("remove");
        assert_eq!(guard.check().expect("alert").missing_paths.len(), 10);
    }

    /// Issue #451: a name with U+FFFD is text. If it was synchronized, it is
    /// missing like any other.
    #[test]
    fn a_synchronized_name_that_only_looks_bad_still_alerts() {
        let dir = root();
        fs::create_dir(dir.path().join(".nextsync")).expect("mkdir");
        let db = native_engine::StateDb::open(&dir.path().join(".nextsync/state.db")).expect("db");
        let names: Vec<String> = (0..5).map(|i| format!("a\u{fffd}{i}.txt")).collect();
        for name in &names {
            let path = dir.path().join(name);
            fs::write(&path, name).expect("write");
            let meta = fs::metadata(path).expect("meta");
            db.upsert(&native_engine::db::DbEntry {
                path: name.clone(),
                is_dir: false,
                size: meta.len(),
                mtime: meta.mtime(),
                inode: meta.ino(),
                etag: "e".into(),
                fileid: None,
            })
            .expect("upsert");
        }
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.record_current());
        for name in &names[..4] {
            fs::remove_file(dir.path().join(name)).expect("remove");
        }
        assert_eq!(guard.check().expect("alert").missing_paths, names[..4]);
    }

    /// Issue #451: the baseline of an earlier version also has files that never
    /// were on the server.
    #[test]
    fn an_old_baseline_with_bad_names_raises_no_alert() {
        let dir = root();
        let (guard, _manifest_dir, _) = renamed_to_a_bad_name(dir.path());
        let mut files = guard.manifest.load().expect("manifest").files;
        for i in 0..10 {
            files.push(ManifestFile {
                path: format!("d\u{fffd}cs/{i}.txt"),
                size: 1,
                mtime: 1,
            });
        }
        guard
            .manifest
            .write(&guard.fingerprint, &guard.local_root, &files, false)
            .expect("write");
        assert!(guard.check().is_none());
    }

    #[test]
    fn rename_is_excluded_but_real_deletions_still_alert() {
        let dir = root();
        for (name, bytes) in [
            ("a.txt", b"aaaa".as_slice()),
            ("b.txt", b"bbbbbb".as_slice()),
            ("c.txt", b"cccccccc".as_slice()),
            ("d.txt", b"dddddddddd".as_slice()),
        ] {
            fs::write(dir.path().join(name), bytes).expect("write");
        }
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.record_current());
        // a.txt -> x.txt keeps the same bytes and mtime: a rename.
        fs::rename(dir.path().join("a.txt"), dir.path().join("x.txt")).expect("rename");
        // b, c, d are genuinely deleted and must still trip the guard.
        for name in ["b.txt", "c.txt", "d.txt"] {
            fs::remove_file(dir.path().join(name)).expect("remove");
        }
        let alert = guard.check().expect("alert");
        assert_eq!(alert.reason, "mass_local_deletion");
        assert_eq!(alert.missing_paths, ["b.txt", "c.txt", "d.txt"]);
    }

    #[test]
    fn percent_threshold_can_trigger_with_few_files() {
        let dir = root();
        write_files(dir.path(), &["a.txt", "b.txt"]);
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(100, 50));
        assert!(guard.record_current());
        fs::remove_file(dir.path().join("a.txt")).expect("remove");
        let alert = guard.check().expect("alert");
        assert_eq!(alert.reason, "mass_local_deletion");
    }

    #[test]
    fn emptied_folder_is_blocked() {
        let dir = root();
        write_files(dir.path(), &["a.txt"]);
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.record_current());
        fs::remove_file(dir.path().join("a.txt")).expect("remove");
        let alert = guard.check().expect("alert");
        assert_eq!(alert.reason, "folder_emptied");
        assert!(alert.can_approve_once);
    }

    #[test]
    fn missing_folder_is_blocked_and_not_approvable() {
        let dir = root();
        write_files(dir.path(), &["a.txt"]);
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.record_current());
        fs::remove_dir_all(dir.path()).expect("rmtree");
        let alert = guard.check().expect("alert");
        assert_eq!(alert.reason, "folder_missing");
        assert!(!alert.can_approve_once);
    }

    #[test]
    fn small_deletion_is_allowed() {
        let dir = root();
        write_files(dir.path(), &["a.txt", "b.txt", "c.txt", "d.txt"]);
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.record_current());
        fs::remove_file(dir.path().join("a.txt")).expect("remove");
        assert!(guard.check().is_none());
    }

    #[test]
    fn disabled_guard_never_alerts() {
        let dir = root();
        write_files(dir.path(), &["a.txt"]);
        let manifest_dir = root();
        let guard = DeleteGuard::new(
            "test-fingerprint".to_string(),
            dir.path(),
            ExclusionMatcher::new(Vec::<String>::new(), true),
            DeleteGuardConfig {
                enabled: false,
                count_threshold: 3,
                percent_threshold: 60,
            },
            DeleteGuardManifest::new(manifest_dir.path().join("guard.json")),
        );
        let _manifest_dir = manifest_dir;
        assert!(guard.record_current());
        fs::remove_file(dir.path().join("a.txt")).expect("remove");
        assert!(guard.check().is_none());
    }

    #[test]
    fn record_current_updates_the_baseline() {
        let dir = root();
        write_files(dir.path(), &["a.txt"]);
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.record_current());
        write_files(dir.path(), &["b.txt"]);
        assert!(guard.record_current());
        fs::remove_file(dir.path().join("a.txt")).expect("remove");
        assert!(guard.check().is_none());
    }

    #[test]
    fn fingerprint_mismatch_ignores_the_manifest() {
        let dir = root();
        write_files(dir.path(), &["a.txt"]);
        let manifest_dir = root();
        let manifest = || DeleteGuardManifest::new(manifest_dir.path().join("guard.json"));
        let other = DeleteGuard::new(
            "different-fingerprint".to_string(),
            dir.path(),
            ExclusionMatcher::new(Vec::<String>::new(), true),
            guard_config(3, 60),
            manifest(),
        );
        assert!(other.record_current());
        fs::remove_file(dir.path().join("a.txt")).expect("remove");
        let guard = DeleteGuard::new(
            "test-fingerprint".to_string(),
            dir.path(),
            ExclusionMatcher::new(Vec::<String>::new(), true),
            guard_config(3, 60),
            manifest(),
        );
        let _manifest_dir = manifest_dir;
        assert!(guard.check().is_none());
    }

    #[test]
    fn restore_from_server_resets_baseline() {
        let dir = root();
        write_files(dir.path(), &["a.txt", "b.txt"]);
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.record_current());
        fs::remove_file(dir.path().join("a.txt")).expect("remove");
        fs::remove_file(dir.path().join("b.txt")).expect("remove");
        assert!(guard.check().is_some());

        guard.restore_from_server().expect("restore");
        // The baseline now matches the emptied tree, so the guard is quiet.
        assert!(guard.check().is_none());
        assert!(guard.record_current());
    }

    #[test]
    fn restore_from_server_keeps_user_databases() {
        let dir = root();
        write_files(dir.path(), &["a.txt", "sync_clientes.db", "syncthing.db"]);
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.record_current());
        fs::remove_file(dir.path().join("a.txt")).expect("remove");

        guard.restore_from_server().expect("restore");

        assert!(dir.path().join("sync_clientes.db").exists());
        assert!(dir.path().join("syncthing.db").exists());
    }

    #[test]
    fn restore_without_journals_still_resets_baseline() {
        let dir = root();
        write_files(dir.path(), &["a.txt"]);
        let (guard, _manifest_dir) = guard_for(dir.path(), guard_config(3, 60));
        assert!(guard.record_current());
        fs::remove_file(dir.path().join("a.txt")).expect("remove");
        assert!(guard.check().is_some());
        assert_eq!(guard.restore_from_server().expect("restore"), 0);
        assert!(guard.check().is_none());
    }

    // ---- issue #375: the post-run baseline comes from the journal ------------

    /// Write the engine's journal for `files`, as a synced folder would have it.
    fn journal(base: &Path, files: &[String]) {
        let db = native_engine::StateDb::open(&base.join(".nextsync").join("state.db"))
            .expect("journal opens");
        for path in files {
            db.upsert(&native_engine::DbEntry {
                path: path.clone(),
                is_dir: false,
                size: 1,
                mtime: 1_000,
                etag: "\"e\"".into(),
                fileid: Some("1".into()),
                inode: 42,
            })
            .expect("upsert");
        }
    }

    fn named(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("file{i:03}.txt")).collect()
    }

    fn refs(files: &[String]) -> Vec<&str> {
        files.iter().map(String::as_str).collect()
    }

    /// Like [`guard_for`], but the engine's own `.nextsync` state directory is
    /// excluded so the disk scan matches what the engine sees (its journal
    /// never lists the state directory).
    fn guard_excluding_state_dir(base: &Path, config: DeleteGuardConfig) -> (DeleteGuard, TempDir) {
        let manifest_dir = root();
        let guard = DeleteGuard::new(
            "test-fingerprint".to_string(),
            base,
            ExclusionMatcher::new(vec!["*.swp".to_string(), ".nextsync".to_string()], true),
            config,
            DeleteGuardManifest::new(manifest_dir.path().join("guard.json")),
        );
        (guard, manifest_dir)
    }

    /// Issue #375: files removed while a run is in flight are still journaled
    /// when it ends, so the new baseline keeps them and the next request shows
    /// the review instead of silently deleting them on the server.
    #[test]
    fn files_removed_during_a_run_are_kept_in_the_next_baseline() {
        let dir = root();
        let files = named(100);
        write_files(dir.path(), &refs(&files));
        let (guard, _manifest_dir) = guard_excluding_state_dir(dir.path(), guard_config(10, 60));
        journal(dir.path(), &files);
        assert!(guard.record_current());

        // 15 files disappear while a run is in flight. The engine planned its
        // actions from the start-of-run scan, so the journal still has all 100.
        for name in &files[..15] {
            fs::remove_file(dir.path().join(name)).expect("remove");
        }
        assert!(guard.record_current());

        let alert = guard.check().expect("the review");
        assert_eq!(alert.reason, "mass_local_deletion");
        assert_eq!(alert.missing_paths.len(), 15);
        assert_eq!(alert.previous_count, 100);
        assert_eq!(alert.current_count, 85);
        assert!(alert.can_approve_once);
    }

    /// Issue #375: an entry whose deletion reached the server is dropped from
    /// the baseline, so small synced deletions never add up to a false review.
    #[test]
    fn a_synced_small_deletion_is_dropped_from_the_baseline() {
        let dir = root();
        let files = named(10);
        write_files(dir.path(), &refs(&files));
        let (guard, manifest_dir) = guard_excluding_state_dir(dir.path(), guard_config(10, 60));
        journal(dir.path(), &files);
        assert!(guard.record_current());

        // One file deleted and synced: the engine also dropped it from the
        // journal, so the baseline must not carry it over.
        fs::remove_file(dir.path().join(&files[0])).expect("remove");
        let db = native_engine::StateDb::open(&dir.path().join(".nextsync").join("state.db"))
            .expect("journal opens");
        db.remove(&files[0]).expect("remove");
        assert!(guard.record_current());

        let manifest = DeleteGuardManifest::new(manifest_dir.path().join("guard.json"))
            .load()
            .expect("manifest");
        assert_eq!(manifest.files.len(), 9, "the synced deletion is not kept");
        assert!(guard.check().is_none());
    }

    /// Issue #467: with a journal nobody can read, the disk must not become the
    /// baseline, or the files that went missing would be forgotten.
    #[test]
    fn an_unreadable_journal_leaves_the_baseline_alone() {
        let dir = root();
        let files = named(10);
        write_files(dir.path(), &refs(&files));
        let (guard, manifest_dir) = guard_excluding_state_dir(dir.path(), guard_config(3, 60));
        journal(dir.path(), &files);
        assert!(guard.record_current());
        let manifest = manifest_dir.path().join("guard.json");
        let before = fs::read(&manifest).expect("manifest");

        for file in &files[..4] {
            fs::remove_file(dir.path().join(file)).expect("remove");
        }
        fs::write(dir.path().join(".nextsync/state.db"), "not a database").expect("break");

        assert!(!guard.record_current());
        assert_eq!(fs::read(&manifest).expect("manifest"), before);
        assert_eq!(guard.check().expect("the review").missing_paths.len(), 4);
    }

    /// Give `path` a second row that the index does not know.
    fn repeat_behind_the_index(journal: &Path, path: &str) {
        behind_the_index(
            journal,
            &format!("INSERT INTO entries SELECT * FROM entries WHERE path = '{path}';"),
        );
    }

    /// The first two rows change places, which the quick check does not see.
    fn exchange_behind_the_index(journal: &Path, _: &str) {
        behind_the_index(
            journal,
            "UPDATE entries SET rowid = -1 WHERE rowid = 1;
             UPDATE entries SET rowid = 1 WHERE rowid = 2;
             UPDATE entries SET rowid = 2 WHERE rowid = -1;",
        );
    }

    /// Run `change` while the entries have no index, so the index misses it.
    fn behind_the_index(journal: &Path, change: &str) {
        let db = rusqlite::Connection::open(journal).expect("open");
        let (root, sql): (i64, String) = db
            .query_row(
                "SELECT i.rootpage, t.sql FROM sqlite_schema i, sqlite_schema t
                 WHERE i.name = 'sqlite_autoindex_entries_1' AND t.name = 'entries'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("schema");
        db.execute_batch(&format!(
            "PRAGMA writable_schema = ON;
             DELETE FROM sqlite_schema WHERE name = 'sqlite_autoindex_entries_1';
             UPDATE sqlite_schema SET sql = replace(sql, ' PRIMARY KEY', '')
                 WHERE name = 'entries';
             PRAGMA writable_schema = RESET;
             {change}
             PRAGMA writable_schema = ON;
             UPDATE sqlite_schema SET sql = '{sql}' WHERE name = 'entries';
             INSERT INTO sqlite_schema(type, name, tbl_name, rootpage, sql)
                 VALUES('index', 'sqlite_autoindex_entries_1', 'entries', {root}, NULL);
             PRAGMA writable_schema = RESET;"
        ))
        .expect("damage");
    }

    /// Issue #467: these run on the GTK thread, so they leave the check and the
    /// rebuild to others.
    #[test]
    fn the_baseline_is_read_without_repairing_the_journal() {
        let dir = root();
        let files = named(10);
        write_files(dir.path(), &refs(&files));
        let (guard, _manifest_dir) = guard_excluding_state_dir(dir.path(), guard_config(3, 60));
        journal(dir.path(), &files);
        let path = dir.path().join(".nextsync/state.db");
        repeat_behind_the_index(&path, &files[0]);
        let before = fs::read(&path).expect("journal");

        assert!(guard.record_current());
        for file in &files[..4] {
            fs::remove_file(dir.path().join(file)).expect("remove");
        }
        assert!(guard.record_current());

        assert_eq!(guard.check().expect("the review").missing_paths.len(), 4);
        assert_eq!(fs::read(&path).expect("journal"), before);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    /// Issue #467: the row the index misses would come back with the rebuild,
    /// and the file would be deleted on the server instead of downloaded.
    #[test]
    fn a_rescan_with_a_damaged_journal_works_once_it_is_repaired() {
        type Forget = fn(&DeleteGuard, &Path) -> native_engine::Result<()>;
        let ways: [Forget; 2] = [
            |guard, _| guard.restore_from_server().map(|_| ()),
            |guard, file| guard.forget(&[file.to_path_buf()]),
        ];
        let damages: [fn(&Path, &str); 2] = [repeat_behind_the_index, exchange_behind_the_index];
        for (forget, damage) in ways
            .iter()
            .flat_map(|way| damages.map(|damage| (way, damage)))
        {
            let dir = root();
            let files = named(10);
            write_files(dir.path(), &refs(&files));
            let (guard, _manifest_dir) = guard_excluding_state_dir(dir.path(), guard_config(1, 60));
            journal(dir.path(), &files);
            let path = dir.path().join(".nextsync/state.db");
            damage(&path, &files[0]);
            let file = dir.path().join(&files[0]);
            fs::remove_file(&file).expect("remove");

            let error = forget(&guard, &file).expect_err("damaged");
            assert!(error.is_damaged_journal(), "{error}");

            let start = std::time::Instant::now();
            while forget(&guard, &file).is_err() {
                assert!(start.elapsed().as_secs() < 30, "never repaired");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let db = native_engine::StateDb::open(&path).expect("journal");
            assert_eq!(db.count().expect("count"), 9);
            assert!(db.entry(&files[0]).expect("entry").is_none());
        }
    }
}
