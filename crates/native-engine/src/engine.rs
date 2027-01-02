//! Sync orchestration.

use crate::db::{DbEntry, Sent, StateDb};
use crate::http::{percent_encode_path, HttpClient, HttpOptions, RemoteEntry};
use crate::local::{scan_all, LocalEntry};
use crate::reconcile::{
    deletes_of_locally_renamed_files, deletes_of_renamed_files, reconcile, same_mtime, sort_plan,
    Action,
};
use crate::unsynced::Rejected;
use crate::{
    CancelToken, ConflictPolicy, EngineConfig, Error, ExitState, Progress, ProgressSink, Provider,
    Result, ServerFailure,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// Consecutive failed runs after which a path is skipped for a while, or until
/// its signature changes. The official engine uses three (nc-desktop
/// `src/libsync/syncengine.cpp`, `checkErrorBlacklisting`).
pub const BLACKLIST_AFTER: u32 = 3;

/// Seconds a path is left alone after `attempts` failed runs: an hour at
/// first, twice as long after each new failure, a day at most (#416).
pub fn blacklist_seconds(attempts: u32) -> i64 {
    match attempts.checked_sub(BLACKLIST_AFTER) {
        None => 0,
        Some(extra) => (3600i64 << extra.min(5)).min(24 * 3600),
    }
}

/// The signature to journal a failure with. Empty, so that it does not count,
/// when the server or the connection may simply work again next time (#416).
fn failure_signature(
    error: &Error,
    action: &Action,
    local: &BTreeMap<&str, &LocalEntry>,
    remote: &BTreeMap<&str, &RemoteEntry>,
) -> String {
    // A transfer the server or connection may simply allow later does not
    // count, and neither does a file that changed on either side while it was
    // being transferred: the next run re-plans it as a conflict (#413, #414).
    // A 412 precondition failure means exactly that on the server side.
    if crate::transfer::retryable(error)
        || matches!(error, Error::LocalChanged(_))
        || matches!(error, Error::Http { status: 412, .. })
    {
        String::new()
    } else {
        signature_for(action, local, remote)
    }
}

/// Only files may be moved aside for a conflict. A directory carries a whole
/// tree: renaming it makes the next pass delete the remote collection.
pub fn conflict_may_rename(path: &std::path::Path) -> bool {
    !path.is_dir()
}

/// Identifies one version of a file so a blacklist entry expires when the file
/// changes. Avoids re-trying a broken transfer forever, and avoids skipping a
/// file that was fixed.
pub fn signature_for(
    action: &Action,
    local: &BTreeMap<&str, &LocalEntry>,
    remote: &BTreeMap<&str, &RemoteEntry>,
) -> String {
    match action {
        Action::Download { rel, etag, .. } => match remote.get(rel.as_str()) {
            Some(entry) if entry.etag == *etag => format!("r:{etag}"),
            // The etag moved since planning: the file changed, so the old
            // failure says nothing about this version.
            _ => String::new(),
        },
        Action::Upload { rel } => match local.get(rel.as_str()) {
            Some(entry) => format!("l:{}:{}", entry.size, entry.mtime),
            None => String::new(),
        },
        _ => String::new(),
    }
}

fn sent_version(l: &LocalEntry, sha1: &str) -> Sent {
    Sent {
        path: l.rel.clone(),
        size: l.size,
        mtime: l.mtime,
        sha1: sha1.to_string(),
    }
}

/// The signature of a version the server accepted and then took back (#383).
fn taken_back(size: u64, mtime: i64) -> String {
    format!("taken back:{size}:{mtime}")
}

/// Refuses a plan that would wipe a large share of the tracked tree, or a
/// stampede of remote deletions. Modelled on the official engine, which aborts
/// when every file looks deleted and no file looked untouched
/// (nc-desktop `src/libsync/syncengine.cpp`, `_hasNoneFiles`/`_hasRemoveFile`).
pub fn check_delete_guard(
    cfg: &crate::DeleteGuardConfig,
    plan: &[Action],
    local_tracked: usize,
    known: usize,
) -> Result<()> {
    if !cfg.enabled {
        return Ok(());
    }
    let deletes = plan.iter().filter(|a| a.is_delete()).count();
    if deletes == 0 {
        return Ok(());
    }
    let remote_deletes = plan
        .iter()
        .filter(|a| matches!(a, Action::DeleteRemote { .. }))
        .count();
    if known > 0 && local_tracked == 0 && cfg.approved_paths.is_empty() {
        return Err(Error::Safety(
            "local folder is empty but the journal is not; refusing to delete".into(),
        ));
    }
    // Ratio over the tracked tree, not over the plan: a large folder with a
    // handful of deletions must still be measurable (#271).
    let total = plan.len().max(local_tracked).max(known).max(1);
    let ratio = deletes as f64 / total as f64;
    // Three independent trips:
    // - the whole tracked tree disappears at once (the signature of a broken
    //   or truncated remote listing, nc-desktop `_hasNoneFiles`),
    // - a large share of the tree, but only once it is a real group: a single
    //   deletion in a small folder is above any ratio and still legitimate,
    // - an absolute stampede on the server.
    const MASS_REMOTE_DELETE: usize = 1000;
    let whole_tree = deletes >= total && total > 0;
    let group_ratio = deletes >= cfg.min_group.max(1) && ratio > cfg.max_delete_ratio;
    if whole_tree || group_ratio || remote_deletes >= MASS_REMOTE_DELETE {
        return Err(Error::Safety(format!(
            "{deletes} of {total} tracked entries would be deleted ({remote_deletes} on the server, limit {:.0}% or {MASS_REMOTE_DELETE} server deletions)",
            cfg.max_delete_ratio * 100.0
        )));
    }
    Ok(())
}

/// Drops transfers that already failed [`BLACKLIST_AFTER`] runs in a row with
/// the same signature, until [`blacklist_seconds`] have gone by. An upload the
/// server took back waits until the file changes (#383). Returns the filtered
/// plan and how many entries went.
pub fn filter_blacklisted(
    plan: Vec<Action>,
    local: &BTreeMap<&str, &LocalEntry>,
    remote: &BTreeMap<&str, &RemoteEntry>,
    db: &StateDb,
) -> (Vec<Action>, usize) {
    let mut skipped = 0usize;
    let now = crate::http::now_epoch();
    let kept = plan
        .into_iter()
        .filter(|action| {
            let signature = signature_for(action, local, remote);
            if signature.is_empty() {
                return true;
            }
            if let (Action::Upload { rel }, Some(l)) = (action, local.get(action.rel())) {
                if matches!(db.failure(rel, &taken_back(l.size, l.mtime)), Ok(Some(_))) {
                    skipped += 1;
                    return false;
                }
            }
            match db.failure(action.rel(), &signature) {
                // A clock set back must not extend the wait, hence `abs`.
                Ok(Some((attempts, at))) if (now - at).abs() < blacklist_seconds(attempts) => {
                    log::debug!("{}: blacklisted after {attempts} failures", action.rel());
                    skipped += 1;
                    false
                }
                _ => true,
            }
        })
        .collect();
    (kept, skipped)
}

/// `meta` key saying a complete walk has been made since stored ETags became
/// trustworthy (#389).
const FULL_WALK: &str = "full_walk";
const FULL_WALK_DONE: &str = "1";

/// The remote entries, whether they are the whole tree, the directories that
/// could not be listed, the server error behind one of them and the entries that
/// cannot be held here.
type Discovered = (
    Vec<RemoteEntry>,
    bool,
    Vec<(String, String)>,
    Option<ServerFailure>,
    Vec<Rejected>,
);

/// What one directory listing contributes to the walk.
struct Listing {
    entries: Vec<RemoteEntry>,
    /// Directories to list next, as path and URL.
    pending: Vec<(String, String)>,
    rejected: Vec<Rejected>,
}

/// Everything the walk has found so far.
struct Found {
    entries: Vec<RemoteEntry>,
    /// Folders that could not be listed, and why.
    unlisted: Vec<(String, String)>,
    server_failure: Option<ServerFailure>,
    rejected: Vec<Rejected>,
    complete: bool,
    /// Ends the run: the account, not one directory, was rejected.
    fatal: Option<Error>,
    pending: Vec<(String, String)>,
    /// Workers holding a directory: each may still add more to `pending`.
    busy: usize,
    listed: u32,
}

/// The walk of the server tree, shared by the workers that list it (#367).
struct Walk {
    found: Mutex<Found>,
    changed: Condvar,
}

/// Counts a worker as busy, and lets the others go on even if it panics.
struct Busy<'a>(&'a Walk);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.lock().busy -= 1;
        self.0.changed.notify_all();
    }
}

impl Walk {
    fn new(root_url: String) -> Self {
        Self {
            found: Mutex::new(Found {
                entries: Vec::new(),
                unlisted: Vec::new(),
                server_failure: None,
                rejected: Vec::new(),
                complete: true,
                fatal: None,
                pending: vec![(String::new(), root_url)],
                busy: 0,
                listed: 0,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Found> {
        self.found.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next directory to list, waiting while others may still find more.
    /// `None` when the walk is over.
    fn next(&self, cancel: &CancelToken) -> Option<(String, String, Busy<'_>)> {
        let mut found = self.lock();
        loop {
            if cancel.is_cancelled() || found.fatal.is_some() {
                return None;
            }
            if let Some((prefix, url)) = found.pending.pop() {
                found.busy += 1;
                return Some((prefix, url, Busy(self)));
            }
            if found.busy == 0 {
                return None;
            }
            found = self
                .changed
                .wait(found)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Adds the outcome of one directory; returns how many are done.
    fn finish(&self, prefix: String, listing: Result<Listing>) -> u32 {
        let mut found = self.lock();
        match listing {
            Ok(listing) => {
                found.entries.extend(listing.entries);
                found.pending.extend(listing.pending);
                found.rejected.extend(listing.rejected);
            }
            // A 403 on one directory is about that directory: it is recorded as
            // unlisted and the run goes on. A 403 on the root is a rejection of
            // the account, and a 401 anywhere is too (#415).
            Err(Error::Auth(m)) => found.fatal = Some(Error::Auth(m)),
            Err(Error::Http {
                status: 403, url, ..
            }) if prefix.is_empty() => {
                found.fatal = Some(Error::Auth(format!("403 {url}")));
            }
            // The root is the whole folder: when the server does not answer it
            // (transport failure or a reverse-proxy 502..=504) nothing can be
            // listed. End the run with that error so the app classifies it as
            // an unreachable server and shows the folder Offline (#474).
            // Nor can anything be listed below a root that makes no sense.
            Err(e)
                if prefix.is_empty()
                    && (unreachable(&e) || matches!(e, Error::Xml(_) | Error::Response(_))) =>
            {
                found.fatal = Some(e);
            }
            Err(e) => {
                log::warn!("propfind /{prefix}: {e}");
                found.complete = false;
                found.server_failure = found.server_failure.or(e.server_failure(false));
                found.unlisted.push((prefix, e.to_string()));
            }
        }
        found.listed += 1;
        let listed = found.listed;
        drop(found);
        self.changed.notify_all();
        listed
    }

    fn into_found(self) -> Found {
        self.found
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whether an error means the server could not be reached at all: a
/// transport failure or a 502..=504 from a reverse proxy in front of it.
fn unreachable(error: &Error) -> bool {
    match error {
        Error::Transport(_) => true,
        Error::Http { status, .. } => matches!(status, 502..=504),
        _ => false,
    }
}

/// Drops uploads and directory creations for paths the server never got to
/// answer about: nothing known remotely, below a directory in `unlisted`.
/// Returns the filtered plan and how many entries went.
fn drop_blind_creations(
    plan: Vec<Action>,
    remote: &BTreeMap<&str, &RemoteEntry>,
    unlisted: &[String],
) -> (Vec<Action>, usize) {
    let before = plan.len();
    let kept: Vec<Action> = plan
        .into_iter()
        .filter(|action| {
            let (Action::Upload { rel } | Action::MkdirRemote { rel }) = action else {
                return true;
            };
            remote.contains_key(rel.as_str())
                || !unlisted.iter().any(|dir| {
                    dir.is_empty()
                        || rel
                            .strip_prefix(dir.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                })
        })
        .collect();
    let dropped = before - kept.len();
    (kept, dropped)
}

/// Nothing is created below a directory that is about to be deleted here: the
/// server no longer has it. What survives the deletion goes up in the next run.
/// Also returns whether anything was held back.
fn hold_back_under_deletions(plan: Vec<Action>) -> (Vec<Action>, bool) {
    let deleted: BTreeSet<String> = plan
        .iter()
        .filter(|a| matches!(a, Action::DeleteLocal { .. }))
        .map(|a| a.rel().to_string())
        .collect();
    let planned = plan.len();
    let plan: Vec<Action> = plan
        .into_iter()
        .filter(|action| {
            let (Action::Upload { rel }
            | Action::MkdirRemote { rel }
            | Action::MoveRemote { to: rel, .. }) = action
            else {
                return true;
            };
            let mut dir = parent_dir(rel);
            while !dir.is_empty() {
                if deleted.contains(&dir) {
                    return false;
                }
                dir = parent_dir(&dir);
            }
            true
        })
        .collect();
    let held_back = plan.len() < planned;
    (plan, held_back)
}

/// What a failed `MOVE` is journaled as, under the old name: with the first
/// signature when the server refused it, with the second when it may work later.
fn move_signatures(to: &str, etag: &str) -> (String, String) {
    (format!("refused:{etag}:{to}"), format!("move:{etag}:{to}"))
}

/// Whether the server will answer the same `MOVE` the same way. A 409 is a
/// missing folder and a 412 a change on the server: the next run plans again
/// with a new listing, and so it does after a 404.
fn move_refused(error: &Error) -> bool {
    matches!(error, Error::Http { status, .. } if !matches!(status, 409 | 412))
        && !crate::transfer::retryable(error)
}

/// The failures of a rename that is no longer planned say nothing about a later
/// one.
fn forget_undone_moves(plan: &[Action], db: &StateDb) -> Result<()> {
    let planned: HashSet<&str> = plan
        .iter()
        .filter_map(|a| match a {
            Action::MoveRemote { from, .. } => Some(from.as_str()),
            _ => None,
        })
        .collect();
    for from in db.failed_moves()? {
        if !planned.contains(from.as_str()) {
            db.clear_failure(&from)?;
        }
    }
    Ok(())
}

/// A rename the server refused, or that failed [`BLACKLIST_AFTER`] runs in a
/// row, travels as an upload plus a deletion instead. Without this, a file
/// whose server allows new files but no renames would never get there (#421).
fn replace_failed_moves(
    plan: Vec<Action>,
    remote: &BTreeMap<&str, &RemoteEntry>,
    db: &StateDb,
) -> Result<Vec<Action>> {
    let mut out = Vec::with_capacity(plan.len());
    for action in plan {
        if let Action::MoveRemote { from, to } = &action {
            let etag = remote.get(from.as_str()).map_or("", |r| r.etag.as_str());
            let (refused, failed) = move_signatures(to, etag);
            if db.failure(from, &refused)?.is_some()
                || matches!(db.failure(from, &failed)?, Some((n, _)) if n >= BLACKLIST_AFTER)
            {
                out.push(Action::Upload { rel: to.clone() });
                out.push(Action::DeleteRemote { rel: from.clone() });
                continue;
            }
        }
        out.push(action);
    }
    sort_plan(&mut out);
    Ok(out)
}

fn uploads_of(plan: &[Action]) -> BTreeSet<String> {
    plan.iter()
        .filter(|a| matches!(a, Action::Upload { .. }))
        .map(|a| a.rel().to_string())
        .collect()
}

/// The files `plan` deletes on the server that may be the old name of one of
/// `names`, which did not get there: the same inode, or the same size and date
/// unless `same_inode` asks for more. Deleting them could leave the server
/// without a copy (#421).
fn old_names<'a>(
    plan: &[Action],
    names: impl Iterator<Item = &'a String>,
    same_inode: bool,
    local: &BTreeMap<&str, &LocalEntry>,
    journal: &BTreeMap<&str, &DbEntry>,
) -> BTreeSet<String> {
    let mut inodes = HashSet::new();
    let mut versions = HashSet::new();
    for l in names.filter_map(|name| local.get(name.as_str())) {
        if l.is_dir {
            continue;
        }
        if l.inode != 0 {
            inodes.insert(l.inode);
        }
        if !same_inode {
            versions.insert((l.size, l.mtime));
        }
    }
    plan.iter()
        .filter(|a| matches!(a, Action::DeleteRemote { .. }))
        .map(Action::rel)
        .filter(|rel| {
            journal.get(rel).is_some_and(|j| {
                !j.is_dir && (inodes.contains(&j.inode) || versions.contains(&(j.size, j.mtime)))
            })
        })
        .map(str::to_string)
        .collect()
}

/// Why something stays on the server although it is gone here.
struct Kept {
    why: String,
    /// The same one in a later run means that nothing changed since.
    signature: String,
}

/// What the local deletions of a run did.
#[derive(Default)]
struct LocalDeletions {
    removed: u32,
    /// Paths that could not be deleted and keep their journal row.
    failed: BTreeSet<String>,
    /// A file that changed here was kept and now counts as new.
    left_to_upload: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncSummary {
    pub exit: ExitState,
    pub downloaded: u32,
    pub uploaded: u32,
    pub deleted_local: u32,
    pub deleted_remote: u32,
    pub conflicts: u32,
    pub errors: u32,
    pub actions: usize,
    /// The run left work for the next one on purpose, and nothing else may
    /// ask for it: the caller should run again.
    pub another_sync_needed: bool,
    /// What to tell the user about a journal that had to be rebuilt (#467).
    pub journal_rebuilt: Option<String>,
    /// A server error among `errors`, one that refused a change first (#478).
    pub server_failure: Option<ServerFailure>,
    /// Server entries whose name cannot be used on this system.
    pub not_synced: Vec<String>,
    /// Those of them that kept a deletion from being applied, on either side,
    /// and the local names that do, unless an earlier run reported it (#451).
    pub deletions_held_by: Vec<String>,
    /// Folders the server listing failed for, and why.
    pub unlisted: Vec<(String, String)>,
    /// Local files and folders left out because their name cannot travel, in a
    /// form that can be shown. Only those not reported by an earlier run (#451).
    pub not_synced_local: Vec<String>,
    /// Files and folders the server has no room for (507, #391).
    pub over_quota: u32,
}

#[allow(clippy::derivable_impls)]
impl Default for ExitState {
    fn default() -> Self {
        ExitState::Success
    }
}

/// Who says the user of a run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Said {
    /// The server, asked by this run.
    Now,
    /// The server, asked by another folder a moment ago.
    Recently,
    /// Not the server: it failed to answer.
    Not,
}

fn unknown_user() -> Error {
    Error::Transport("the server did not say which user this is".into())
}

pub struct Engine {
    cfg: EngineConfig,
}

/// What a finished run knows, for [`Engine::settle_directories`].
struct Outcome<'a> {
    local: &'a BTreeMap<&'a str, &'a LocalEntry>,
    remote: &'a BTreeMap<&'a str, &'a RemoteEntry>,
    /// Whether the remote listing covered the whole tree.
    complete: bool,
    /// Root ETag read before the listing.
    root_etag: Option<&'a str>,
    /// Directories that must not be stored as seen.
    unsettled: &'a BTreeSet<String>,
    /// Directories whose remote content the run changed.
    changed: &'a BTreeSet<String>,
    /// Files the run uploaded, with the ETag the upload itself returned
    /// (`None` when the server did not send one).
    uploaded: &'a BTreeMap<String, Option<String>>,
}

/// `meta` key for the names the user was already told about (#451).
const TOLD_UNSYNCED: &str = "unsynced_local";

/// Stands for an ETag that the journal does not know. It matches none.
const UNKNOWN_ETAG: &str = "(unknown)";

/// Whether the server has in `url`, at the version `etag`, what `local` holds.
/// It reads up to the first difference and writes nothing.
fn same_on_server(
    http: &HttpClient,
    url: &str,
    etag: &str,
    local: &Path,
    cancel: &CancelToken,
) -> Result<bool> {
    use std::io::{BufRead, BufReader};
    let fetched = http.get_reader_from(url, 0)?;
    if fetched.is_other_version(Some(etag)) {
        return Ok(false);
    }
    let mut a = BufReader::new(std::fs::File::open(local)?);
    let mut b = BufReader::with_capacity(64 * 1024, fetched.reader);
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let (left, right) = (a.fill_buf()?, b.fill_buf()?);
        let n = left.len().min(right.len());
        if left[..n] != right[..n] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(left.len() == right.len());
        }
        a.consume(n);
        b.consume(n);
    }
}

/// The SHA-1 of what the server has in `url`, at the version `etag` or not at
/// all.
fn sha1_on_server(
    http: &HttpClient,
    url: &str,
    etag: &str,
    cancel: &CancelToken,
) -> Result<Option<String>> {
    use sha1::{Digest, Sha1};
    use std::io::Read;
    let mut fetched = http.get_reader_from(url, 0)?;
    if fetched.is_other_version(Some(etag)) {
        return Ok(None);
    }
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let n = fetched
            .reader
            .read(&mut buf)
            .map_err(|e| Error::Transport(e.to_string()))?;
        if n == 0 {
            return Ok(Some(format!("{:x}", hasher.finalize())));
        }
        hasher.update(&buf[..n]);
    }
}

/// Make sure that `copy`, put back under its old name, is seen as an edit. The
/// journal has `size` and `mtime` there, and an edit is told by those (#433).
/// Two seconds, because FAT rounds the date down to an even one.
fn tell_apart(copy: &Path, size: u64, mtime: i64) -> std::io::Result<()> {
    let meta = std::fs::metadata(copy)?;
    if meta.len() == size && mtime_of_meta(&meta) == Some(mtime) {
        std::fs::File::open(copy)?
            .set_modified(meta.modified()? + std::time::Duration::from_secs(2))?;
    }
    Ok(())
}

/// What an upload worker tells the thread that writes the journal.
enum Upload {
    /// About to be sent. It waits for the answer, or for the channel to close.
    Sending(Sent, std::sync::mpsc::Sender<()>),
    Done(String, Option<String>),
}

/// The folders a file did not fit in during this run, with its size. There is
/// no point in sending another new one of that size there, as in the official
/// client (nc-desktop `src/libsync/propagateupload.cpp`, `_folderQuota`). A
/// quota can belong to one folder only, when somebody else shares it.
#[derive(Default)]
struct FullFolders(Mutex<(BTreeMap<String, u64>, u32)>);

impl FullFolders {
    fn lock(&self) -> MutexGuard<'_, (BTreeMap<String, u64>, u32)> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_no_room(&self, rel: &str, size: u64) -> bool {
        let refused = self.lock().0.get(&parent_dir(rel)).copied();
        refused.is_some_and(|refused| size >= refused)
    }

    fn note(&self, rel: &str, size: u64) {
        let mut full = self.lock();
        full.1 += 1;
        let refused = full.0.entry(parent_dir(rel)).or_insert(size);
        *refused = size.min(*refused);
    }

    /// How many files did not fit.
    fn refused(&self) -> u32 {
        self.lock().1
    }
}

struct Endpoints {
    /// WebDAV root of the synced folder, no trailing slash.
    remote_root: String,
    /// Upload staging root (Nextcloud chunked v2) or space root (OpenCloud TUS).
    upload_root: String,
    /// WebDAV root of the OpenCloud space, or of the user's files on Nextcloud.
    space_root: String,
}

impl Engine {
    pub fn new(cfg: EngineConfig) -> Self {
        Self { cfg }
    }

    pub fn run(&self, sink: &dyn ProgressSink, cancel: &CancelToken) -> Result<SyncSummary> {
        let done = self.run_once(sink, cancel);
        // The check on opening the journal missed the damage and would miss it
        // again, so every run until the next full check would fail (#467).
        if !self.cfg.dry_run && done.as_ref().is_err_and(Error::is_damaged_journal) {
            if let Err(e) = StateDb::repair(&self.cfg.db_path()) {
                eprintln!("{e}");
            }
        }
        done
    }

    fn run_once(&self, sink: &dyn ProgressSink, cancel: &CancelToken) -> Result<SyncSummary> {
        let http = HttpClient::new(&HttpOptions {
            base_url: self.cfg.base_url.clone(),
            username: self.cfg.username.clone(),
            password: self.cfg.password.clone(),
            trust_invalid_certificates: self.cfg.trust_invalid_certificates,
            proxy: self.cfg.proxy.clone(),
            timeout: self.cfg.timeout,
        })?;
        let (mut user, mut said) = self.user(&http)?;
        let mut endpoints = self.endpoints(&http, user.as_deref())?;
        let mut probed = None;
        if said == Said::Recently {
            // To anybody else this folder has no ETag, so the server is asked
            // again before anything is created or planned.
            probed = Some(self.root_etag(&http, &endpoints)?);
            if probed == Some(None) {
                (user, said) = self.ask_user(&http, user)?;
                endpoints = self.endpoints(&http, user.as_deref())?;
                if said == Said::Not {
                    probed = None;
                }
            }
        }
        std::fs::create_dir_all(&self.cfg.local_root)?;
        let root_failure = if self.cfg.dry_run {
            None
        } else {
            self.ensure_remote_root(&http, &endpoints)?
        };

        let identity = journal_identity(&self.cfg, &endpoints);
        let db = StateDb::open_for(&self.cfg.db_path(), &identity, self.cfg.dry_run)?;
        if let (Some(user), false) = (&user, self.cfg.dry_run) {
            db.adopt_user(user)?;
        }
        let mut db_entries = db.load_all()?;
        // Until a run has reconciled everything after a rebuild, a missing row
        // may be the one that said which side changed. So nothing is dropped
        // for being older, and a folder is not deleted whole on the server:
        // its ETag would say whether it holds something not listed here (#467).
        let recovering = db.recovering()?;
        let conflict_policy = if recovering {
            for entry in &mut db_entries {
                if entry.is_dir && entry.etag.is_empty() {
                    entry.etag = UNKNOWN_ETAG.to_string();
                }
            }
            ConflictPolicy::KeepBoth
        } else {
            self.cfg.conflict_policy
        };

        sink.event(Progress::new("checking", "/"));
        // Fast path: when the sync root ETag did not move, the server tree is
        // the same one the journal already describes, so the full PROPFIND walk
        // can be skipped. Both Nextcloud and OpenCloud bump the root ETag when
        // any descendant changes, so this still sees nested edits.
        let root_etag = match probed {
            Some(etag) => etag,
            None => self.root_etag(&http, &endpoints)?,
        };
        // Nextcloud shows the folder of another user as an empty one without
        // an ETag. Unless the server said who this is, that is not a listing.
        if self.cfg.provider == Provider::Nextcloud
            && said == Said::Not
            && root_etag.is_none()
            && !db_entries.is_empty()
        {
            return Err(unknown_user());
        }
        // The server may pass an upload on to the folders above it only later,
        // or not at all if it takes the file back: look at each one (#383).
        let unconfirmed = db.unconfirmed_uploads()?;
        let sent = db.sent()?;
        let mut unsure: HashSet<String> = HashSet::new();
        for rel in unconfirmed.iter().chain(sent.iter().map(|s| &s.path)) {
            let mut dir = parent_dir(rel);
            while !dir.is_empty() {
                let above = parent_dir(&dir);
                unsure.insert(dir);
                dir = above;
            }
        }
        // Versions before this one stored folders holding a name they could not
        // use as seen. Until one run has listed everything, no stored ETag
        // stands in for a listing. The rows are left as they are, because their
        // ETags still guard the recursive deletes (#412).
        let walk_all = db.get_meta(FULL_WALK)?.as_deref() != Some(FULL_WALK_DONE);
        let reusable = unconfirmed.is_empty()
            && sent.is_empty()
            && !walk_all
            && !db_entries.is_empty()
            && root_etag.is_some()
            && db.get_meta("root_etag")? == root_etag;
        let (remote, complete, unlisted, server_failure, rejected) = if reusable {
            log::info!("root etag unchanged, reusing the journal instead of walking the tree");
            let entries = db_entries
                .iter()
                .map(|e| RemoteEntry {
                    path: e.path.clone(),
                    is_dir: e.is_dir,
                    size: e.size,
                    etag: e.etag.clone(),
                    fileid: e.fileid.clone(),
                    mtime: Some(e.mtime),
                    checksum: None,
                    processing: false,
                })
                .collect();
            (entries, true, Vec::new(), None, Vec::new())
        } else {
            let cached: &[DbEntry] = if walk_all { &[] } else { &db_entries };
            self.discover_remote(&http, &endpoints, cached, &unsure, sink, cancel)?
        };
        // Drop everything the engine is configured to ignore before planning.
        // The local scan already skips these, so keeping them in the remote set
        // would turn every ignored entry into a server-side deletion (#271).
        let mut remote: Vec<RemoteEntry> = remote
            .into_iter()
            .filter(|entry| !crate::local::ignored(&entry.path, entry.is_dir, &self.cfg))
            .collect();
        let scan = scan_all(&self.cfg.local_root, &self.cfg)?;
        let (local, unsynced) = (scan.entries, scan.unsynced);
        self.recognize_sent(
            &db,
            (&http, &endpoints),
            sent,
            &mut db_entries,
            &local,
            &mut remote,
            complete,
            cancel,
        )?;
        self.confirm_uploads(
            &db,
            unconfirmed,
            &mut db_entries,
            &local,
            &remote,
            &rejected,
            complete,
        )?;
        let plan = reconcile(&local, &remote, &db_entries, complete, conflict_policy);
        let loc: BTreeMap<&str, &LocalEntry> = local.iter().map(|e| (e.rel.as_str(), e)).collect();
        let rem: BTreeMap<&str, &RemoteEntry> =
            remote.iter().map(|e| (e.path.as_str(), e)).collect();
        let journal: BTreeMap<&str, &DbEntry> =
            db_entries.iter().map(|e| (e.path.as_str(), e)).collect();
        // Without a complete listing no rename is planned at all.
        if complete && !self.cfg.dry_run {
            forget_undone_moves(&plan, &db)?;
        }
        let plan = replace_failed_moves(plan, &rem, &db)?;
        // What is here under a name that cannot travel was not deleted (#451).
        let held_before = db.held_by_local_name()?;
        let holds = held_before.update(
            unsynced.iter().flat_map(|entry| &entry.traces),
            &journal,
            |path| !loc.contains_key(path),
        );
        let (plan, held_by_name) = crate::unsynced_local::hold_deletions(plan, &holds);
        let wanted = uploads_of(&plan);
        // Paths created again on the server although the journal still has them.
        let recreated: BTreeSet<String> = plan
            .iter()
            .filter(|a| matches!(a, Action::Upload { .. } | Action::MkdirRemote { .. }))
            .map(|a| a.rel().to_string())
            .filter(|rel| !rem.contains_key(rel.as_str()))
            .collect();
        let held = crate::unsynced::hold_deletions(plan, &rejected, &db_entries);
        let plan = held.plan;
        let unlisted_dirs: Vec<String> = unlisted.iter().map(|(dir, _)| dir.clone()).collect();
        // "Not on the server" is only true where the server was listed. Under a
        // directory that could not be read, a local file with no journal row
        // may well exist remotely, in a newer version (#357).
        let (plan, held_back) = drop_blind_creations(plan, &rem, &unlisted_dirs);
        let plan = self.skip_kept_dirs(plan, &loc, &rem, &db)?;
        let (plan, held_under_deletions) = hold_back_under_deletions(plan);
        for (dir, why) in &unlisted {
            eprintln!("remote listing failed for /{dir}, nothing new is uploaded there: {why}");
        }
        if held_back > 0 {
            eprintln!("{held_back} uploads held back until their directory can be listed");
        }
        // A transfer that already failed three runs in a row with the same
        // signature is left alone for a while. Without this, one unreadable
        // file burns a slot and a retry budget on every single run
        // (nc-desktop src/libsync/syncengine.cpp, checkErrorBlacklisting).
        let allowed = uploads_of(&plan);
        let (plan, blacklisted) = filter_blacklisted(plan, &loc, &rem, &db);
        if blacklisted > 0 {
            eprintln!("{blacklisted} files skipped for now after repeated failures");
        }
        // A deletion waits while the file may still have to arrive under a new
        // name. An upload that is skipped after repeated failures only holds
        // back the very same file (same inode): one that merely looks like it
        // must not keep a real deletion waiting for good. A conflict frees the
        // new name here, and the next run sends the file under another one.
        let sending = uploads_of(&plan);
        let conflicts: Vec<String> = plan
            .iter()
            .filter(|a| matches!(a, Action::Conflict { .. }))
            .map(|a| a.rel().to_string())
            .collect();
        let under_conflict = old_names(&plan, conflicts.iter(), false, &loc, &journal);
        let mut waiting = old_names(&plan, wanted.difference(&allowed), false, &loc, &journal);
        waiting.extend(old_names(
            &plan,
            allowed.difference(&sending),
            true,
            &loc,
            &journal,
        ));
        waiting.extend(under_conflict.iter().cloned());
        let plan: Vec<Action> = plan
            .into_iter()
            .filter(|a| !matches!(a, Action::DeleteRemote { rel } if waiting.contains(rel)))
            .collect();
        // OpenCloud gives no content while it processes a file, so what needs
        // it is left for a later run. It is no error, and asking for that run
        // at once would repeat it for as long as the processing lasts (#383).
        let planned = plan.len();
        let plan: Vec<Action> = plan
            .into_iter()
            .filter(|a| {
                !(matches!(a, Action::Download { .. } | Action::Conflict { .. })
                    && rem.get(a.rel()).is_some_and(|r| r.processing))
            })
            .collect();
        let in_processing = planned - plan.len();
        if in_processing > 0 {
            eprintln!("{in_processing} files left for later, the server is still processing them");
        }

        let total_actions = plan.iter().filter(|a| a.is_write()).count();
        let allowed_to_delete =
            self.guard_deletes(&plan, &local, held_by_name.len(), &remote, &db_entries, &db);
        // Before anything is done, however the run ends.
        if !self.cfg.dry_run {
            if allowed_to_delete.is_ok() {
                db.hold_by_local_name(&holds)?;
            } else {
                db.hold_by_local_name(&holds.clone().keeping(&held_before))?;
            }
        }
        allowed_to_delete?;

        let mut summary = SyncSummary {
            actions: plan.len(),
            // A run that leaves files behind must not look clean.
            errors: (unlisted.len() + blacklisted) as u32,
            // Only when it mattered: a listed root was there after all.
            server_failure: root_failure.filter(|_| !complete).or(server_failure),
            not_synced: rejected
                .iter()
                .filter(|r| !r.ignored)
                .map(|r| r.path.clone())
                .collect(),
            deletions_held_by: held.held_by,
            unlisted: unlisted.clone(),
            ..Default::default()
        };

        if self.cfg.dry_run {
            for action in &plan {
                if action.is_write() {
                    summary.processed_dry(action, sink);
                }
            }
            summary.exit = if plan.iter().any(|a| matches!(a, Action::Conflict { .. })) {
                ExitState::Conflict
            } else {
                ExitState::Success
            };
            return Ok(summary);
        }

        // The folders above what this run does not mirror are forgotten now,
        // before anything can end it early, and are never stored as seen.
        let mut unsettled: BTreeSet<String> = BTreeSet::new();
        for path in rejected.iter().map(|r| &r.path).chain(&held.kept) {
            add_ancestors(&mut unsettled, path);
        }
        for dir in &unlisted_dirs {
            add_ancestors(&mut unsettled, dir);
            unsettled.insert(dir.clone());
        }
        forget_etags(&db, &unsettled)?;
        if walk_all {
            // What is below a folder that could not be listed was not looked at
            // either, so its stored ETags cannot be trusted.
            for entry in db_entries.iter().filter(|e| e.is_dir) {
                let path = &entry.path;
                if unlisted_dirs
                    .iter()
                    .any(|dir| crate::unsynced::within(path, dir))
                {
                    db.set_etag(path, "")?;
                }
            }
            db.set_meta(FULL_WALK, FULL_WALK_DONE)?;
        }

        // A row that is gone on both sides must not outlive this run: the next
        // one may rebuild an unchanged subtree from the journal, and a stale
        // row would come back as a remote file the user "deleted" (#355).
        // Nor may the row of a path that has to be created again: if that
        // fails, the next run would read it as deleted on the server.
        if complete {
            for entry in &db_entries {
                let path = entry.path.as_str();
                if !rem.contains_key(path) && (!loc.contains_key(path) || recreated.contains(path))
                {
                    db.remove(path)?;
                }
            }
        }
        if recovering && complete {
            // A folder that is gone here and stays there comes back. With its
            // row, the next run would know its ETag and delete it whole.
            let deleted: HashSet<&str> = plan
                .iter()
                .filter(|a| matches!(a, Action::DeleteRemote { .. }))
                .map(Action::rel)
                .collect();
            for entry in db_entries.iter().filter(|e| e.is_dir) {
                let path = entry.path.as_str();
                if rem.contains_key(path) && !loc.contains_key(path) && !deleted.contains(path) {
                    db.remove(path)?;
                }
            }
        }

        let mut processed = 0u32;
        // Directories whose remote content this run changed.
        let mut refresh: BTreeSet<String> = BTreeSet::new();
        let mut uploaded: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut download_jobs: Vec<&Action> = Vec::new();
        let mut upload_jobs: Vec<&Action> = Vec::new();
        let mut remote_deletions: Vec<&Action> = Vec::new();
        let mut moved: BTreeSet<&str> = BTreeSet::new();
        let mut deletions = LocalDeletions::default();
        // A download skipped its target because the file changed here during
        // the run: the next run resolves it as a conflict.
        let local_changed = std::sync::atomic::AtomicBool::new(false);

        for action in &plan {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if !action.is_write() {
                self.record(&db, action, &loc, &rem)?;
                continue;
            }
            if matches!(action, Action::Download { .. }) {
                // Downloads are independent of each other and dominate the
                // runtime of a cold pass, so they run later in a pool (issue
                // #268).
                download_jobs.push(action);
                continue;
            }
            if matches!(action, Action::Upload { .. }) {
                // Uploads are independent too, and the first pass of a new
                // server is dominated by them (issue #268).
                upload_jobs.push(action);
                continue;
            }
            if matches!(action, Action::DeleteRemote { .. }) {
                // Only once the transfers are over: the file may be on its way
                // there under a new name (#421).
                remote_deletions.push(action);
                continue;
            }
            processed += 1;
            match self.apply(
                &http,
                &endpoints,
                action,
                &loc,
                &rem,
                &mut summary.conflicts,
                &db,
                sink,
                processed,
                cancel,
                &mut refresh,
                &mut deletions,
            ) {
                Ok(()) => match action {
                    Action::MkdirRemote { rel } => {
                        refresh.insert(rel.clone());
                    }
                    Action::Download { .. } => summary.downloaded += 1,
                    Action::Upload { .. } => summary.uploaded += 1,
                    Action::MoveRemote { from, .. } => {
                        moved.insert(from.as_str());
                    }
                    _ => {}
                },
                Err(Error::Auth(m)) => return Err(Error::Auth(m)),
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(e) if e.is_damaged_journal() => return Err(e),
                Err(e) => {
                    eprintln!("{} failed: {e}", action.rel());
                    summary.errors += 1;
                    summary.over_quota += u32::from(e.is_over_quota());
                    summary.note_server_failure(e.server_failure(matches!(
                        action,
                        Action::MkdirRemote { .. } | Action::MoveRemote { .. }
                    )));
                    // The source of a failed move is still on disk too.
                    match action {
                        Action::DeleteLocal { rel } | Action::MoveLocal { from: rel, .. } => {
                            deletions.failed.insert(rel.clone());
                        }
                        Action::MoveRemote { from, to } => {
                            let etag = rem.get(from.as_str()).map_or("", |r| r.etag.as_str());
                            let (refused, failed) = move_signatures(to, etag);
                            let signature = if move_refused(&e) { refused } else { failed };
                            // A lock goes away by itself, and the file keeps
                            // its identity if the rename waits for it.
                            if !matches!(e, Error::Http { status: 423, .. }) {
                                let _ = db.record_failure(from, &signature, &e.to_string());
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
            }
        }
        summary.deleted_local = deletions.removed;

        if !download_jobs.is_empty() {
            let workers = std::env::var("NATIVE_DOWNLOAD_WORKERS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(4usize)
                .clamp(1, 16)
                .min(download_jobs.len());
            let next = std::sync::atomic::AtomicUsize::new(0);
            let done = std::sync::atomic::AtomicU32::new(0);
            let failures = std::sync::Mutex::new(Vec::<String>::new());
            let ok_paths =
                std::sync::Mutex::new(Vec::<(String, crate::transfer::DownloadedMeta)>::new());
            let failed_paths = std::sync::Mutex::new(Vec::new());
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| loop {
                        if cancel.is_cancelled() {
                            break;
                        }
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let Some(action) = download_jobs.get(index) else {
                            break;
                        };
                        match self.run_download(&http, &endpoints, action, &loc, &rem, sink, cancel)
                        {
                            Ok(meta) => {
                                done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                if let Ok(mut paths) = ok_paths.lock() {
                                    paths.push((action.rel().to_string(), meta));
                                }
                            }
                            Err(Error::Auth(m)) => {
                                if let Ok(mut failures) = failures.lock() {
                                    failures.push(format!("auth:{m}"));
                                }
                                break;
                            }
                            Err(Error::Cancelled) => break,
                            // The file changed here while it was downloaded:
                            // it is kept for the next run, which plans it as a
                            // conflict. Nothing failed and nothing is skipped.
                            Err(Error::LocalChanged(_)) => {
                                local_changed.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            Err(e) => {
                                eprintln!("{} failed: {e}", action.rel());
                                if let Ok(mut paths) = failed_paths.lock() {
                                    paths.push((
                                        action.rel().to_string(),
                                        failure_signature(&e, action, &loc, &rem),
                                        e.to_string(),
                                        e.server_failure(false),
                                    ));
                                }
                                if let Ok(mut failures) = failures.lock() {
                                    failures.push(e.to_string());
                                }
                            }
                        }
                    });
                }
            });
            summary.downloaded += done.load(std::sync::atomic::Ordering::SeqCst);
            if let Ok(paths) = ok_paths.into_inner() {
                for (path, meta) in paths {
                    if let Some(entry) = rem.get(path.as_str()) {
                        self.record_download(&db, entry, &meta)?;
                    }
                    let _ = db.clear_failure(&path);
                }
            }
            if let Ok(entries) = failed_paths.into_inner() {
                for (path, signature, error, server_failure) in entries {
                    summary.note_server_failure(server_failure);
                    if !signature.is_empty() {
                        let _ = db.record_failure(&path, &signature, &error);
                    }
                }
            }
            if let Ok(failures) = failures.into_inner() {
                summary.errors += failures.len() as u32;
                if let Some(message) = failures
                    .iter()
                    .find_map(|f| f.strip_prefix("auth:").map(str::to_string))
                {
                    return Err(Error::Auth(message));
                }
            }
        }

        if !upload_jobs.is_empty() {
            let workers = std::env::var("NATIVE_UPLOAD_WORKERS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(4usize)
                .clamp(1, 8)
                .min(upload_jobs.len());
            let next = std::sync::atomic::AtomicUsize::new(0);
            let done = std::sync::atomic::AtomicU32::new(0);
            let failures = std::sync::Mutex::new(Vec::<String>::new());
            let dirs = std::sync::Mutex::new(BTreeSet::<String>::new());
            let full = FullFolders::default();
            let failed_paths = std::sync::Mutex::new(Vec::new());
            let (finished, arrivals) = std::sync::mpsc::channel::<Upload>();
            let mut journaled = Ok(());
            std::thread::scope(|scope| {
                let (http, endpoints, loc, rem) = (&http, &endpoints, &loc, &rem);
                let (upload_jobs, next, done) = (&upload_jobs, &next, &done);
                let (failures, dirs, failed_paths) = (&failures, &dirs, &failed_paths);
                let full = &full;
                for finished in vec![finished; workers] {
                    scope.spawn(move || loop {
                        if cancel.is_cancelled() {
                            break;
                        }
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let Some(action) = upload_jobs.get(index) else {
                            break;
                        };
                        // Nothing is sent until it is noted. The note is
                        // dropped if the journal fails, and that ends the run.
                        let sending = |sent: Sent| {
                            let (noted, wait) = std::sync::mpsc::channel();
                            let _ = finished.send(Upload::Sending(sent, noted));
                            wait.recv().map_err(|_| Error::Cancelled)
                        };
                        let size = loc.get(action.rel()).map_or(0, |l| l.size);
                        let is_new = !rem.contains_key(action.rel());
                        let sent = if is_new && full.has_no_room(action.rel(), size) {
                            Err(Error::Http {
                                status: 507,
                                url: self.url(endpoints, action.rel()),
                                body: "not sent, its folder is full".into(),
                            })
                        } else {
                            self.run_upload(
                                http, endpoints, action, loc, rem, sink, cancel, &sending,
                            )
                        };
                        match sent {
                            Ok((dir, etag)) => {
                                done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                let _ = finished.send(Upload::Done(action.rel().to_string(), etag));
                                if let Ok(mut dirs) = dirs.lock() {
                                    dirs.insert(dir);
                                }
                            }
                            Err(Error::Auth(m)) => {
                                if let Ok(mut failures) = failures.lock() {
                                    failures.push(format!("auth:{m}"));
                                }
                                break;
                            }
                            Err(Error::Cancelled) => break,
                            Err(e) => {
                                eprintln!("{} failed: {e}", action.rel());
                                if e.is_over_quota() {
                                    full.note(action.rel(), size);
                                }
                                if let Ok(mut paths) = failed_paths.lock() {
                                    paths.push((
                                        action.rel().to_string(),
                                        failure_signature(&e, action, loc, rem),
                                        e.to_string(),
                                        e.server_failure(true),
                                    ));
                                }
                                if let Ok(mut failures) = failures.lock() {
                                    failures.push(e.to_string());
                                }
                            }
                        }
                    });
                }
                // Written down one by one: whatever ends the run, the next one
                // must not take them for changes of someone else (#382).
                for upload in arrivals {
                    let (path, etag) = match upload {
                        Upload::Sending(sent, noted) => {
                            if journaled.is_ok() {
                                journaled = db.note_sent(&sent);
                            }
                            if journaled.is_ok() {
                                let _ = noted.send(());
                            }
                            continue;
                        }
                        Upload::Done(path, etag) => (path, etag),
                    };
                    if journaled.is_ok() {
                        journaled = self.journal_upload(&db, &path, etag.as_deref(), loc, rem);
                    }
                    let _ = db.clear_failure(&path);
                    uploaded.insert(path, etag);
                }
            });
            journaled?;
            summary.uploaded += done.load(std::sync::atomic::Ordering::SeqCst);
            summary.over_quota += full.refused();
            if let Ok(entries) = failed_paths.into_inner() {
                for (path, signature, error, server_failure) in entries {
                    summary.note_server_failure(server_failure);
                    if !signature.is_empty() {
                        let _ = db.record_failure(&path, &signature, &error);
                    }
                }
            }
            if let Ok(dirs) = dirs.into_inner() {
                refresh.extend(dirs);
            }
            if let Ok(failures) = failures.into_inner() {
                summary.errors += failures.len() as u32;
                if let Some(message) = failures
                    .iter()
                    .find_map(|f| f.strip_prefix("auth:").map(str::to_string))
                {
                    return Err(Error::Auth(message));
                }
            }
        }

        // A row whose file should be gone must not be taken for a file the
        // server still has: the next run has to list down to it again.
        for path in &deletions.failed {
            add_ancestors(&mut unsettled, path);
        }
        forget_etags(&db, &unsettled)?;

        let mut left_remote = !under_conflict.is_empty();
        if !remote_deletions.is_empty() {
            let unsent = sending.iter().filter(|rel| !uploaded.contains_key(*rel));
            let waiting = old_names(&plan, unsent, false, &loc, &journal);
            let leaving: HashSet<&str> = remote_deletions
                .iter()
                .map(|a| a.rel())
                .filter(|rel| !waiting.contains(*rel))
                .collect();
            // Time has gone by since the listing. A folder is always looked
            // at, because the listing leaves out what is not synchronized.
            let recheck = plan.iter().any(|a| {
                matches!(
                    a,
                    Action::Download { .. }
                        | Action::Upload { .. }
                        | Action::Conflict { .. }
                        | Action::MoveRemote { .. }
                )
            });
            // Folders that went away, with everything below them. All are kept:
            // `docs-old` sorts between `docs` and what `docs` holds.
            let mut gone: HashSet<&str> = HashSet::new();
            // Folders found to hold something that stays.
            let mut staying: HashSet<String> = HashSet::new();
            for action in remote_deletions {
                let rel = action.rel();
                if staying.contains(rel) {
                    continue;
                }
                if !leaving.contains(rel) {
                    eprintln!("{rel}: not deleted yet, its new name is not on the server");
                    continue;
                }
                let below = format!("{rel}/");
                let keeps_something = rem
                    .range(below.as_str()..)
                    .take_while(|(path, _)| path.starts_with(&below))
                    .any(|(path, _)| !leaving.contains(path) && !moved.contains(path));
                if keeps_something {
                    continue;
                }
                let went_with_its_folder = rel
                    .match_indices('/')
                    .any(|(end, _)| gone.contains(&rel[..end]));
                let is_dir = rem.get(rel).is_some_and(|r| r.is_dir);
                let result = if cancel.is_cancelled() {
                    Err(Error::Cancelled)
                } else if went_with_its_folder {
                    db.remove(rel).map(|()| None)
                } else if recheck || is_dir {
                    self.reason_to_keep(&http, &endpoints, rel, &rem, &leaving, &mut staying, &db)
                } else {
                    Ok(None)
                };
                let result = result.and_then(|reason| {
                    if reason.is_none() && !went_with_its_folder {
                        processed += 1;
                        self.apply(
                            &http,
                            &endpoints,
                            action,
                            &loc,
                            &rem,
                            &mut summary.conflicts,
                            &db,
                            sink,
                            processed,
                            cancel,
                            &mut refresh,
                            &mut deletions,
                        )?;
                    }
                    Ok(reason)
                });
                match result {
                    Ok(None) => {
                        summary.deleted_remote += 1;
                        let _ = db.clear_failure(rel);
                        if !went_with_its_folder && is_dir {
                            gone.insert(rel);
                        }
                    }
                    Ok(Some(Kept { why, signature })) => {
                        // Once: what stays for the same reason as before needs
                        // no other run, or there would be no end to them.
                        if matches!(db.failure(rel, &signature), Ok(None)) {
                            eprintln!("{rel}: not deleted on the server, {why}");
                            let _ = db.record_failure(rel, &signature, &why);
                            left_remote = true;
                        }
                    }
                    Err(e)
                        if matches!(e, Error::Auth(_) | Error::Cancelled)
                            || e.is_damaged_journal() =>
                    {
                        return Err(e);
                    }
                    Err(e) => {
                        eprintln!("{rel} failed: {e}");
                        summary.errors += 1;
                        // The check before it counts too: the deletion is not done.
                        summary.note_server_failure(e.server_failure(true));
                    }
                }
            }
        }

        self.settle_directories(
            &http,
            &endpoints,
            &db,
            &Outcome {
                local: &loc,
                remote: &rem,
                complete,
                root_etag: root_etag.as_deref(),
                changed: &refresh,
                uploaded: &uploaded,
                unsettled: &unsettled,
            },
        )?;
        // Not after a new failure: a deletion that cannot be applied would ask
        // for a run again and again. Skipped files do not repeat anything.
        summary.another_sync_needed = (held_under_deletions
            || deletions.left_to_upload
            || left_remote
            || local_changed.load(std::sync::atomic::Ordering::SeqCst))
            && summary.errors == blacklisted as u32;
        summary.exit = if summary.errors > 0 {
            ExitState::Failed
        } else if summary.conflicts > 0 {
            ExitState::Conflict
        } else {
            ExitState::Success
        };
        let told = db.get_meta(TOLD_UNSYNCED)?.unwrap_or_default();
        let news = crate::unsynced_local::news(&unsynced, &holds, &held_by_name, &told);
        for name in &news.names {
            eprintln!("{name}: not synchronized, its name cannot be used on the server");
        }
        for name in &news.holding {
            eprintln!("{name}: a deletion waits on the server until it is renamed or gone");
        }
        // Without a complete listing no deletion is planned, so none is held, and
        // what was told about them still stands.
        let fresh = !news.names.is_empty() || !news.holding.is_empty();
        if complete || fresh {
            let now_told = if complete {
                news.told
            } else {
                format!("{told} {}", news.told)
            };
            if now_told != told {
                db.set_meta(TOLD_UNSYNCED, &now_told)?;
            }
        }
        summary.not_synced_local = news.names;
        summary.deletions_held_by.extend(news.holding);
        db.set_meta("last_sync", &crate::http::now_epoch().to_string())?;
        // Without the mark only a warning is lost.
        if let Err(e) = StateDb::mark_synced(&self.cfg.db_path(), &identity) {
            eprintln!("the folder could not be marked as synchronized: {e}");
        }
        let reconciled =
            complete && summary.errors == 0 && !summary.another_sync_needed && in_processing == 0;
        summary.journal_rebuilt = db.take_rebuilt(reconciled)?;
        let _ = total_actions;
        Ok(summary)
    }

    /// The old name of a file that the server only renamed is not a loss, so it
    /// does not count. Otherwise replacing a synchronized folder with another
    /// one would be refused on every run. The same holds for a local rename
    /// (#418): its `DeleteRemote` matches an `Upload` of the same size and date.
    /// Paths approved by the app for this one run are excused too.
    fn guard_deletes(
        &self,
        plan: &[Action],
        local: &[LocalEntry],
        held_by_name: usize,
        remote: &[RemoteEntry],
        db_entries: &[DbEntry],
        db: &StateDb,
    ) -> Result<()> {
        let renamed = deletes_of_renamed_files(plan, local, remote, db_entries);
        let locally_renamed = deletes_of_locally_renamed_files(plan, local, db_entries);
        let approved: HashSet<&str> = self
            .cfg
            .delete_guard
            .approved_paths
            .iter()
            .map(String::as_str)
            .collect();
        let counted: Vec<Action> = plan
            .iter()
            .filter(|a| {
                let rel = a.rel();
                !(a.is_delete()
                    && (renamed.contains(rel)
                        || locally_renamed.contains(rel)
                        || approved.contains(rel)))
            })
            .cloned()
            .collect();
        // What is still here under another name is part of the tree. Other files
        // that are left out are not, or they would make a loss look smaller.
        let tracked = local.len() + held_by_name;
        check_delete_guard(&self.cfg.delete_guard, &counted, tracked, db.count()?)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_download(
        &self,
        http: &HttpClient,
        ep: &Endpoints,
        action: &Action,
        loc: &BTreeMap<&str, &LocalEntry>,
        rem: &BTreeMap<&str, &RemoteEntry>,
        sink: &dyn ProgressSink,
        cancel: &CancelToken,
    ) -> Result<crate::transfer::DownloadedMeta> {
        let Action::Download {
            rel,
            etag,
            mtime,
            checksum,
            ..
        } = action
        else {
            return Err(Error::Config("not a download action".into()));
        };
        sink.event(Progress {
            action: "download".to_string(),
            path: rel.clone(),
            processed: 0,
            bytes_done: 0,
            bytes_total: 0,
        });
        let url = self.url(ep, rel);
        let dest = self.local_path(rel);
        let total = rem.get(rel.as_str()).map(|r| r.size).unwrap_or(0);
        let scanned = loc.get(rel.as_str()).map(|e| (e.size, e.mtime));
        crate::transfer::download(
            http,
            &url,
            &dest,
            Some(etag),
            checksum.as_deref(),
            *mtime,
            total,
            self.cfg.max_retries,
            cancel,
            sink,
            rel,
            self.cfg.multipart_threshold,
            self.cfg.multipart_streams,
            scanned,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_upload(
        &self,
        http: &HttpClient,
        ep: &Endpoints,
        action: &Action,
        loc: &BTreeMap<&str, &LocalEntry>,
        rem: &BTreeMap<&str, &RemoteEntry>,
        sink: &dyn ProgressSink,
        cancel: &CancelToken,
        sending: &dyn Fn(Sent) -> Result<()>,
    ) -> Result<(String, Option<String>)> {
        let Action::Upload { rel } = action else {
            return Err(Error::Config("not an upload action".into()));
        };
        sink.event(Progress {
            action: "upload".to_string(),
            path: rel.clone(),
            processed: 0,
            bytes_done: 0,
            bytes_total: 0,
        });
        let Some(entry) = loc.get(rel.as_str()) else {
            return Err(Error::Config(format!("missing local {rel}")));
        };
        let url = self.url(ep, rel);
        let path = self.local_path(rel);
        let etag = crate::transfer::upload(
            http,
            &path,
            &url,
            self.cfg.provider,
            &ep.upload_root,
            &ep.space_root,
            entry.mtime,
            rem.get(rel.as_str()).map(|r| r.etag.as_str()),
            self.cfg.chunk_threshold,
            self.cfg.max_retries,
            cancel,
            sink,
            rel,
            &|sha1| sending(sent_version(entry, sha1)),
        )?;
        Ok((parent_dir(rel), etag))
    }

    #[allow(clippy::too_many_arguments)]
    fn apply(
        &self,
        http: &HttpClient,
        ep: &Endpoints,
        action: &Action,
        loc: &BTreeMap<&str, &LocalEntry>,
        rem: &BTreeMap<&str, &RemoteEntry>,
        conflicts: &mut u32,
        db: &StateDb,
        sink: &dyn ProgressSink,
        processed: u32,
        cancel: &CancelToken,
        refresh: &mut BTreeSet<String>,
        deletions: &mut LocalDeletions,
    ) -> Result<()> {
        let progress = |action: &str, path: &str| {
            sink.event(Progress {
                action: action.to_string(),
                path: path.to_string(),
                processed,
                bytes_done: 0,
                bytes_total: 0,
            });
        };
        match action {
            Action::RecordOnly { .. } => self.record(db, action, loc, rem),
            Action::MkdirLocal { rel } => {
                progress("mkdir", rel);
                let path = self.local_path(rel);
                if std::fs::symlink_metadata(&path).is_err() {
                    // Deleting it again later is worth a new explanation.
                    db.clear_failure(rel)?;
                }
                std::fs::create_dir_all(path)?;
                self.record(db, action, loc, rem)
            }
            Action::MkdirRemote { rel } => {
                progress("mkdir", rel);
                // Journaling a directory the server refused to create would
                // make the next run delete the local one (#355).
                http.mkcol(&self.url(ep, rel))?;
                self.record(db, action, loc, rem)?;
                refresh.insert(parent_dir(rel));
                Ok(())
            }
            Action::Download {
                rel,
                etag,
                mtime,
                checksum,
                ..
            } => {
                progress("download", rel);
                let url = self.url(ep, rel);
                let dest = self.local_path(rel);
                let total = rem.get(rel.as_str()).map(|r| r.size).unwrap_or(0);
                let scanned = loc.get(rel.as_str()).map(|e| (e.size, e.mtime));
                let meta = crate::transfer::download(
                    http,
                    &url,
                    &dest,
                    Some(etag),
                    checksum.as_deref(),
                    *mtime,
                    total,
                    self.cfg.max_retries,
                    cancel,
                    sink,
                    rel,
                    self.cfg.multipart_threshold,
                    self.cfg.multipart_streams,
                    scanned,
                    None,
                )?;
                match rem.get(rel.as_str()) {
                    Some(entry) => self.record_download(db, entry, &meta),
                    None => Ok(()),
                }
            }
            Action::Upload { rel } => {
                progress("upload", rel);
                let Some(entry) = loc.get(rel.as_str()) else {
                    return Err(Error::Config(format!("missing local {rel}")));
                };
                let url = self.url(ep, rel);
                let path = self.local_path(rel);
                crate::transfer::upload(
                    http,
                    &path,
                    &url,
                    self.cfg.provider,
                    &ep.upload_root,
                    &ep.space_root,
                    entry.mtime,
                    rem.get(rel.as_str()).map(|r| r.etag.as_str()),
                    self.cfg.chunk_threshold,
                    self.cfg.max_retries,
                    cancel,
                    sink,
                    rel,
                    &|sha1| db.note_sent(&sent_version(entry, sha1)),
                )?;
                {
                    refresh.insert(parent_dir(rel));
                    Ok(())
                }
            }
            Action::DeleteRemote { rel } => {
                progress("delete", rel);
                http.delete(&self.url(ep, rel))?;
                db.remove(rel)?;
                refresh.insert(parent_dir(rel));
                Ok(())
            }
            Action::DeleteLocal { rel } => {
                if self.delete_local(db, rel, loc, deletions)? {
                    progress("delete", rel);
                    deletions.removed += 1;
                }
                Ok(())
            }
            Action::MoveLocal { from, to } => {
                let src = self.local_path(from);
                let dst = self.local_path(to);
                if let Some(parent) = dst.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut set_aside = None;
                if src.exists() {
                    set_aside = crate::rename::move_file(&src, &dst)?;
                }
                db.rename(from, to)?;
                if let Some(copy) = set_aside {
                    progress("conflict", to);
                    *conflicts += 1;
                    if let Some(entry) = db.entry(to)? {
                        tell_apart(&copy, entry.size, entry.mtime)?;
                    }
                }
                Ok(())
            }
            Action::MoveRemote { from, to } => {
                progress("move", to);
                self.move_remote(http, ep, from, to, rem, db)?;
                refresh.insert(parent_dir(from));
                refresh.insert(parent_dir(to));
                Ok(())
            }
            Action::Conflict { rel } => {
                let path = self.local_path(rel);
                // The dates may differ and the content not: an upload of this
                // computer that was never written down, or a lost row (#382,
                // #467). Nothing is set aside before knowing.
                if let (Some(l), Some(r)) = (loc.get(rel.as_str()), rem.get(rel.as_str())) {
                    if !l.is_dir
                        && !r.is_dir
                        && l.size == r.size
                        && same_on_server(http, &self.url(ep, rel), &r.etag, &path, cancel)?
                    {
                        db.clear_failure(rel)?;
                        return self.record(db, action, loc, rem);
                    }
                }
                progress("conflict", rel);
                let remote_is_dir = rem.get(rel.as_str()).map(|r| r.is_dir).unwrap_or(false);
                // A conflict on a directory is a planner artefact (a type
                // change or a stale journal), never user content. Renaming it
                // moves the whole tree aside and the next run then deletes the
                // remote collection. Files can be renamed, trees cannot.
                if !conflict_may_rename(&path) {
                    log::warn!("conflict on a directory left untouched: {rel}");
                    *conflicts += 1;
                    return Ok(());
                }
                let mut set_aside = None;
                if path.exists() {
                    let mut target = path.with_file_name(conflict_name(&path)?);
                    let mut n = 2;
                    while target.exists() {
                        target = path.with_file_name(conflict_name_n(&path, n)?);
                        n += 1;
                    }
                    // From here on the path has no local file. If the download
                    // below fails, a surviving row would read as "deleted
                    // locally" and take the server copy with it (#355).
                    db.remove(rel)?;
                    // Putting the copy back asks for it to be sent again.
                    db.clear_failure(rel)?;
                    std::fs::rename(&path, &target)?;
                    set_aside = Some(target);
                }
                let (etag, mtime, checksum, total) = rem
                    .get(rel.as_str())
                    .map(|r| (r.etag.clone(), r.mtime, r.checksum.clone(), r.size))
                    .unwrap_or_default();
                let url = self.url(ep, rel);
                let dest = self.local_path(rel);
                if remote_is_dir {
                    // The remote side is a collection: fetching it with GET
                    // would return the server's HTML page, not a file.
                    std::fs::create_dir_all(&dest)?;
                    *conflicts += 1;
                    return Ok(());
                }
                let meta = crate::transfer::download(
                    http,
                    &url,
                    &dest,
                    Some(&etag),
                    checksum.as_deref(),
                    mtime,
                    total,
                    self.cfg.max_retries,
                    cancel,
                    sink,
                    rel,
                    self.cfg.multipart_threshold,
                    self.cfg.multipart_streams,
                    // The path was just vacated above: nothing may have
                    // appeared there since.
                    None,
                    set_aside.as_deref(),
                )?;
                *conflicts += 1;
                if let Some(entry) = rem.get(rel.as_str()) {
                    self.record_download(db, entry, &meta)?;
                }
                if let Some(copy) = set_aside {
                    tell_apart(&copy, meta.size, meta.mtime)?;
                }
                Ok(())
            }
        }
    }

    /// Rename a file on the server and follow it in the journal.
    ///
    /// A failure leaves the journal with the old name, which is what the
    /// server still has, so the next run lists again and decides: another
    /// `MOVE`, or a conflict if somebody took the new name meanwhile. The one
    /// failure that lies is an answer lost after the server did the work, so
    /// the file id is looked for under the new name first.
    fn move_remote(
        &self,
        http: &HttpClient,
        ep: &Endpoints,
        from: &str,
        to: &str,
        rem: &BTreeMap<&str, &RemoteEntry>,
        db: &StateDb,
    ) -> Result<()> {
        let known = rem.get(from);
        let etag = crate::transfer::quoted_etag(known.map(|r| r.etag.as_str()));
        let dst = self.url(ep, to);
        let result = http.move_to(&self.url(ep, from), &dst, etag.as_deref());
        if let Err(Error::Auth(m)) = result {
            return Err(Error::Auth(m));
        }
        let now = http
            .propfind(&dst, "0")
            .ok()
            .and_then(|found| found.into_iter().next());
        if let Err(e) = result {
            let id = known.and_then(|r| r.fileid.as_deref());
            if id.is_none() || now.as_ref().and_then(|r| r.fileid.as_deref()) != id {
                return Err(e);
            }
        }
        db.rename(from, to)?;
        db.clear_failure(from)?;
        // Both servers keep the ETag, but nothing makes them. A new one is only
        // taken while the content looks the same. Otherwise somebody saved
        // another version, and the old ETag makes the next run download it.
        if let (Some(known), Some(now), Some(mut entry)) = (known, now, db.entry(to)?) {
            let same = now.size == known.size
                && known
                    .mtime
                    .is_some_and(|mtime| same_mtime(mtime, now.mtime));
            if same && !now.etag.is_empty() {
                entry.etag = now.etag;
                entry.fileid = now.fileid;
                db.upsert(&entry)?;
            }
        }
        Ok(())
    }

    /// The entry at `rel`, if the local scan would list it: the scan neither
    /// lists nor follows symbolic links, and leaves out what is excluded.
    fn scannable(&self, rel: &str) -> Option<std::fs::Metadata> {
        let mut dir = parent_dir(rel);
        while !dir.is_empty() {
            if std::fs::symlink_metadata(self.local_path(&dir)).is_ok_and(|m| m.is_symlink()) {
                return None;
            }
            dir = parent_dir(&dir);
        }
        let meta = std::fs::symlink_metadata(self.local_path(rel)).ok()?;
        let listed = !meta.is_symlink() && !crate::local::ignored(rel, meta.is_dir(), &self.cfg);
        listed.then_some(meta)
    }

    /// Why `rel` must not go away on the server after all, if anything: it came
    /// back here, or it is no longer the listed version there. A folder may
    /// only hold what goes away too, because the deletion is recursive (#412).
    /// Its ETag is not enough to tell: what is hidden or excluded here is never
    /// listed, and it may have been there all along.
    ///
    /// Whatever stays, or cannot be looked at, keeps every folder above it, so
    /// those go to `staying` and are not walked again. What was found clean is
    /// not remembered: a deletion always follows a walk of its own.
    #[allow(clippy::too_many_arguments)]
    fn reason_to_keep(
        &self,
        http: &HttpClient,
        ep: &Endpoints,
        rel: &str,
        rem: &BTreeMap<&str, &RemoteEntry>,
        leaving: &HashSet<&str>,
        staying: &mut HashSet<String>,
        db: &StateDb,
    ) -> Result<Option<Kept>> {
        if let Some(meta) = self.scannable(rel) {
            use std::os::unix::fs::MetadataExt;
            return Ok(Some(Kept {
                why: "it is here again".into(),
                signature: format!("kept:here:{}:{}:{}", meta.ino(), meta.size(), meta.mtime()),
            }));
        }
        let changed = |path: &str, etag: &str| {
            Some(Kept {
                why: format!("{path} changed there during the sync"),
                signature: format!("kept:changed:{etag}:{path}"),
            })
        };
        let unchanged = |path: &str, etag: &str| {
            !etag.is_empty() && rem.get(path).is_some_and(|known| known.etag == etag)
        };
        let now = match http.propfind(&self.url(ep, rel), "0") {
            Ok(found) => found.into_iter().next(),
            Err(Error::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(now) = now else {
            return Ok(changed(rel, ""));
        };
        if !now.is_dir {
            let same = unchanged(rel, &now.etag);
            return Ok(if same { None } else { changed(rel, &now.etag) });
        }
        let mut stays_up_from = |dir: &str| {
            let mut dir = dir.to_string();
            let mut folders = Vec::new();
            while dir.len() >= rel.len() {
                folders.push(dir.clone());
                dir = parent_dir(&dir);
            }
            staying.extend(folders.iter().cloned());
            folders
        };
        let mut pending = vec![rel.to_string()];
        while let Some(dir) = pending.pop() {
            let listing = match http.propfind(&self.url(ep, &dir), "1") {
                Ok(listing) => listing,
                Err(e) => {
                    stays_up_from(&dir);
                    return Err(e);
                }
            };
            for entry in listing {
                let path = format!("{dir}/{}", entry.path);
                if !accept_remote_entry(&path, entry.is_dir, &self.cfg) {
                    // These folders are still there, so they are not deletions
                    // any more: with their rows, every run would try again.
                    for folder in stays_up_from(&dir) {
                        db.remove(&folder)?;
                    }
                    return Ok(Some(Kept {
                        why: format!("it holds {path}, which is not synchronized"),
                        signature: format!("kept:unsynced:{path}"),
                    }));
                }
                let goes = leaving.contains(path.as_str());
                if goes && entry.is_dir {
                    pending.push(path);
                } else if !goes || !unchanged(&path, &entry.etag) {
                    stays_up_from(&dir);
                    return Ok(changed(&path, &entry.etag));
                }
            }
        }
        Ok(None)
    }

    /// Apply a deletion made on the server. Only what the journal knows and is
    /// still as it was synchronized goes away: whatever else is there never
    /// reached the server, so it stays and loses its journal row, which makes
    /// the next run treat it as new. Returns whether something was deleted.
    fn delete_local(
        &self,
        db: &StateDb,
        rel: &str,
        loc: &BTreeMap<&str, &LocalEntry>,
        deletions: &mut LocalDeletions,
    ) -> Result<bool> {
        let Some(known) = db.entry(rel)? else {
            return Ok(false);
        };
        let path = self.local_path(rel);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                db.remove(rel)?;
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        };
        let removed = if known.is_dir && meta.is_dir() {
            // Never recursive: what is inside was either deleted before this
            // or has to stay. Unfinished downloads are of no use any more.
            crate::transfer::discard_leftovers(&path).and_then(|()| std::fs::remove_dir(&path))
        } else if !known.is_dir
            && meta.is_file()
            && meta.len() == known.size
            && mtime_of_meta(&meta).unwrap_or(0) == known.mtime
        {
            std::fs::remove_file(&path)
        } else {
            eprintln!("{rel}: deleted on the server but changed here, keeping it");
            // Not listed by the local scan means it is never uploaded.
            deletions.left_to_upload |= loc.contains_key(rel);
            db.remove(rel)?;
            return Ok(false);
        };
        match removed {
            Ok(()) => {
                db.remove(rel)?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                db.remove(rel)?;
                Ok(false)
            }
            Err(e) if known.is_dir && e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                // Only there because of a deletion that failed: keep the row,
                // or the folder would be created on the server again before
                // that deletion can be retried. Unless there is something new
                // in it to upload.
                let below = format!("{rel}/");
                if deletions.failed.iter().any(|path| path.starts_with(&below))
                    && !self.holds_new_entries(db, &below, loc)?
                {
                    return Ok(false);
                }
                eprintln!("{rel}: deleted on the server, kept for what is left inside");
                db.keep_dir(rel)?;
                db.remove(rel)?;
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Whether something on disk below `below` still has to be uploaded.
    fn holds_new_entries(
        &self,
        db: &StateDb,
        below: &str,
        loc: &BTreeMap<&str, &LocalEntry>,
    ) -> Result<bool> {
        let kept = db.kept_dirs()?;
        for (rel, _) in loc.range(below..).take_while(|(r, _)| r.starts_with(below)) {
            if !kept.contains(*rel)
                && db.entry(rel)?.is_none()
                && std::fs::symlink_metadata(self.local_path(rel)).is_ok()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Leaves out the creation of folders the server deleted and that stayed
    /// on disk only for what is never uploaded. A folder stops being one of
    /// those as soon as it has something to upload, is gone, or is back on the
    /// server.
    fn skip_kept_dirs(
        &self,
        plan: Vec<Action>,
        loc: &BTreeMap<&str, &LocalEntry>,
        rem: &BTreeMap<&str, &RemoteEntry>,
        db: &StateDb,
    ) -> Result<Vec<Action>> {
        let kept = db.kept_dirs()?;
        let mut skipped: BTreeSet<&str> = BTreeSet::new();
        for dir in &kept {
            let below = format!("{dir}/");
            let stays = loc.get(dir.as_str()).is_some_and(|e| e.is_dir)
                && !rem.contains_key(dir.as_str())
                && loc
                    .range(below.as_str()..)
                    .take_while(|(rel, _)| rel.starts_with(&below))
                    .all(|(rel, _)| kept.contains(*rel));
            if stays {
                skipped.insert(dir.as_str());
            } else if !self.cfg.dry_run {
                db.forget_kept_dir(dir)?;
            }
        }
        Ok(plan
            .into_iter()
            .filter(|action| {
                !matches!(action, Action::MkdirRemote { rel } if skipped.contains(rel.as_str()))
            })
            .collect())
    }

    fn record(
        &self,
        db: &StateDb,
        action: &Action,
        loc: &BTreeMap<&str, &LocalEntry>,
        rem: &BTreeMap<&str, &RemoteEntry>,
    ) -> Result<()> {
        let rel = action.rel();
        let l = loc.get(rel);
        let r = rem.get(rel);
        let is_dir = l.map(|e| e.is_dir).or(r.map(|e| e.is_dir)).unwrap_or(false);
        let mut etag = r.map(|e| e.etag.clone()).unwrap_or_default();
        // A journaled directory ETag promises that everything below is in the
        // journal too, and discovery skips the subtree on the strength of it.
        // Nothing has been transferred yet, so a new ETag has to wait for
        // `settle_directories` (#355).
        if is_dir && db.etag(rel)?.as_deref() != Some(etag.as_str()) {
            etag.clear();
        }
        // A folder created by this run was not there for the scan. Its inode is
        // what tells later that it only changed its name (#451).
        let inode = l.map(|e| e.inode).or_else(|| {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::symlink_metadata(self.local_path(rel)).ok()?;
            (is_dir && meta.is_dir()).then(|| meta.ino())
        });
        let entry = DbEntry {
            path: rel.to_string(),
            is_dir,
            size: l.map(|e| e.size).or(r.map(|e| e.size)).unwrap_or(0),
            mtime: l.map(|e| e.mtime).or(r.and_then(|e| e.mtime)).unwrap_or(0),
            etag,
            fileid: r.and_then(|e| e.fileid.clone()),
            inode: inode.unwrap_or(0),
        };
        db.upsert(&entry)
    }

    /// Journal a file that was just downloaded, with the ETag it was planned
    /// from and the size, date and inode read from disk right after the
    /// download. If the server moved on meanwhile, the next run sees a newer
    /// ETag.
    fn record_download(
        &self,
        db: &StateDb,
        remote: &RemoteEntry,
        meta: &crate::transfer::DownloadedMeta,
    ) -> Result<()> {
        db.upsert(&DbEntry {
            path: remote.path.clone(),
            is_dir: false,
            size: meta.size,
            mtime: meta.mtime,
            etag: remote.etag.clone(),
            fileid: remote.fileid.clone(),
            inode: meta.inode,
        })
    }

    /// Journal a file this run uploaded, with the ETag the upload returned. A
    /// run that ends half way never gets to `settle_directories`, and the next
    /// one would plan its uploads as conflicts (#382, #415). Without an ETag
    /// nothing tells it from a later version of someone else, so only the note
    /// of what was sent stays, and the next run compares the contents.
    fn journal_upload(
        &self,
        db: &StateDb,
        rel: &str,
        etag: Option<&str>,
        loc: &BTreeMap<&str, &LocalEntry>,
        rem: &BTreeMap<&str, &RemoteEntry>,
    ) -> Result<()> {
        let (Some(l), Some(etag)) = (loc.get(rel), etag) else {
            return Ok(());
        };
        let entry = DbEntry {
            path: rel.to_string(),
            is_dir: false,
            size: l.size,
            mtime: l.mtime,
            etag: etag.to_string(),
            fileid: rem.get(rel).and_then(|r| r.fileid.clone()),
            inode: l.inode,
        };
        db.record_upload(&entry, self.cfg.provider == Provider::Nextcloud)
    }

    /// Find out which files on the server are the ones that were sent and have
    /// no entry: the ETag never came, or the run ended before noting it.
    ///
    /// Only the contents prove it. A file of the same size and date can be of
    /// someone else, so one that is not ours gets a row like neither side, and
    /// both versions are kept (#382).
    #[allow(clippy::too_many_arguments)]
    fn recognize_sent(
        &self,
        db: &StateDb,
        (http, ep): (&HttpClient, &Endpoints),
        sent: Vec<Sent>,
        entries: &mut Vec<DbEntry>,
        local: &[LocalEntry],
        remote: &mut [RemoteEntry],
        complete: bool,
        cancel: &CancelToken,
    ) -> Result<()> {
        if sent.is_empty() {
            return Ok(());
        }
        let local: BTreeMap<&str, &LocalEntry> =
            local.iter().map(|l| (l.rel.as_str(), l)).collect();
        let mut listed: BTreeMap<String, &mut RemoteEntry> =
            remote.iter_mut().map(|r| (r.path.clone(), r)).collect();
        let mut rows: BTreeMap<String, DbEntry> =
            entries.drain(..).map(|e| (e.path.clone(), e)).collect();
        for sent in sent {
            let rel = sent.path.as_str();
            let there = listed.get_mut(rel);
            if there.is_none() && !complete {
                continue;
            }
            // Without a file here, the one on the server is not deleted for it.
            let here = local.get(rel).filter(|l| !l.is_dir);
            let (Some(r), Some(l)) = (there.filter(|r| !r.is_dir), here) else {
                if !self.cfg.dry_run {
                    db.forget_sent(rel)?;
                }
                continue;
            };
            let known = rows.get(rel);
            if known.is_some_and(|row| row.etag == r.etag) {
                // It did not arrive: the server has the version before it.
                if !self.cfg.dry_run {
                    db.forget_sent(rel)?;
                }
                continue;
            }
            let mut decided = true;
            let sha1 = if r.size != sent.size {
                None
            } else if r.processing {
                decided = false;
                None
            } else {
                match sha1_on_server(http, &self.url(ep, rel), &r.etag, cancel) {
                    Ok(sha1) => sha1,
                    Err(e @ (Error::Auth(_) | Error::Cancelled)) => return Err(e),
                    Err(e) => {
                        eprintln!("{rel}: cannot tell whether its upload arrived: {e}");
                        decided = false;
                        // It is being processed since it was listed.
                        r.processing |= matches!(e, Error::Http { status: 425, .. });
                        None
                    }
                }
            };
            let ours = sha1.is_some_and(|sha1| sha1 == sent.sha1);
            if !ours && known.is_some() {
                if decided && !self.cfg.dry_run {
                    db.forget_sent(rel)?;
                }
                continue;
            }
            let row = DbEntry {
                path: sent.path.clone(),
                is_dir: false,
                size: sent.size,
                mtime: if ours { sent.mtime } else { -1 },
                etag: if ours {
                    r.etag.clone()
                } else {
                    UNKNOWN_ETAG.to_string()
                },
                fileid: r.fileid.clone(),
                inode: l.inode,
            };
            if decided && !self.cfg.dry_run {
                db.record_upload(&row, true)?;
                if ours {
                    db.clear_failure(rel)?;
                }
            }
            rows.insert(sent.path, row);
        }
        entries.extend(rows.into_values());
        Ok(())
    }

    /// Find out what became of the uploads the server could still take back.
    ///
    /// OpenCloud can refuse a file after processing it, and then it deletes it
    /// or puts the version before it back (#383). Only the ETag it was accepted
    /// with proves that the file there is ours. Any other one may have taken
    /// its place, and then the content that was sent is nowhere else, so the
    /// file here is neither deleted nor replaced without a conflict.
    #[allow(clippy::too_many_arguments)]
    fn confirm_uploads(
        &self,
        db: &StateDb,
        unconfirmed: Vec<String>,
        entries: &mut Vec<DbEntry>,
        local: &[LocalEntry],
        remote: &[RemoteEntry],
        rejected: &[Rejected],
        complete: bool,
    ) -> Result<()> {
        if unconfirmed.is_empty() {
            return Ok(());
        }
        let local: BTreeMap<&str, &LocalEntry> =
            local.iter().map(|l| (l.rel.as_str(), l)).collect();
        let listed: BTreeMap<&str, &RemoteEntry> =
            remote.iter().map(|r| (r.path.as_str(), r)).collect();
        let ids: HashSet<&str> = remote.iter().filter_map(|r| r.fileid.as_deref()).collect();
        let mut rows: BTreeMap<String, DbEntry> =
            entries.drain(..).map(|e| (e.path.clone(), e)).collect();
        for rel in unconfirmed {
            let Some(row) = rows.get_mut(&rel) else {
                // Not ours to judge without the version it was accepted as.
                if !self.cfg.dry_run {
                    db.confirm_upload(&rel)?;
                }
                continue;
            };
            let there = listed.get(rel.as_str()).copied();
            let undecided = match there {
                Some(r) => r.etag.is_empty() || (r.etag == row.etag && r.processing),
                // It may be where the listing did not get to, or renamed.
                None => {
                    let id = row.fileid.as_deref();
                    !complete
                        || id.is_some_and(|id| ids.contains(id))
                        || rejected.iter().any(|r| {
                            !r.ignored
                                && (r.is_dir || r.fileid.is_none() || r.fileid.as_deref() == id)
                        })
                }
            };
            if undecided {
                continue;
            }
            if there.is_some_and(|r| r.etag == row.etag) {
                if !self.cfg.dry_run {
                    db.confirm_upload(&rel)?;
                }
                continue;
            }
            let unchanged = local
                .get(rel.as_str())
                .is_some_and(|l| !l.is_dir && l.size == row.size && l.mtime == row.mtime);
            if unchanged && !self.cfg.dry_run {
                let why = "the server no longer has what was uploaded. \
                           It is not sent again until it changes here";
                eprintln!("{rel}: {why}");
                db.record_failure(&rel, &taken_back(row.size, row.mtime), why)?;
            }
            if there.is_some() {
                // A row like neither side: without one, a file of the same size
                // and date would be taken for this one. Its ETag is already
                // not the one there.
                row.mtime = -1;
                if !self.cfg.dry_run {
                    db.record_upload(row, true)?;
                }
            } else {
                if !self.cfg.dry_run {
                    db.remove(&rel)?;
                }
                rows.remove(&rel);
            }
        }
        entries.extend(rows.into_values());
        Ok(())
    }

    /// Decide which directory ETags the next run may trust.
    ///
    /// A directory ETag in the journal lets discovery skip the subtree, so it
    /// is only stored once every remote child is journaled at the version the
    /// listing shows. Anything else (a failed download, a skipped path, a
    /// change made by someone else meanwhile) leaves the ETag empty and the
    /// next run lists that directory again. Children are never journaled here
    /// just because the server has them: a file that is not on disk would read
    /// as a local deletion (#355).
    fn settle_directories(
        &self,
        http: &HttpClient,
        ep: &Endpoints,
        db: &StateDb,
        run: &Outcome<'_>,
    ) -> Result<()> {
        let mut journal: BTreeMap<String, (bool, String)> = db
            .load_all()?
            .into_iter()
            .map(|e| (e.path, (e.is_dir, e.etag)))
            .collect();
        // A change below a directory moves the ETag of every ancestor.
        let mut changed: BTreeSet<String> = BTreeSet::new();
        for dir in run.changed {
            let mut current = dir.clone();
            while !current.is_empty() {
                changed.insert(current.clone());
                current = parent_dir(&current);
            }
            changed.insert(String::new());
        }
        let mut children: BTreeMap<String, Vec<RemoteEntry>> = BTreeMap::new();
        let mut dirs: BTreeSet<String> = changed.clone();
        dirs.insert(String::new());
        if run.complete {
            for entry in run.remote.values() {
                children
                    .entry(parent_dir(&entry.path))
                    .or_default()
                    .push((*entry).clone());
                if entry.is_dir {
                    dirs.insert(entry.path.clone());
                }
            }
        }
        // Deepest first: a parent is only settled when its children are.
        let mut ordered: Vec<String> = dirs.into_iter().collect();
        ordered.sort_by_key(|dir| std::cmp::Reverse(dir_depth(dir)));

        for dir in ordered {
            let (etag, listing) = if changed.contains(&dir) {
                match self.list_changed(http, ep, &dir) {
                    Ok(fresh) => fresh,
                    Err(Error::Auth(m)) => return Err(Error::Auth(m)),
                    Err(e) => {
                        log::warn!("refresh {dir}: {e}");
                        (String::new(), Vec::new())
                    }
                }
            } else {
                let etag = if dir.is_empty() {
                    // Without a full listing nothing vouches for the root.
                    run.root_etag.filter(|_| run.complete)
                } else {
                    run.remote.get(dir.as_str()).map(|e| e.etag.as_str())
                };
                let etag = etag.unwrap_or_default().to_string();
                if !etag.is_empty() && journal.get(&dir).is_some_and(|(_, known)| *known == etag) {
                    continue;
                }
                (etag, children.remove(&dir).unwrap_or_default())
            };

            for entry in &listing {
                if entry.is_dir || !run.uploaded.contains_key(&entry.path) {
                    continue;
                }
                // The scanned size and mtime, not the current ones: an edit
                // made during the run has to look like a change next time.
                let Some(local) = run.local.get(entry.path.as_str()) else {
                    continue;
                };
                // Prefer the ETag the upload itself returned: the listing below
                // may already show a newer version saved by someone else, and
                // taking its ETag would record their version as ours (#413).
                // Without one, the next run compares the contents.
                let etag = match run.uploaded.get(&entry.path).and_then(|e| e.clone()) {
                    Some(uploaded) if !uploaded.is_empty() => uploaded,
                    _ => continue,
                };
                // Until it is processed, the server may still take it back.
                // Nextcloud never does, so there another ETag is just a later
                // version.
                let kept = self.cfg.provider == Provider::Nextcloud || entry.etag == etag;
                let row = DbEntry {
                    path: entry.path.clone(),
                    is_dir: false,
                    size: local.size,
                    mtime: local.mtime,
                    etag: etag.clone(),
                    fileid: entry.fileid.clone(),
                    inode: local.inode,
                };
                db.record_upload(&row, kept && !entry.processing)?;
                journal.insert(entry.path.clone(), (false, etag));
            }

            let settled = !etag.is_empty()
                && !run.unsettled.contains(&dir)
                && listing.iter().all(|e| !e.path.contains('\\'))
                && listing
                    .iter()
                    .filter(|e| accept_remote_entry(&e.path, e.is_dir, &self.cfg))
                    .all(|e| {
                        !e.etag.is_empty()
                            && journal.get(&e.path).is_some_and(|(is_dir, known)| {
                                *is_dir == e.is_dir && *known == e.etag
                            })
                    });
            let etag = if settled { etag } else { String::new() };
            if dir.is_empty() {
                db.set_meta("root_etag", &etag)?;
            } else {
                db.set_etag(&dir, &etag)?;
                if let Some((_, known)) = journal.get_mut(&dir) {
                    *known = etag;
                }
            }
        }
        Ok(())
    }

    /// The current ETag and children of a directory this run changed.
    ///
    /// The ETag is read before the listing: a change landing in between leaves
    /// the older ETag in the journal and the next run lists the directory again.
    fn list_changed(
        &self,
        http: &HttpClient,
        ep: &Endpoints,
        dir: &str,
    ) -> Result<(String, Vec<RemoteEntry>)> {
        let url = if dir.is_empty() {
            ep.remote_root.clone()
        } else {
            self.url(ep, dir)
        };
        let etag = http
            .propfind(&url, "0")?
            .into_iter()
            .next()
            .map(|entry| entry.etag)
            .unwrap_or_default();
        let mut listing = http.propfind(&url, "1")?;
        if !dir.is_empty() {
            for entry in &mut listing {
                entry.path = format!("{dir}/{}", entry.path);
            }
        }
        Ok((etag, listing))
    }

    /// Create what is missing of the remote folder. A failure does not end the
    /// run: the listing tells whether the folder can be used. A server error
    /// while creating it is returned, because the listing only says "not found".
    fn ensure_remote_root(
        &self,
        http: &HttpClient,
        ep: &Endpoints,
    ) -> Result<Option<ServerFailure>> {
        let mut failure = None;
        let segments: Vec<&str> = self
            .cfg
            .remote_path
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let mut current = ep.space_root.clone();
        for seg in segments {
            current = format!("{current}/{}", percent_encode_path(seg));
            // PROPFIND first: in a space where folders cannot be created, a
            // blind MKCOL gets a 403 before the server checks whether the
            // folder exists, so an existing subfolder would never sync (#415).
            match http.propfind(&current, "0") {
                Ok(_) => {}
                Err(Error::NotFound(_)) => match http.mkcol(&current) {
                    Ok(_) => {}
                    Err(Error::Auth(m)) => return Err(Error::Auth(m)),
                    Err(e) => {
                        log::warn!("mkcol {current}: {e}");
                        failure = failure.or(e.server_failure(true));
                    }
                },
                Err(Error::Auth(m)) => return Err(Error::Auth(m)),
                Err(e) => log::warn!("propfind {current}: {e}"),
            }
        }
        Ok(failure)
    }

    fn local_path(&self, rel: &str) -> PathBuf {
        // Defence in depth: the planner never emits an unsafe path (discovery
        // drops them), but a bug upstream must not be able to write outside
        // the synced folder.
        debug_assert!(crate::is_safe_rel(rel), "unsafe relative path: {rel:?}");
        self.cfg.local_root.join(rel)
    }

    fn url(&self, ep: &Endpoints, rel: &str) -> String {
        format!("{}/{}", ep.remote_root, percent_encode_path(rel))
    }

    /// The id of the user this run is for, and who says so. The login or its
    /// password may have gone to another user since the last run. Then the
    /// journal is not of these files, and following it would delete or
    /// overwrite the local ones, so the run stops before it lists or writes
    /// anything (#396).
    fn user(&self, http: &HttpClient) -> Result<(Option<String>, Said)> {
        let synced = self.user_of(&self.cfg.db_path())?;
        // Only the paths of Nextcloud hold the id, which is what shows a shared
        // answer to be outdated. And nothing is adopted from one.
        if let (Some(user), Provider::Nextcloud) = (&synced, self.cfg.provider) {
            let (base, login) = (&self.cfg.base_url, &self.cfg.username);
            let recent = crate::user_id::recent(base, login, &self.cfg.password, Instant::now());
            if recent.is_some_and(|id| crate::user_id::same(user, &id)) {
                return Ok((synced, Said::Recently));
            }
        }
        self.ask_user(http, synced)
    }

    /// Ask the server, and compare with `synced`, the id in the journal. One
    /// without it takes the id, unless another folder of the account was
    /// synchronized with somebody else.
    fn ask_user(
        &self,
        http: &HttpClient,
        synced: Option<String>,
    ) -> Result<(Option<String>, Said)> {
        let (base, login) = (&self.cfg.base_url, &self.cfg.username);
        let mut known: Vec<String> = synced.iter().cloned().collect();
        if synced.is_none() {
            for journal in &self.cfg.sibling_journals {
                known.extend(self.user_of(journal)?);
            }
        }
        let differs = |id: &str| known.iter().any(|user| !crate::user_id::same(user, id));
        let asked = Instant::now();
        let answer = http.current_user(base, self.cfg.provider);
        if answer
            .as_ref()
            .or(known.first())
            .is_some_and(|id| differs(id))
        {
            return Err(Error::AnotherUser);
        }
        match answer {
            Some(id) => {
                crate::user_id::remember(base, login, &id);
                crate::user_id::share(base, login, &self.cfg.password, &id, asked);
                Ok((Some(id), Said::Now))
            }
            None if synced.is_none() && !known.is_empty() => Err(unknown_user()),
            None => Ok((synced, Said::Not)),
        }
    }

    fn user_of(&self, journal: &Path) -> Result<Option<String>> {
        let account = account_identity(&self.cfg.base_url, &self.cfg.username);
        crate::db::user_of(journal, self.cfg.provider, &account)
    }

    fn endpoints(&self, http: &HttpClient, user: Option<&str>) -> Result<Endpoints> {
        match self.cfg.provider {
            Provider::Nextcloud => {
                let user = match user {
                    Some(id) => crate::user_id::encode(id),
                    None => {
                        crate::user_id::path_segment(&self.cfg.base_url, &self.cfg.username, || {
                            None
                        })
                    }
                };
                let base = format!("{}/remote.php/dav/files/{user}", self.cfg.base_url);
                let root = join_remote(&base, &self.cfg.remote_path);
                Ok(Endpoints {
                    remote_root: root,
                    upload_root: format!("{}/remote.php/dav/uploads/{user}", self.cfg.base_url),
                    space_root: base,
                })
            }
            Provider::OpenCloud => {
                let space = match &self.cfg.space_id {
                    Some(id) => id.clone(),
                    None => resolve_space(http, &self.cfg.base_url)?,
                };
                let root = format!("{}/dav/spaces/{}", self.cfg.base_url, space);
                let root = join_remote(&root, &self.cfg.remote_path);
                Ok(Endpoints {
                    remote_root: root.clone(),
                    upload_root: format!("{}/dav/spaces/{}", self.cfg.base_url, space),
                    space_root: format!("{}/dav/spaces/{}", self.cfg.base_url, space),
                })
            }
        }
    }

    /// ETag of the sync root. `None` when the server does not report one or
    /// the probe fails, which disables the fast path for this run.
    fn root_etag(&self, http: &HttpClient, ep: &Endpoints) -> Result<Option<String>> {
        match http.propfind(&ep.remote_root, "0") {
            Ok(entries) => Ok(entries
                .first()
                .map(|e| e.etag.trim_matches('"').to_string())
                .filter(|etag| !etag.is_empty())),
            Err(Error::NotFound(_)) => Ok(None),
            Err(Error::Auth(m)) => Err(Error::Auth(m)),
            Err(e) => {
                log::warn!("root etag probe failed: {e}");
                Ok(None)
            }
        }
    }

    fn discover_remote(
        &self,
        http: &HttpClient,
        ep: &Endpoints,
        cached: &[DbEntry],
        unsure: &HashSet<String>,
        sink: &dyn ProgressSink,
        cancel: &CancelToken,
    ) -> Result<Discovered> {
        let cached_by_path: BTreeMap<String, &DbEntry> = cached
            .iter()
            .filter(|entry| !unsure.contains(&entry.path))
            .map(|entry| (entry.path.clone(), entry))
            .collect();
        let workers = std::env::var("NATIVE_DISCOVERY_WORKERS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(4usize)
            .clamp(1, 16);
        let walk = Walk::new(ep.remote_root.clone());
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    while let Some((prefix, url, _busy)) = walk.next(cancel) {
                        let listed = self.list_directory(http, ep, &cached_by_path, &prefix, &url);
                        let count = walk.finish(prefix.clone(), listed);
                        let path = if prefix.is_empty() { "/" } else { &prefix };
                        sink.event(Progress::new("checking", path).with_processed(count));
                    }
                });
            }
        });
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let found = walk.into_found();
        if let Some(e) = found.fatal {
            return Err(e);
        }
        let mut rejected = found.rejected;
        rejected.sort_by(|a, b| a.path.cmp(&b.path));
        Ok((
            found.entries,
            found.complete,
            found.unlisted,
            found.server_failure,
            rejected,
        ))
    }

    /// One `PROPFIND` of the walk: what is in `prefix`, and which directories
    /// below it still have to be listed.
    fn list_directory(
        &self,
        http: &HttpClient,
        ep: &Endpoints,
        cached_by_path: &BTreeMap<String, &DbEntry>,
        prefix: &str,
        url: &str,
    ) -> Result<Listing> {
        let entries = http.propfind(url, "1")?;
        let mut out = Vec::new();
        let mut queue = Vec::new();
        let mut rejected = Vec::new();
        for mut entry in entries {
            let rel = if prefix.is_empty() {
                entry.path.clone()
            } else {
                format!("{prefix}/{}", entry.path)
            };
            entry.path = rel.clone();
            if rel.contains('\\') && crate::is_safe_rel(&rel.replace('\\', "_")) {
                log::warn!("name cannot be used here, not synchronized: {rel:?}");
                rejected.push(Rejected {
                    ignored: crate::local::ignored(&rel, entry.is_dir, &self.cfg),
                    path: rel,
                    is_dir: entry.is_dir,
                    fileid: entry.fileid,
                });
                continue;
            }
            if !crate::is_safe_rel(&rel) {
                // Never let a server-chosen path leave the synced folder.
                return Err(Error::Response(format!(
                    "unsafe path in a listing: {rel:?}"
                )));
            }
            if !accept_remote_entry(&rel, entry.is_dir, &self.cfg) {
                // Issue #271: the local scan never yields hidden or
                // excluded paths, so a remote entry the local side would
                // not produce must not look like a local deletion.
                continue;
            }
            if entry.is_dir {
                // The parent's Depth:1 response already carries this ETag.
                // A match proves the whole cached subtree is unchanged;
                // anything missing or different falls through to a PROPFIND.
                let cached_dir = !entry.etag.is_empty()
                    && cached_by_path
                        .get(&rel)
                        .is_some_and(|cached| cached.is_dir && cached.etag == entry.etag);
                if cached_dir {
                    out.push(entry.clone());
                    let prefix = format!("{rel}/");
                    out.extend(
                        cached_by_path
                            .range(prefix.clone()..)
                            .take_while(|(path, _)| path.starts_with(&prefix))
                            .filter(|(_, cached)| {
                                accept_remote_entry(&cached.path, cached.is_dir, &self.cfg)
                            })
                            .map(|(_, cached)| RemoteEntry {
                                path: cached.path.clone(),
                                is_dir: cached.is_dir,
                                size: cached.size,
                                etag: cached.etag.clone(),
                                fileid: cached.fileid.clone(),
                                mtime: Some(cached.mtime),
                                checksum: None,
                                processing: false,
                            }),
                    );
                    continue;
                }
                queue.push((
                    rel.clone(),
                    format!("{}/{}", ep.remote_root, percent_encode_path(&rel)),
                ));
            }
            out.push(entry);
        }
        Ok(Listing {
            entries: out,
            pending: queue,
            rejected,
        })
    }
}

/// Every folder above `path`, down to the root (`""`).
fn add_ancestors(dirs: &mut BTreeSet<String>, path: &str) {
    let mut dir = path.to_string();
    while !dir.is_empty() {
        dir = parent_dir(&dir);
        dirs.insert(dir.clone());
    }
}

/// Make the next run list these folders again.
fn forget_etags(db: &StateDb, dirs: &BTreeSet<String>) -> Result<()> {
    for dir in dirs {
        if dir.is_empty() {
            db.set_meta("root_etag", "")?;
        } else {
            db.set_etag(dir, "")?;
        }
    }
    Ok(())
}

/// Whether a remote entry may enter reconciliation. The local scan never
/// yields hidden or excluded paths, so letting them in would make every such
/// remote entry look like a local deletion and propagate it to the server
/// (issue #271).
pub fn accept_remote_entry(rel: &str, is_dir: bool, cfg: &EngineConfig) -> bool {
    crate::is_safe_rel(rel) && !crate::local::ignored(rel, is_dir, cfg)
}

impl SyncSummary {
    fn note_server_failure(&mut self, failure: Option<ServerFailure>) {
        if let Some(new) = failure {
            if self
                .server_failure
                .is_none_or(|old| new.saving && !old.saving)
            {
                self.server_failure = failure;
            }
        }
    }

    fn processed_dry(&mut self, action: &Action, sink: &dyn ProgressSink) {
        let (kind, path) = match action {
            Action::Download { rel, .. } => ("download", rel),
            Action::Upload { rel } => ("upload", rel),
            Action::DeleteLocal { rel } | Action::DeleteRemote { rel } => ("delete", rel),
            Action::Conflict { rel } => ("conflict", rel),
            Action::MoveLocal { to, .. } | Action::MoveRemote { to, .. } => ("move", to),
            Action::MkdirLocal { rel } | Action::MkdirRemote { rel } => ("mkdir", rel),
            Action::RecordOnly { .. } => return,
        };
        sink.event(Progress::new(kind, path));
        match kind {
            "download" => self.downloaded += 1,
            "upload" => self.uploaded += 1,
            "delete" if matches!(action, Action::DeleteRemote { .. }) => self.deleted_remote += 1,
            "delete" => self.deleted_local += 1,
            "conflict" => self.conflicts += 1,
            _ => {}
        }
    }
}

/// Parent directory of a relative path, `""` for top-level entries.
fn parent_dir(rel: &str) -> String {
    rel.rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .unwrap_or_default()
}

/// Nesting level of a directory, 0 for the sync root.
fn dir_depth(dir: &str) -> usize {
    if dir.is_empty() {
        0
    } else {
        dir.split('/').count()
    }
}

fn mtime_of_meta(meta: &std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
}

/// Names the remote folder a journal describes: provider, server, user, space
/// and path. Spellings that reach the same folder give the same name (#371).
fn journal_identity(cfg: &EngineConfig, ep: &Endpoints) -> String {
    let space = match cfg.provider {
        Provider::Nextcloud => "",
        // From the endpoint and not from the settings: a folder with no space
        // of its own uses the one the server answered with.
        Provider::OpenCloud => ep
            .space_root
            .strip_prefix(&format!("{}/dav/spaces/", cfg.base_url))
            .unwrap_or(&ep.space_root),
    };
    let path: Vec<&str> = cfg
        .remote_path
        .trim()
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    [
        cfg.provider.as_str(),
        &account_identity(&cfg.base_url, &cfg.username),
        &crate::http::percent_decode(space),
        &format!("/{}", path.join("/")),
    ]
    .join("\n")
}

/// The server and user part of a journal identity. The app treats logins that
/// only differ in case as one account.
pub fn account_identity(server_url: &str, username: &str) -> String {
    format!(
        "{}\n{}",
        normalized_server(server_url),
        username.trim().to_lowercase()
    )
}

/// Scheme and host in lower case, without credentials, default port or
/// trailing slash.
fn normalized_server(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let scheme = scheme.to_lowercase();
    let (host, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    let host = host.rsplit('@').next().unwrap_or(host).to_lowercase();
    let host = match scheme.as_str() {
        "https" => host.strip_suffix(":443").unwrap_or(&host),
        "http" => host.strip_suffix(":80").unwrap_or(&host),
        _ => &host,
    };
    format!("{scheme}://{host}{path}")
}

fn join_remote(base: &str, path: &str) -> String {
    let p = path.trim().trim_matches('/');
    if p.is_empty() {
        base.to_string()
    } else {
        format!("{base}/{}", percent_encode_path(p))
    }
}

fn resolve_space(http: &HttpClient, base: &str) -> Result<String> {
    let url = format!("{base}/graph/v1.0/me/drives");
    let mut reader = http.get_reader(&url)?;
    let mut body = String::new();
    use std::io::Read;
    reader
        .by_ref()
        .take(crate::http::MAX_LISTING_BYTES)
        .read_to_string(&mut body)?;
    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| Error::Config(format!("graph: {e}")))?;
    let drives = json
        .get("value")
        .and_then(|v| v.as_array())
        .ok_or_else(|| Error::Config("graph: no drives".into()))?;
    let personal = drives
        .iter()
        .find(|d| d.get("driveType").and_then(|v| v.as_str()) == Some("personal"));
    let chosen = personal.or_else(|| {
        drives
            .iter()
            .find(|d| d.get("driveType").and_then(|v| v.as_str()) != Some("virtual"))
    });
    chosen
        .and_then(|d| d.get("id").and_then(|v| v.as_str()))
        .map(str::to_string)
        .ok_or_else(|| Error::Config("graph: no usable drive".into()))
}

/// Build the conflicted-copy name the app knows how to parse:
/// `stem (Nextcloud conflicted copy YYYY-MM-DD HH-MM-SS).ext`
pub fn conflict_name(path: &std::path::Path) -> Result<String> {
    conflict_name_n(path, 1)
}

pub fn conflict_name_n(path: &std::path::Path, n: u32) -> Result<String> {
    let suffix = if n == 1 {
        String::new()
    } else {
        format!(" {n}")
    };
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| Error::Config("invalid file name".into()))?;
    let ext = path.extension().and_then(|s| s.to_str());
    let now = crate::http::now_epoch();
    let d = civil_from_days(now / 86400);
    let secs = now % 86400;
    let date = format!(
        "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
        d.0,
        d.1,
        d.2,
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    );
    Ok(match ext {
        Some(e) => format!("{stem} (Nextcloud conflicted copy {date}){suffix}.{e}"),
        None => format!("{stem} (Nextcloud conflicted copy {date}){suffix}"),
    })
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_name_is_parseable_by_the_app() {
        let name = conflict_name(std::path::Path::new("/tmp/Informe final.docx")).unwrap();
        assert!(name.starts_with("Informe final (Nextcloud conflicted copy "));
        assert!(name.ends_with(").docx"));
        // Replica of src/core/conflict_files.rs parsing rules.
        let marker = " (Nextcloud conflicted copy ";
        let idx = name.find(marker).unwrap();
        let after = &name[idx + marker.len()..];
        assert_eq!(&after[4..5], "-");
        assert_eq!(&after[7..8], "-");
        let close = after.find(')').unwrap();
        let date = &after[..close];
        assert_eq!(date.len(), 19, "date must be YYYY-MM-DD HH-MM-SS: {date}");
        assert_eq!(&name[idx + marker.len() + close + 1..], ".docx");
    }

    #[test]
    fn conflict_name_without_extension() {
        let name = conflict_name(std::path::Path::new("/tmp/LICENSE")).unwrap();
        assert!(name.ends_with(')'));
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20730), (2026, 10, 4));
    }

    #[test]
    fn joins_remote_paths() {
        assert_eq!(join_remote("https://h/a", ""), "https://h/a");
        assert_eq!(
            join_remote("https://h/a", "/Docs/x y"),
            "https://h/a/Docs/x%20y"
        );
    }

    struct TestWebdav {
        url: String,
        requests: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl TestWebdav {
        fn start(responses: BTreeMap<String, String>) -> Self {
            use std::io::{BufRead, BufReader, Read, Write};
            use std::sync::atomic::AtomicBool;
            use std::sync::{Arc, Mutex};

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let server_requests = Arc::clone(&requests);
            let server_stop = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                while !server_stop.load(std::sync::atomic::Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut request_line = String::new();
                            reader.read_line(&mut request_line).unwrap();
                            let path = request_line
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("/")
                                .to_string();
                            let mut content_length = 0usize;
                            let mut depth = String::new();
                            loop {
                                let mut line = String::new();
                                reader.read_line(&mut line).unwrap();
                                if line == "\r\n" || line.is_empty() {
                                    break;
                                }
                                if let Some(value) = line
                                    .strip_prefix("Content-Length:")
                                    .or_else(|| line.strip_prefix("content-length:"))
                                {
                                    content_length = value.trim().parse().unwrap();
                                }
                                if let Some(value) = line
                                    .strip_prefix("Depth:")
                                    .or_else(|| line.strip_prefix("depth:"))
                                {
                                    depth = value.trim().to_string();
                                }
                            }
                            let mut body = vec![0; content_length];
                            reader.read_exact(&mut body).unwrap();
                            server_requests.lock().unwrap().push((path.clone(), depth));
                            let (status, body) = responses
                                .get(&path)
                                .map(|body| ("207 Multi-Status", body.clone()))
                                .unwrap_or_else(|| ("404 Not Found", String::new()));
                            write!(
                                stream,
                                "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .unwrap();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(e) => panic!("test WebDAV accept failed: {e}"),
                    }
                }
            });
            Self {
                url,
                requests,
                stop,
                thread: Some(thread),
            }
        }

        fn requests(&self) -> Vec<String> {
            let mut requests: Vec<String> = self
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|(path, _)| path.clone())
                .collect();
            requests.sort();
            requests
        }
    }

    impl Drop for TestWebdav {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
        }
    }

    fn webdav_listing(path: &str, entries: &[(&str, bool, &str)]) -> String {
        let mut body = String::from(
            "<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\">",
        );
        for (name, is_dir, etag) in entries {
            body.push_str(&format!(
                "<d:response><d:href>{path}/{name}</d:href><d:propstat><d:prop><d:getetag>{etag}</d:getetag><d:getcontentlength>1</d:getcontentlength><d:resourcetype>{}</d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                if *is_dir { "<d:collection/>" } else { "" }
            ));
        }
        body.push_str("</d:multistatus>");
        body
    }

    fn cached_entry(path: &str, is_dir: bool, etag: &str) -> DbEntry {
        DbEntry {
            path: path.into(),
            is_dir,
            size: 1,
            mtime: 1,
            etag: etag.into(),
            fileid: None,
            inode: 0,
        }
    }

    fn cached_discovery_entries() -> Vec<DbEntry> {
        vec![
            cached_entry("stable", true, "s1"),
            cached_entry("stable/old.txt", false, "o1"),
            cached_entry("stable/nested", true, "n1"),
            cached_entry("stable/nested/deep.txt", false, "d1"),
            cached_entry("changed", true, "c1"),
            cached_entry("changed/old.txt", false, "o1"),
        ]
    }

    fn discover_with_cached(cached: &[DbEntry]) -> (TestWebdav, Vec<RemoteEntry>, bool) {
        let responses = BTreeMap::from([
            (
                "/dav".into(),
                webdav_listing(
                    "/dav",
                    &[
                        ("stable", true, "s1"),
                        ("changed", true, "c2"),
                        ("root.txt", false, "r1"),
                    ],
                ),
            ),
            (
                "/dav/changed".into(),
                webdav_listing(
                    "/dav/changed",
                    &[("old.txt", false, "o1"), ("new.txt", false, "n2")],
                ),
            ),
            (
                "/dav/stable".into(),
                webdav_listing(
                    "/dav/stable",
                    &[("old.txt", false, "o1"), ("nested", true, "n1")],
                ),
            ),
            (
                "/dav/stable/nested".into(),
                webdav_listing("/dav/stable/nested", &[("deep.txt", false, "d1")]),
            ),
        ]);
        let server = TestWebdav::start(responses);
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(EngineConfig::new(
            Provider::Nextcloud,
            server.url.clone(),
            "user",
            "secret",
            dir.path(),
            "",
        ));
        let http = HttpClient::new(&HttpOptions {
            base_url: server.url.clone(),
            username: "user".into(),
            password: "secret".into(),
            trust_invalid_certificates: false,
            proxy: None,
            timeout: std::time::Duration::from_secs(5),
        })
        .unwrap();
        let endpoints = Endpoints {
            remote_root: format!("{}/dav", server.url),
            upload_root: String::new(),
            space_root: String::new(),
        };
        let (remote, complete, ..) = engine
            .discover_remote(
                &http,
                &endpoints,
                cached,
                &HashSet::new(),
                &crate::NullSink,
                &CancelToken::new(),
            )
            .unwrap();
        (server, remote, complete)
    }

    #[test]
    fn unchanged_remote_subtrees_are_reused_without_another_propfind() {
        let (server, remote, complete) = discover_with_cached(&cached_discovery_entries());

        assert!(complete);
        assert_eq!(server.requests(), ["/dav", "/dav/changed"]);
        let paths: BTreeSet<&str> = remote.iter().map(|entry| entry.path.as_str()).collect();
        assert_eq!(
            paths,
            BTreeSet::from([
                "changed",
                "changed/new.txt",
                "changed/old.txt",
                "root.txt",
                "stable",
                "stable/nested",
                "stable/nested/deep.txt",
                "stable/old.txt",
            ])
        );
    }

    #[test]
    fn prefix_siblings_in_the_journal_do_not_truncate_a_reused_subtree() {
        let mut cached = cached_discovery_entries();
        cached.extend([
            cached_entry("stable-old", true, "so1"),
            cached_entry("stable-old/keep.txt", false, "so2"),
        ]);

        let (_, remote, complete) = discover_with_cached(&cached);

        assert!(complete);
        let paths: BTreeSet<&str> = remote.iter().map(|entry| entry.path.as_str()).collect();
        assert!(paths.contains("stable/nested"));
        assert!(paths.contains("stable/nested/deep.txt"));
    }

    #[test]
    fn missing_cached_etag_falls_back_to_propfind_for_that_directory() {
        let mut cached = cached_discovery_entries();
        cached
            .iter_mut()
            .find(|entry| entry.path == "stable")
            .unwrap()
            .etag
            .clear();

        let (server, _, complete) = discover_with_cached(&cached);

        assert!(complete);
        assert_eq!(server.requests(), ["/dav", "/dav/changed", "/dav/stable"]);
    }

    fn apply_remote_action(action: Action) -> BTreeSet<String> {
        let paths: Vec<String> = match &action {
            Action::MkdirRemote { rel } | Action::DeleteRemote { rel } => {
                vec![format!("/dav/{rel}")]
            }
            Action::MoveRemote { from, .. } => vec![format!("/dav/{from}")],
            _ => unreachable!(),
        };
        let server = TestWebdav::start(
            paths
                .into_iter()
                .map(|path| (path, String::new()))
                .collect(),
        );
        let dir = tempfile::tempdir().unwrap();
        let cfg = EngineConfig::new(
            Provider::Nextcloud,
            server.url.clone(),
            "user",
            "secret",
            dir.path(),
            "",
        );
        let db = StateDb::open(&cfg.db_path()).unwrap();
        let engine = Engine::new(cfg);
        let http = HttpClient::new(&HttpOptions {
            base_url: server.url.clone(),
            username: "user".into(),
            password: "secret".into(),
            trust_invalid_certificates: false,
            proxy: None,
            timeout: std::time::Duration::from_secs(5),
        })
        .unwrap();
        let endpoints = Endpoints {
            remote_root: format!("{}/dav", server.url),
            upload_root: String::new(),
            space_root: String::new(),
        };
        let local_dir = match &action {
            Action::MkdirRemote { rel } => Some(LocalEntry {
                rel: rel.clone(),
                is_dir: true,
                size: 0,
                mtime: 1,
                inode: 0,
            }),
            _ => None,
        };
        let loc: BTreeMap<&str, &LocalEntry> = local_dir
            .as_ref()
            .map(|entry| (entry.rel.as_str(), entry))
            .into_iter()
            .collect();
        let rem: BTreeMap<&str, &RemoteEntry> = BTreeMap::new();
        let mut refresh = BTreeSet::new();

        engine
            .apply(
                &http,
                &endpoints,
                &action,
                &loc,
                &rem,
                &mut 0,
                &db,
                &crate::NullSink,
                0,
                &CancelToken::new(),
                &mut refresh,
                &mut LocalDeletions::default(),
            )
            .unwrap();
        refresh
    }

    #[test]
    fn remote_mutations_mark_parent_directories_for_refresh() {
        assert_eq!(
            apply_remote_action(Action::MkdirRemote {
                rel: "parent/new".into(),
            }),
            BTreeSet::from(["parent".to_string()])
        );
        assert_eq!(
            apply_remote_action(Action::DeleteRemote {
                rel: "parent/old.txt".into(),
            }),
            BTreeSet::from(["parent".to_string()])
        );
        assert_eq!(
            apply_remote_action(Action::MoveRemote {
                from: "old/a.txt".into(),
                to: "new/a.txt".into(),
            }),
            BTreeSet::from(["new".to_string(), "old".to_string()])
        );
    }

    #[test]
    fn cached_directories_missing_from_the_parent_listing_stay_deleted() {
        let mut cached = cached_discovery_entries();
        cached.extend([
            cached_entry("obsolete", true, "x1"),
            cached_entry("obsolete/old.txt", false, "x2"),
        ]);

        let (_, remote, complete) = discover_with_cached(&cached);

        assert!(complete);
        assert!(remote
            .iter()
            .all(|entry| !entry.path.starts_with("obsolete")));
    }

    fn identity(provider: Provider, url: &str, user: &str, space: &str, path: &str) -> String {
        let cfg = EngineConfig::new(provider, url, user, "secret", "/tmp/unused", path);
        let root = format!("{}/dav/spaces/{space}", cfg.base_url);
        let endpoints = Endpoints {
            remote_root: join_remote(&root, path),
            upload_root: root.clone(),
            space_root: root,
        };
        journal_identity(&cfg, &endpoints)
    }

    #[test]
    fn spellings_of_one_remote_folder_share_the_journal_identity() {
        let nc = Provider::Nextcloud;
        let one = identity(nc, "https://cloud.example.com", "alice", "", "/Docs/Work");
        for (url, user, path) in [
            ("https://cloud.example.com/", "alice", "Docs/Work/"),
            ("HTTPS://Cloud.Example.com:443", "Alice", "/Docs//./Work"),
            ("https://alice:x@cloud.example.com", " alice ", "/Docs/Work"),
        ] {
            assert_eq!(
                identity(nc, url, user, "", path),
                one,
                "{url} {user} {path}"
            );
        }
        assert!(!one.contains("secret"));
    }

    #[test]
    fn every_part_of_the_remote_changes_the_journal_identity() {
        let oc = Provider::OpenCloud;
        let url = "https://cloud.example.com";
        let all = [
            identity(oc, url, "alice", "s$1", "/Docs"),
            identity(Provider::Nextcloud, url, "alice", "s$1", "/Docs"),
            identity(oc, "https://other.example.com", "alice", "s$1", "/Docs"),
            identity(
                oc,
                "https://cloud.example.com:8443",
                "alice",
                "s$1",
                "/Docs",
            ),
            identity(oc, "https://cloud.example.com/sub", "alice", "s$1", "/Docs"),
            identity(oc, url, "bob", "s$1", "/Docs"),
            identity(oc, url, "alice", "s$2", "/Docs"),
            identity(oc, url, "alice", "s$1", "/docs"),
            identity(oc, url, "alice", "s$1", ""),
        ];
        let distinct: BTreeSet<&String> = all.iter().collect();
        assert_eq!(distinct.len(), all.len(), "{all:#?}");
        assert_eq!(identity(oc, url, "alice", "s%241", "/Docs"), all[0]);
    }
}
