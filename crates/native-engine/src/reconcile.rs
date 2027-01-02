//! Diff local state, remote state and journal into a plan.

use crate::db::DbEntry;
use crate::http::RemoteEntry;
use crate::local::{in_state_folder, LocalEntry};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Download {
        rel: String,
        etag: String,
        checksum: Option<String>,
        size: u64,
        mtime: Option<i64>,
    },
    Upload {
        rel: String,
    },
    DeleteLocal {
        rel: String,
    },
    DeleteRemote {
        rel: String,
    },
    MkdirLocal {
        rel: String,
    },
    MkdirRemote {
        rel: String,
    },
    MoveLocal {
        from: String,
        to: String,
    },
    MoveRemote {
        from: String,
        to: String,
    },
    Conflict {
        rel: String,
    },
    RecordOnly {
        rel: String,
    },
}

impl Action {
    pub fn rel(&self) -> &str {
        match self {
            Action::Download { rel, .. }
            | Action::Upload { rel }
            | Action::DeleteLocal { rel }
            | Action::DeleteRemote { rel }
            | Action::MkdirLocal { rel }
            | Action::MkdirRemote { rel }
            | Action::Conflict { rel }
            | Action::RecordOnly { rel } => rel,
            Action::MoveLocal { to, .. } | Action::MoveRemote { to, .. } => to,
        }
    }

    pub fn is_delete(&self) -> bool {
        matches!(
            self,
            Action::DeleteLocal { .. } | Action::DeleteRemote { .. }
        )
    }

    pub fn is_write(&self) -> bool {
        !matches!(self, Action::RecordOnly { .. })
    }
}

const MTIME_TOLERANCE: i64 = 2;

/// True when some ancestor of `key` exists locally as a file. The remote side
/// then describes a subtree that the local side holds as one file, which is a
/// type mismatch, never a deletion (#271).
/// True when the local side holds exactly that path as a file.
fn local_file_at(key: &str, local: &BTreeMap<&str, &LocalEntry>) -> bool {
    local.get(key).is_some_and(|entry| !entry.is_dir)
}

fn shadowed_by_local_file(key: &str, local: &BTreeMap<&str, &LocalEntry>) -> bool {
    let mut prefix = String::new();
    for segment in key.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(segment);
        if prefix == key {
            break;
        }
        if let Some(entry) = local.get(prefix.as_str()) {
            if !entry.is_dir {
                return true;
            }
        }
    }
    false
}

/// Files renamed or moved here since the last sync, as old and new name. The
/// inode, the size and the date must all match, because an inode is reused
/// after a deletion. The server must still hold the synchronized version under
/// the old name and nothing under the new one. Whatever is ambiguous, such as
/// hard links, is left out and travels as an upload plus a deletion (#421).
fn local_renames<'a>(
    loc: &BTreeMap<&'a str, &'a LocalEntry>,
    rem: &BTreeMap<&str, &RemoteEntry>,
    jr: &BTreeMap<&'a str, &'a DbEntry>,
) -> BTreeMap<&'a str, &'a str> {
    // `None` marks an inode that more than one name has.
    let mut on_disk: HashMap<u64, Option<&LocalEntry>> = HashMap::new();
    for l in loc.values().filter(|l| !l.is_dir) {
        on_disk
            .entry(l.inode)
            .and_modify(|known| *known = None)
            .or_insert(Some(l));
    }
    let mut journaled: HashMap<u64, usize> = HashMap::new();
    for j in jr.values().filter(|j| !j.is_dir) {
        *journaled.entry(j.inode).or_default() += 1;
    }
    let free_on_the_server = |path: &str| {
        !rem.contains_key(path)
            && !path
                .match_indices('/')
                .any(|(end, _)| rem.get(&path[..end]).is_some_and(|dir| !dir.is_dir))
    };
    let mut renames = BTreeMap::new();
    for (&from, j) in jr {
        if j.is_dir || j.inode == 0 || journaled.get(&j.inode) != Some(&1) {
            continue;
        }
        if loc.contains_key(from) || in_state_folder(from) || shadowed_by_local_file(from, loc) {
            continue;
        }
        let untouched = rem
            .get(from)
            .is_some_and(|r| !r.is_dir && !r.etag.is_empty() && r.etag == j.etag);
        let Some(Some(l)) = on_disk.get(&j.inode) else {
            continue;
        };
        let to = l.rel.as_str();
        // Other content with the same three goes unnoticed, like an edit in
        // place that keeps the size and the date.
        if untouched
            && l.size == j.size
            && l.mtime == j.mtime
            && !jr.contains_key(to)
            && !in_state_folder(to)
            && free_on_the_server(to)
        {
            renames.insert(from, to);
        }
    }
    renames
}

pub fn reconcile(
    local: &[LocalEntry],
    remote: &[RemoteEntry],
    db: &[DbEntry],
    remote_scan_complete: bool,
    policy: crate::ConflictPolicy,
) -> Vec<Action> {
    let loc: BTreeMap<&str, &LocalEntry> = local.iter().map(|e| (e.rel.as_str(), e)).collect();
    let rem: BTreeMap<&str, &RemoteEntry> = remote.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut jr: BTreeMap<&str, &DbEntry> = BTreeMap::new();
    for e in db {
        jr.insert(e.path.as_str(), e);
    }

    let mut actions: Vec<Action> = Vec::new();
    // Both ends of every `MoveLocal`, looked up once for each path below.
    let mut moved_remote_old: HashSet<&str> = HashSet::new();
    let mut moved_remote_new: HashSet<&str> = HashSet::new();
    // Local edits whose name is gone from the server and that cannot follow
    // the rename, with their parent directories: they are created again.
    let mut recreate: HashSet<&str> = HashSet::new();

    if remote_scan_complete {
        let mut by_fileid: HashMap<&str, &DbEntry> = HashMap::new();
        for e in db {
            if let Some(fid) = e.fileid.as_deref() {
                by_fileid.insert(fid, e);
            }
        }
        for r in remote {
            if r.is_dir {
                continue;
            }
            let Some(fid) = r.fileid.as_deref() else {
                continue;
            };
            let Some(old) = by_fileid.get(fid) else {
                continue;
            };
            if old.path == r.path {
                continue;
            }
            if rem.contains_key(old.path.as_str()) {
                continue;
            }
            let Some(l) = loc.get(old.path.as_str()) else {
                continue;
            };
            // The new name is already taken here, so it is resolved like any
            // other path. The old one is then a plain deletion, which must not
            // take an edit that exists nowhere else.
            if loc.contains_key(r.path.as_str())
                || shadowed_by_local_file(&r.path, &loc)
                || in_state_folder(&r.path)
            {
                if l.is_dir || l.size != old.size || l.mtime != old.mtime {
                    let mut path = old.path.as_str();
                    recreate.insert(path);
                    while let Some((dir, _)) = path.rsplit_once('/') {
                        recreate.insert(dir);
                        path = dir;
                    }
                }
                continue;
            }
            actions.push(Action::MoveLocal {
                from: old.path.clone(),
                to: r.path.clone(),
            });
            moved_remote_old.insert(old.path.as_str());
            moved_remote_new.insert(r.path.as_str());
        }
    }

    let renames = if remote_scan_complete {
        local_renames(&loc, &rem, &jr)
    } else {
        BTreeMap::new()
    };
    let renamed: HashSet<&str> = renames.iter().flat_map(|(from, to)| [*from, *to]).collect();
    actions.extend(renames.iter().map(|(from, to)| Action::MoveRemote {
        from: from.to_string(),
        to: to.to_string(),
    }));

    let mut keys: Vec<&str> = Vec::new();
    keys.extend(loc.keys().copied());
    keys.extend(rem.keys().copied());
    keys.extend(jr.keys().copied());
    keys.sort_unstable();
    keys.dedup();

    let budget = |e: &DbEntry| -> (bool, bool) {
        let l = loc.get(e.path.as_str());
        let r = rem.get(e.path.as_str());
        (l.is_some(), r.is_some())
    };

    for key in keys {
        // The journal lives inside the synced folder. It must never take part
        // in reconciliation: an earlier run could have uploaded it, and with a
        // complete remote listing the engine would then delete the local copy.
        if in_state_folder(key) || renamed.contains(key) {
            continue;
        }
        // A local file where the server has a collection shadows every child:
        // downloading them would fail with ENOTDIR and re-download the WebDAV
        // banner page (#271). The parent is reported as a conflict instead.
        if let Some((dir, _)) = key.rsplit_once('/') {
            let shadowed = local_file_at(dir, &loc) || shadowed_by_local_file(dir, &loc);
            if shadowed {
                continue;
            }
        }
        let l = loc.get(key);
        let r = rem.get(key);
        let j = jr.get(key);

        if moved_remote_new.contains(key) {
            continue;
        }

        match (l, r, j) {
            (Some(l), Some(r), Some(j)) => {
                let remote_changed = r.etag != j.etag;
                // A different inode does not mean different content: restoring
                // a backup, copying with `cp -a` or moving a tree across
                // filesystems changes every inode while leaving bytes and
                // mtimes untouched. Treating that as a local edit queued the
                // whole tree for upload, so only size and mtime decide here.
                let local_changed = l.size != j.size || l.mtime != j.mtime;
                // Directories carry no content: a changed mtime only means a
                // child appeared or vanished. Conflicting one renamed a whole
                // tree on disk, so they are always recorded, never resolved.
                if l.is_dir && r.is_dir {
                    actions.push(Action::RecordOnly {
                        rel: key.to_string(),
                    });
                    continue;
                }
                if l.is_dir != r.is_dir {
                    // Issue #274: say why the path is left alone instead of letting
                    // the run report a bare conflict.
                    log::warn!(
                        "type collision at {key}: local {} and remote {}; neither side is touched",
                        if l.is_dir { "directory" } else { "file" },
                        if r.is_dir { "directory" } else { "file" },
                    );
                }
                if l.is_dir != r.is_dir {
                    // Dropping a file because the server has a directory (or the
                    // other way round) is never "keep the newest": leave both.
                    actions.push(Action::Conflict {
                        rel: key.to_string(),
                    });
                } else if remote_changed && local_changed {
                    match resolve_conflict(l, r, policy) {
                        Some(action) => actions.push(action),
                        None => actions.push(Action::Conflict {
                            rel: key.to_string(),
                        }),
                    }
                } else if remote_changed && !l.is_dir {
                    actions.push(Action::Download {
                        rel: key.to_string(),
                        etag: r.etag.clone(),
                        size: r.size,
                        mtime: r.mtime,
                        checksum: r.checksum.clone(),
                    });
                } else if local_changed && !l.is_dir {
                    actions.push(Action::Upload {
                        rel: key.to_string(),
                    });
                } else {
                    actions.push(Action::RecordOnly {
                        rel: key.to_string(),
                    });
                }
            }
            (Some(l), None, Some(j)) => {
                if !remote_scan_complete || moved_remote_old.contains(key) {
                    continue;
                }
                let rel = key.to_string();
                if recreate.contains(key) {
                    actions.push(if l.is_dir {
                        Action::MkdirRemote { rel }
                    } else {
                        Action::Upload { rel }
                    });
                } else if !l.is_dir && (l.size != j.size || l.mtime != j.mtime) {
                    // The local copy changed since the last sync and the server
                    // lost its: upload it instead of taking the edit away (#412).
                    actions.push(Action::Upload { rel });
                } else {
                    actions.push(Action::DeleteLocal { rel });
                }
            }
            (None, Some(r), Some(j)) => {
                // Never delete a remote entry whose path is shadowed locally by
                // a file: a type mismatch (file here, directory there) says the
                // two sides disagree, not that the user deleted anything (#271).
                if remote_scan_complete && !shadowed_by_local_file(key, &loc) {
                    if !r.is_dir && r.etag != j.etag {
                        // Someone uploaded a newer version since the local
                        // delete: keep it instead of taking it away (#412).
                        actions.push(Action::Download {
                            rel: key.to_string(),
                            etag: r.etag.clone(),
                            size: r.size,
                            mtime: r.mtime,
                            checksum: r.checksum.clone(),
                        });
                    } else if r.is_dir && remote_dir_has_survivors(key, &r.etag, &j.etag, &rem, &jr)
                    {
                        // The folder changed on the server (new, edited or
                        // hidden entries): a recursive DELETE would take them.
                        // Its children are handled one by one, so the folder
                        // itself stays (#412).
                    } else {
                        actions.push(Action::DeleteRemote {
                            rel: key.to_string(),
                        });
                    }
                }
            }
            (None, None, Some(_)) => {
                // Gone on both sides: the journal entry is stale, there is
                // nothing to delete anywhere. Deleting here used to fire a
                // no-op DELETE per pruned entry (#271).
                continue;
            }
            (Some(l), None, None) => {
                if l.is_dir {
                    actions.push(Action::MkdirRemote {
                        rel: key.to_string(),
                    });
                } else {
                    actions.push(Action::Upload {
                        rel: key.to_string(),
                    });
                }
            }
            (None, Some(r), None) => {
                if r.is_dir {
                    actions.push(Action::MkdirLocal {
                        rel: key.to_string(),
                    });
                } else {
                    actions.push(Action::Download {
                        rel: key.to_string(),
                        etag: r.etag.clone(),
                        size: r.size,
                        mtime: r.mtime,
                        checksum: r.checksum.clone(),
                    });
                }
            }
            (Some(l), Some(r), None) => {
                if (l.is_dir && r.is_dir)
                    || (!l.is_dir && !r.is_dir && l.size == r.size && same_mtime(l.mtime, r.mtime))
                {
                    actions.push(Action::RecordOnly {
                        rel: key.to_string(),
                    });
                } else if !l.is_dir && !r.is_dir {
                    match resolve_conflict(l, r, policy) {
                        Some(action) => actions.push(action),
                        None => actions.push(Action::Conflict {
                            rel: key.to_string(),
                        }),
                    }
                } else {
                    actions.push(Action::Conflict {
                        rel: key.to_string(),
                    });
                }
            }
            (None, None, None) => {}
        }
    }

    let _ = budget;
    sort_plan(&mut actions);
    actions
}

/// Whether a remote directory about to be deleted here still holds entries a
/// recursive DELETE would take with it: files or folders that are new (no
/// journal row) or changed since the last sync, or hidden/excluded entries that
/// the listing dropped without a trace. The latter only show up as the
/// directory's own ETag having moved, because both Nextcloud and OpenCloud bump
/// the ETag of every ancestor when anything below changes (#412).
fn remote_dir_has_survivors(
    dir: &str,
    remote_etag: &str,
    journal_etag: &str,
    rem: &BTreeMap<&str, &RemoteEntry>,
    jr: &BTreeMap<&str, &DbEntry>,
) -> bool {
    if !journal_etag.is_empty() && remote_etag != journal_etag {
        return true;
    }
    // Visible new or changed descendants also survive a recursive delete.
    let prefix = format!("{dir}/");
    for (path, r) in rem
        .range(prefix.as_str()..)
        .take_while(|(p, _)| p.starts_with(&prefix))
    {
        match jr.get(*path) {
            None => return true,
            Some(j) if !j.is_dir && j.etag != r.etag => return true,
            _ => {}
        }
    }
    false
}

/// Local deletions of `plan` whose file the server still lists (same file id)
/// under another name that `plan` does not delete there, without a local edit.
/// If the plan deletes that name too, the two deletions can take the last copy.
/// Directories never qualify, because deleting one takes whatever it holds. It
/// does not matter whether the journal already had the new name: a run that
/// records it but does not get to delete the old one has to be finished by the
/// next run.
pub(crate) fn deletes_of_renamed_files<'a>(
    plan: &'a [Action],
    local: &[LocalEntry],
    remote: &[RemoteEntry],
    db: &[DbEntry],
) -> HashSet<&'a str> {
    let loc: HashMap<&str, &LocalEntry> = local.iter().map(|e| (e.rel.as_str(), e)).collect();
    let jr: HashMap<&str, &DbEntry> = db.iter().map(|e| (e.path.as_str(), e)).collect();
    let leaving: HashSet<&str> = plan
        .iter()
        .filter(|a| matches!(a, Action::DeleteRemote { .. }))
        .map(Action::rel)
        .collect();
    let mut listed: HashSet<&str> = remote
        .iter()
        .filter(|r| !r.is_dir && !in_state_folder(&r.path))
        // Deleting a folder there also takes files the plan does not name.
        .filter(|r| {
            let mut parents = r.path.match_indices('/').map(|(end, _)| &r.path[..end]);
            !leaving.contains(r.path.as_str()) && !parents.any(|dir| leaving.contains(dir))
        })
        .filter_map(|r| r.fileid.as_deref())
        .collect();
    plan.iter()
        .filter_map(|action| match action {
            Action::DeleteLocal { rel } => Some(rel.as_str()),
            _ => None,
        })
        .filter(|rel| {
            let (Some(l), Some(j)) = (loc.get(rel), jr.get(rel)) else {
                return false;
            };
            let untouched = !l.is_dir && !j.is_dir && l.size == j.size && l.mtime == j.mtime;
            // Each listed file accounts for one deletion only.
            untouched && j.fileid.as_deref().is_some_and(|id| listed.remove(id))
        })
        .collect()
}

/// A local rename that cannot travel as a `MoveRemote` shows up as a
/// `DeleteRemote` (the old name) plus an `Upload` (the new name). The deleted
/// path whose journal entry matches an uploaded file by size and mtime is a
/// rename, not a deletion (#418). Same criterion the app-side guard uses since
/// #336: a same-size creation is not proof of a rename when two deletions could
/// have produced it, so each uploaded file excuses one deletion, in a bucket
/// keyed by signature.
pub(crate) fn deletes_of_locally_renamed_files<'a>(
    plan: &'a [Action],
    local: &[LocalEntry],
    db: &[DbEntry],
) -> HashSet<&'a str> {
    let loc: HashMap<&str, &LocalEntry> = local.iter().map(|e| (e.rel.as_str(), e)).collect();
    let jr: HashMap<&str, &DbEntry> = db.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut uploaded: HashMap<(u64, i64), usize> = HashMap::new();
    for action in plan {
        if let Action::Upload { rel } = action {
            if let Some(l) = loc.get(rel.as_str()) {
                *uploaded.entry((l.size, l.mtime)).or_default() += 1;
            }
        }
    }
    plan.iter()
        .filter_map(|action| match action {
            Action::DeleteRemote { rel } => Some(rel.as_str()),
            _ => None,
        })
        .filter(|rel| {
            let Some(j) = jr.get(rel) else {
                return false;
            };
            if j.is_dir {
                return false;
            }
            match uploaded.get_mut(&(j.size, j.mtime)) {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    true
                }
                _ => false,
            }
        })
        .collect()
}

/// Resolve a both-changed path under the configured policy.
///
/// `None` means "the caller writes a conflicted copy" (the default and the
/// only sane answer for a file/directory collision). `KeepNewest` returns the
/// action that keeps the newer side and drops the other, so the engine never
/// writes a conflict copy.
fn resolve_conflict(
    l: &LocalEntry,
    r: &RemoteEntry,
    policy: crate::ConflictPolicy,
) -> Option<Action> {
    match policy {
        crate::ConflictPolicy::KeepBoth => None,
        crate::ConflictPolicy::KeepNewest => {
            // Without its date, or with the same one, nothing says which one is
            // newer (#383).
            let theirs = r.mtime.filter(|theirs| *theirs != l.mtime)?;
            Some(if l.mtime > theirs {
                Action::Upload { rel: l.rel.clone() }
            } else {
                Action::Download {
                    rel: r.path.clone(),
                    etag: r.etag.clone(),
                    size: r.size,
                    mtime: r.mtime,
                    checksum: r.checksum.clone(),
                }
            })
        }
    }
}

pub(crate) fn same_mtime(local: i64, remote: Option<i64>) -> bool {
    match remote {
        Some(r) => (local - r).abs() <= MTIME_TOLERANCE,
        None => false,
    }
}

/// Directories first, then the rest, deletes last. Local deletions go from
/// children to parents: a directory is only removed once it is empty.
pub(crate) fn sort_plan(actions: &mut [Action]) {
    actions.sort_by_key(|a| match a {
        Action::MkdirLocal { .. } | Action::MkdirRemote { .. } => (0, a.rel().to_string()),
        Action::MoveLocal { .. } | Action::MoveRemote { .. } => (1, a.rel().to_string()),
        Action::Download { .. } | Action::Upload { .. } | Action::Conflict { .. } => {
            (2, a.rel().to_string())
        }
        Action::RecordOnly { .. } => (3, a.rel().to_string()),
        Action::DeleteRemote { .. } => (4, a.rel().to_string()),
        Action::DeleteLocal { .. } => (5, a.rel().to_string()),
    });
    let local_deletes = actions
        .iter()
        .position(|a| matches!(a, Action::DeleteLocal { .. }))
        .unwrap_or(actions.len());
    actions[local_deletes..].reverse();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(rel: &str, size: u64, mtime: i64, inode: u64) -> LocalEntry {
        LocalEntry {
            rel: rel.into(),
            is_dir: false,
            size,
            mtime,
            inode,
        }
    }
    fn ldir(rel: &str) -> LocalEntry {
        LocalEntry {
            rel: rel.into(),
            is_dir: true,
            size: 0,
            mtime: 0,
            inode: 0,
        }
    }
    fn rem(rel: &str, etag: &str, fileid: Option<&str>) -> RemoteEntry {
        RemoteEntry {
            path: rel.into(),
            is_dir: false,
            size: 10,
            etag: etag.into(),
            checksum: None,
            fileid: fileid.map(str::to_string),
            mtime: Some(100),
            processing: false,
        }
    }
    fn rdir(rel: &str) -> RemoteEntry {
        RemoteEntry {
            path: rel.into(),
            is_dir: true,
            size: 0,
            etag: String::new(),
            checksum: None,
            fileid: None,
            mtime: None,
            processing: false,
        }
    }
    fn db(rel: &str, size: u64, mtime: i64, etag: &str, fileid: Option<&str>) -> DbEntry {
        DbEntry {
            path: rel.into(),
            is_dir: false,
            size,
            mtime,
            etag: etag.into(),
            fileid: fileid.map(str::to_string),
            inode: 1,
        }
    }

    #[test]
    fn keep_newest_uploads_when_the_local_copy_is_newer() {
        let mut r = rem("a", "e2", None);
        r.mtime = Some(100);
        let acts = reconcile(
            &[loc("a", 10, 200, 1)],
            &[r],
            &[db("a", 10, 100, "e1", None)],
            true,
            crate::ConflictPolicy::KeepNewest,
        );
        assert_eq!(acts, vec![Action::Upload { rel: "a".into() }]);
    }

    #[test]
    fn keep_newest_downloads_when_the_remote_copy_is_newer() {
        let mut r = rem("a", "e2", None);
        r.mtime = Some(300);
        let acts = reconcile(
            &[loc("a", 10, 200, 1)],
            &[r],
            &[db("a", 10, 100, "e1", None)],
            true,
            crate::ConflictPolicy::KeepNewest,
        );
        assert!(matches!(acts[0], Action::Download { .. }));
    }

    #[test]
    fn keep_newest_keeps_both_when_the_server_gives_no_date() {
        let mut r = rem("a", "e2", None);
        r.mtime = None;
        let acts = reconcile(
            &[loc("a", 10, 200, 1)],
            &[r],
            &[db("a", 10, 100, "e1", None)],
            true,
            crate::ConflictPolicy::KeepNewest,
        );
        assert_eq!(acts, vec![Action::Conflict { rel: "a".into() }]);
    }

    #[test]
    fn keep_newest_never_drops_a_directory() {
        let acts = reconcile(
            &[loc("a", 10, 200, 1)],
            &[rdir("a")],
            &[],
            true,
            crate::ConflictPolicy::KeepNewest,
        );
        assert_eq!(acts, vec![Action::Conflict { rel: "a".into() }]);
    }

    #[test]
    fn unchanged_records_only() {
        let acts = reconcile(
            &[loc("a", 10, 100, 1)],
            &[rem("a", "e1", Some("1"))],
            &[db("a", 10, 100, "e1", Some("1"))],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert_eq!(acts, vec![Action::RecordOnly { rel: "a".into() }]);
    }

    #[test]
    fn same_size_local_edit_is_detected_by_mtime() {
        let acts = reconcile(
            &[loc("a", 10, 200, 1)],
            &[rem("a", "e1", None)],
            &[db("a", 10, 100, "e1", None)],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert_eq!(acts, vec![Action::Upload { rel: "a".into() }]);
    }

    #[test]
    fn remote_change_downloads() {
        let acts = reconcile(
            &[loc("a", 10, 100, 1)],
            &[rem("a", "e2", None)],
            &[db("a", 10, 100, "e1", None)],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert!(matches!(acts[0], Action::Download { .. }));
    }

    #[test]
    fn both_changed_conflicts() {
        let acts = reconcile(
            &[loc("a", 10, 300, 1)],
            &[rem("a", "e2", None)],
            &[db("a", 10, 100, "e1", None)],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert_eq!(acts, vec![Action::Conflict { rel: "a".into() }]);
    }

    #[test]
    fn new_local_uploads_new_remote_downloads() {
        let acts = reconcile(
            &[loc("l", 1, 1, 1)],
            &[rem("r", "e", None)],
            &[],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert!(acts.contains(&Action::Upload { rel: "l".into() }));
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::Download { rel, .. } if rel == "r")));
    }

    #[test]
    fn first_run_equal_files_are_recorded_not_conflicted() {
        let mut r = rem("a", "e9", None);
        r.size = 10;
        r.mtime = Some(100);
        let acts = reconcile(
            &[loc("a", 10, 100, 1)],
            &[r],
            &[],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert_eq!(acts, vec![Action::RecordOnly { rel: "a".into() }]);
    }

    #[test]
    fn first_run_different_files_conflict() {
        let mut r = rem("a", "e9", None);
        r.size = 99;
        let acts = reconcile(
            &[loc("a", 10, 100, 1)],
            &[r],
            &[],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert_eq!(acts, vec![Action::Conflict { rel: "a".into() }]);
    }

    #[test]
    fn missing_local_deletes_remote() {
        let acts = reconcile(
            &[],
            &[rem("a", "e9", None)],
            &[db("a", 1, 1, "e9", None)],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert_eq!(acts, vec![Action::DeleteRemote { rel: "a".into() }]);
    }

    #[test]
    fn missing_remote_with_a_changed_local_file_uploads_it() {
        let acts = reconcile(
            &[loc("a", 10, 200, 1)],
            &[],
            &[db("a", 10, 100, "e", None)],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert_eq!(acts, vec![Action::Upload { rel: "a".into() }]);
    }

    #[test]
    fn missing_local_with_a_changed_remote_file_downloads_it() {
        let acts = reconcile(
            &[],
            &[rem("a", "e2", None)],
            &[db("a", 1, 1, "e1", None)],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert!(matches!(acts[0], Action::Download { .. }));
    }

    #[test]
    fn a_folder_with_a_new_remote_file_is_not_deleted() {
        let row_dir = DbEntry {
            is_dir: true,
            ..db("b", 0, 0, "d1", Some("9"))
        };
        let listed_dir = RemoteEntry {
            is_dir: true,
            ..rem("b", "d2", Some("9"))
        };
        let acts = reconcile(
            &[],
            &[
                listed_dir,
                rem("b/new", "n1", Some("10")),
                rem("b/known", "k1", Some("8")),
            ],
            &[row_dir, db("b/known", 1, 1, "k1", Some("8"))],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        // The folder stays: a recursive delete would take the new file.
        assert!(!acts.contains(&Action::DeleteRemote { rel: "b".into() }));
        assert!(acts.contains(&Action::DeleteRemote {
            rel: "b/known".into()
        }));
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::Download { rel, .. } if rel == "b/new")));
    }

    #[test]
    fn a_folder_whose_etag_moved_is_not_deleted() {
        // Hidden or excluded entries are dropped from the listing, so the only
        // trace of them is the directory ETag moving.
        let row_dir = DbEntry {
            is_dir: true,
            ..db("b", 0, 0, "d1", Some("9"))
        };
        let listed_dir = RemoteEntry {
            is_dir: true,
            ..rem("b", "d2", Some("9"))
        };
        let acts = reconcile(
            &[],
            &[listed_dir],
            &[row_dir],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert!(!acts.contains(&Action::DeleteRemote { rel: "b".into() }));
    }

    #[test]
    fn entry_gone_on_both_sides_produces_no_action() {
        let acts = reconcile(
            &[],
            &[],
            &[db("a", 1, 1, "e", None)],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert!(acts.is_empty(), "expected no actions, got {acts:?}");
    }

    #[test]
    fn missing_remote_deletes_local() {
        let acts = reconcile(
            &[loc("a", 1, 1, 1)],
            &[],
            &[db("a", 1, 1, "e", None)],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert_eq!(acts, vec![Action::DeleteLocal { rel: "a".into() }]);
    }

    #[test]
    fn remote_rename_moves_local() {
        let acts = reconcile(
            &[loc("old", 10, 100, 1)],
            &[rem("new", "e1", Some("77"))],
            &[db("old", 10, 100, "e1", Some("77"))],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert_eq!(
            acts,
            vec![Action::MoveLocal {
                from: "old".into(),
                to: "new".into()
            }]
        );
        assert!(!acts.iter().any(|a| matches!(a, Action::DeleteLocal { .. })));
    }

    #[test]
    fn remote_rename_onto_a_local_file_is_a_conflict() {
        let acts = reconcile(
            &[loc("old", 10, 100, 1), loc("new", 5, 300, 2)],
            &[rem("new", "e1", Some("77"))],
            &[db("old", 10, 100, "e1", Some("77"))],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert_eq!(
            acts,
            vec![
                Action::Conflict { rel: "new".into() },
                Action::DeleteLocal { rel: "old".into() },
            ]
        );
    }

    #[test]
    fn only_untouched_files_still_on_the_server_count_as_renamed() {
        let plan: Vec<Action> = [
            "moved", "edited", "gone", "unknown", "twin", "dir", "hidden",
        ]
        .map(|rel| Action::DeleteLocal { rel: rel.into() })
        .into();
        let mut dir_row = db("dir", 0, 0, "e", Some("6"));
        dir_row.is_dir = true;
        let mut dir_new = rdir("dir2");
        dir_new.fileid = Some("6".into());
        let found = deletes_of_renamed_files(
            &plan,
            &[
                loc("moved", 1, 1, 1),
                loc("edited", 1, 2, 2),
                loc("gone", 1, 1, 3),
                loc("unknown", 1, 1, 4),
                loc("twin", 1, 1, 5),
                ldir("dir"),
                loc("hidden", 1, 1, 7),
            ],
            &[
                rem("moved2", "e", Some("1")),
                rem("edited2", "e", Some("2")),
                rem("unknown2", "e", None),
                dir_new,
                rem(".nextsync/hidden", "e", Some("7")),
            ],
            &[
                db("moved", 1, 1, "e", Some("1")),
                db("edited", 1, 1, "e", Some("2")),
                db("gone", 1, 1, "e", Some("3")),
                db("unknown", 1, 1, "e", None),
                db("twin", 1, 1, "e", Some("1")),
                dir_row,
                db("hidden", 1, 1, "e", Some("7")),
            ],
        );
        assert_eq!(found, HashSet::from(["moved"]));
    }

    #[test]
    fn a_renamed_file_is_recognized_whatever_the_journal_has_at_the_new_name() {
        for journaled in [
            None,
            Some(db("new", 1, 1, "e", Some("2"))),
            Some(db("new", 1, 1, "e", Some("1"))),
            Some(db("new", 1, 1, "e", None)),
        ] {
            let mut rows = vec![db("old", 1, 1, "e", Some("1"))];
            rows.extend(journaled.clone());
            let plan = [Action::DeleteLocal { rel: "old".into() }];
            let found = deletes_of_renamed_files(
                &plan,
                &[loc("old", 1, 1, 1), loc("new", 1, 1, 2)],
                &[rem("new", "e", Some("1"))],
                &rows,
            );
            assert_eq!(found, HashSet::from(["old"]), "{journaled:?}");
        }
    }

    #[test]
    fn a_folder_with_a_new_name_is_not_deleted_so_the_old_name_is_excused() {
        let row_dir = DbEntry {
            is_dir: true,
            ..db("b", 0, 0, "e", Some("9"))
        };
        let listed_dir = RemoteEntry {
            is_dir: true,
            ..rem("b", "e2", Some("9"))
        };
        let local = [loc("a", 1, 1, 1)];
        let remote = [
            listed_dir,
            rem("b/known", "e", Some("8")),
            rem("b/moved", "e", Some("1")),
        ];
        // `c` is what an earlier name of the same file left in the journal.
        let rows = [
            db("a", 1, 1, "e", Some("1")),
            row_dir,
            db("b/known", 1, 1, "e", Some("8")),
            db("c", 1, 1, "e", Some("1")),
        ];
        let plan = reconcile(
            &local,
            &remote,
            &rows,
            true,
            crate::ConflictPolicy::KeepBoth,
        );

        // The folder holds a new file (`b/moved`), so it is not recursively
        // deleted: that would take it with the folder (#412). The unchanged
        // sibling is still deleted, the new file downloaded.
        assert!(!plan.contains(&Action::DeleteRemote { rel: "b".into() }));
        assert!(plan.contains(&Action::DeleteRemote {
            rel: "b/known".into()
        }));
        assert!(plan.contains(&Action::DeleteLocal { rel: "a".into() }));
        assert!(plan
            .iter()
            .any(|a| matches!(a, Action::Download { rel, .. } if rel == "b/moved")));
        // With the folder kept, the new name excuses the old one in the guard.
        let found = deletes_of_renamed_files(&plan, &local, &remote, &rows);
        assert_eq!(found, HashSet::from(["a"]));
    }

    #[test]
    fn a_new_name_that_moves_on_the_server_still_excuses_the_old_one() {
        // `reconcile` does not plan these moves today.
        let plan = [
            Action::MoveRemote {
                from: "new".into(),
                to: "third".into(),
            },
            Action::DeleteLocal { rel: "old".into() },
        ];
        let found = deletes_of_renamed_files(
            &plan,
            &[loc("old", 1, 1, 1), loc("third", 1, 1, 2)],
            &[rem("new", "e", Some("1"))],
            &[
                db("new", 1, 1, "e", Some("1")),
                db("old", 1, 1, "e", Some("1")),
            ],
        );
        assert_eq!(found, HashSet::from(["old"]));
    }

    #[test]
    fn an_edit_uploaded_to_the_new_name_still_excuses_the_old_one() {
        let local = [loc("new", 2, 9, 2), loc("old", 1, 1, 1)];
        let remote = [rem("new", "e", Some("1"))];
        let rows = [
            db("new", 1, 1, "e", Some("1")),
            db("old", 1, 1, "e", Some("1")),
        ];
        let plan = reconcile(
            &local,
            &remote,
            &rows,
            true,
            crate::ConflictPolicy::KeepBoth,
        );

        assert!(plan.contains(&Action::Upload { rel: "new".into() }));
        let found = deletes_of_renamed_files(&plan, &local, &remote, &rows);
        assert_eq!(found, HashSet::from(["old"]));
    }

    /// A local rename reads as a `DeleteRemote` plus an `Upload`. The deleted
    /// path whose journal entry matches an upload by size and mtime is excused,
    /// and one upload excuses exactly one deletion even when files share a
    /// signature (issue #418).
    #[test]
    fn locally_renamed_files_are_excused_by_matching_uploads() {
        // Two files with the same size and mtime: the bucket must still excuse
        // both, one upload per deletion.
        let local = [
            loc("old-a", 1, 5, 1),
            loc("old-b", 1, 5, 2),
            loc("new-a", 1, 5, 3),
            loc("new-b", 1, 5, 4),
        ];
        let rows = [db("old-a", 1, 5, "e", None), db("old-b", 1, 5, "e", None)];
        let plan = [
            Action::DeleteRemote {
                rel: "old-a".into(),
            },
            Action::DeleteRemote {
                rel: "old-b".into(),
            },
            Action::Upload {
                rel: "new-a".into(),
            },
            Action::Upload {
                rel: "new-b".into(),
            },
        ];
        let found = deletes_of_locally_renamed_files(&plan, &local, &rows);
        assert_eq!(found, HashSet::from(["old-a", "old-b"]));

        // A genuine deletion (no matching upload) is not excused.
        let local = [loc("old", 1, 5, 1)];
        let rows = [db("old", 1, 5, "e", None)];
        let plan = [Action::DeleteRemote { rel: "old".into() }];
        assert!(deletes_of_locally_renamed_files(&plan, &local, &rows).is_empty());
    }

    #[test]
    fn remote_rename_into_the_state_folder_is_not_planned() {
        for to in [".nextsync", ".nextsync/new"] {
            let acts = reconcile(
                &[loc("old", 10, 100, 1)],
                &[rem(to, "e1", Some("77"))],
                &[db("old", 10, 100, "e1", Some("77"))],
                true,
                crate::ConflictPolicy::KeepBoth,
            );
            assert!(acts.iter().all(|a| a.rel() == "old"), "{acts:?}");
        }
    }

    #[test]
    fn new_directory_both_sides_records() {
        let acts = reconcile(
            &[ldir("d")],
            &[rdir("d")],
            &[],
            true,
            crate::ConflictPolicy::KeepBoth,
        );
        assert_eq!(acts, vec![Action::RecordOnly { rel: "d".into() }]);
    }

    #[test]
    fn incomplete_remote_scan_never_deletes() {
        let acts = reconcile(
            &[loc("a", 1, 1, 1)],
            &[],
            &[db("a", 1, 1, "e", None)],
            false,
            crate::ConflictPolicy::KeepBoth,
        );
        assert!(!acts.iter().any(|a| a.is_delete()));
    }

    /// Plan with every remote file at the version the journal has.
    fn plan(local: &[LocalEntry], remote: &[RemoteEntry], journal: &[DbEntry]) -> Vec<Action> {
        reconcile(local, remote, journal, true, Default::default())
    }

    fn dbi(rel: &str, size: u64, mtime: i64, inode: u64) -> DbEntry {
        DbEntry {
            inode,
            ..db(rel, size, mtime, "e", None)
        }
    }

    fn moved(from: &str, to: &str) -> Action {
        Action::MoveRemote {
            from: from.into(),
            to: to.into(),
        }
    }

    fn upload(rel: &str) -> Action {
        Action::Upload { rel: rel.into() }
    }

    fn delete(rel: &str) -> Action {
        Action::DeleteRemote { rel: rel.into() }
    }

    #[test]
    fn a_local_rename_is_a_move_on_the_server() {
        assert_eq!(
            plan(
                &[loc("b.txt", 5, 100, 7)],
                &[rem("a.txt", "e", None)],
                &[dbi("a.txt", 5, 100, 7)],
            ),
            [moved("a.txt", "b.txt")]
        );
    }

    #[test]
    fn a_reused_inode_is_not_a_rename() {
        for other in [loc("b.txt", 6, 100, 7), loc("b.txt", 5, 101, 7)] {
            assert_eq!(
                plan(
                    &[other],
                    &[rem("a.txt", "e", None)],
                    &[dbi("a.txt", 5, 100, 7)],
                ),
                [upload("b.txt"), delete("a.txt")]
            );
        }
    }

    #[test]
    fn a_different_or_unknown_inode_is_not_a_rename() {
        for (here, known) in [(8, 7), (0, 0)] {
            assert_eq!(
                plan(
                    &[loc("b.txt", 5, 100, here)],
                    &[rem("a.txt", "e", None)],
                    &[dbi("a.txt", 5, 100, known)],
                ),
                [upload("b.txt"), delete("a.txt")]
            );
        }
    }

    #[test]
    fn a_file_that_changed_on_the_server_is_not_moved() {
        let actions = plan(
            &[loc("b.txt", 5, 100, 7)],
            &[rem("a.txt", "newer", None)],
            &[dbi("a.txt", 5, 100, 7)],
        );
        assert!(
            matches!(&actions[..], [Action::Download { rel, .. }, up]
                if rel == "a.txt" && *up == upload("b.txt")),
            "{actions:?}"
        );
    }

    #[test]
    fn a_rename_onto_a_name_the_server_has_is_not_a_move() {
        let actions = plan(
            &[loc("b.txt", 5, 100, 7)],
            &[rem("a.txt", "e", None), rem("b.txt", "other", None)],
            &[dbi("a.txt", 5, 100, 7)],
        );
        assert_eq!(
            actions,
            [
                Action::Conflict {
                    rel: "b.txt".into()
                },
                delete("a.txt")
            ]
        );
    }

    #[test]
    fn a_rename_onto_a_journaled_name_is_not_a_move() {
        // The server deleted b while a was renamed to b here.
        let actions = plan(
            &[loc("b.txt", 5, 100, 7)],
            &[rem("a.txt", "e", None)],
            &[dbi("a.txt", 5, 100, 7), dbi("b.txt", 9, 90, 8)],
        );
        assert_eq!(actions, [upload("b.txt"), delete("a.txt")]);
    }

    #[test]
    fn a_rename_below_a_file_of_the_server_is_not_a_move() {
        let actions = plan(
            &[ldir("docs"), loc("docs/b.txt", 5, 100, 7)],
            &[rem("a.txt", "e", None), rem("docs", "d", None)],
            &[dbi("a.txt", 5, 100, 7)],
        );
        assert!(!actions
            .iter()
            .any(|a| matches!(a, Action::MoveRemote { .. })));
    }

    /// At any depth: a folder configured inside this one has its own (#428).
    #[test]
    fn nothing_is_moved_from_or_into_a_state_folder() {
        for state in [".nextsync/x", "sub/.nextsync/x"] {
            assert_eq!(
                plan(
                    &[loc("b.txt", 5, 100, 7)],
                    &[rem(state, "e", None)],
                    &[dbi(state, 5, 100, 7)],
                ),
                [upload("b.txt")]
            );
            assert_eq!(
                plan(
                    &[loc(state, 5, 100, 7)],
                    &[rem("a.txt", "e", None)],
                    &[dbi("a.txt", 5, 100, 7)],
                ),
                [delete("a.txt")]
            );
        }
    }

    #[test]
    fn hard_links_are_not_moved() {
        // Two new names for one file, then one new name for two files.
        assert_eq!(
            plan(
                &[loc("b.txt", 5, 100, 7), loc("c.txt", 5, 100, 7)],
                &[rem("a.txt", "e", None)],
                &[dbi("a.txt", 5, 100, 7)],
            ),
            [upload("b.txt"), upload("c.txt"), delete("a.txt")]
        );
        assert_eq!(
            plan(
                &[loc("c.txt", 5, 100, 7)],
                &[rem("a.txt", "e", None), rem("b.txt", "e", None)],
                &[dbi("a.txt", 5, 100, 7), dbi("b.txt", 5, 100, 7)],
            ),
            [upload("c.txt"), delete("a.txt"), delete("b.txt")]
        );
    }

    #[test]
    fn swapped_names_are_uploaded() {
        assert_eq!(
            plan(
                &[loc("a.txt", 9, 90, 8), loc("b.txt", 5, 100, 7)],
                &[rem("a.txt", "e", None), rem("b.txt", "e", None)],
                &[dbi("a.txt", 5, 100, 7), dbi("b.txt", 9, 90, 8)],
            ),
            [upload("a.txt"), upload("b.txt")]
        );
    }

    #[test]
    fn a_new_file_at_the_old_name_is_not_a_move() {
        assert_eq!(
            plan(
                &[loc("a.txt", 3, 200, 9), loc("b.txt", 5, 100, 7)],
                &[rem("a.txt", "e", None)],
                &[dbi("a.txt", 5, 100, 7)],
            ),
            [upload("a.txt"), upload("b.txt")]
        );
    }

    #[test]
    fn a_chain_of_renames_only_deletes_what_is_gone() {
        // b became c and then a became b: b is still a name on both sides.
        assert_eq!(
            plan(
                &[loc("b.txt", 5, 100, 7), loc("c.txt", 9, 90, 8)],
                &[rem("a.txt", "e", None), rem("b.txt", "e", None)],
                &[dbi("a.txt", 5, 100, 7), dbi("b.txt", 9, 90, 8)],
            ),
            [upload("b.txt"), upload("c.txt"), delete("a.txt")]
        );
    }

    #[test]
    fn a_moved_folder_moves_its_files_and_goes_last() {
        let mut old = dbi("old", 0, 0, 3);
        old.is_dir = true;
        let mut dir = rdir("old");
        dir.etag = "e".into();
        assert_eq!(
            plan(
                &[ldir("new"), loc("new/a.txt", 5, 100, 7)],
                &[dir, rem("old/a.txt", "e", None)],
                &[old, dbi("old/a.txt", 5, 100, 7)],
            ),
            [
                Action::MkdirRemote { rel: "new".into() },
                moved("old/a.txt", "new/a.txt"),
                delete("old")
            ]
        );
    }

    #[test]
    fn nothing_is_moved_without_a_complete_listing() {
        let actions = reconcile(
            &[loc("b.txt", 5, 100, 7)],
            &[rem("a.txt", "e", None)],
            &[dbi("a.txt", 5, 100, 7)],
            false,
            Default::default(),
        );
        assert_eq!(actions, [upload("b.txt")]);
    }

    /// What `reconcile` plans, with server renames found and excluded by plain
    /// searches: the reference its lookups have to agree with, order included.
    fn slow_plan(
        local: &[LocalEntry],
        remote: &[RemoteEntry],
        journal: &[DbEntry],
        complete: bool,
        policy: crate::ConflictPolicy,
    ) -> Vec<Action> {
        // Without file ids nothing counts as renamed on the server.
        let mut anonymous = remote.to_vec();
        anonymous.iter_mut().for_each(|r| r.fileid = None);
        let mut actions = reconcile(local, &anonymous, journal, complete, policy);

        let loc: BTreeMap<&str, &LocalEntry> = local.iter().map(|e| (e.rel.as_str(), e)).collect();
        let (mut moves, mut recreate) = (Vec::new(), Vec::new());
        for r in remote.iter().filter(|r| complete && !r.is_dir) {
            let Some(old) = journal
                .iter()
                .rev()
                .find(|j| r.fileid.is_some() && j.fileid == r.fileid)
            else {
                continue;
            };
            if old.path == r.path || remote.iter().any(|o| o.path == old.path) {
                continue;
            }
            let Some(l) = local.iter().find(|l| l.rel == old.path) else {
                continue;
            };
            if local.iter().any(|o| o.rel == r.path) || shadowed_by_local_file(&r.path, &loc) {
                if l.is_dir || l.size != old.size || l.mtime != old.mtime {
                    let mut path = old.path.as_str();
                    recreate.push(path);
                    while let Some((dir, _)) = path.rsplit_once('/') {
                        recreate.push(dir);
                        path = dir;
                    }
                }
                continue;
            }
            moves.push((old.path.clone(), r.path.clone()));
        }

        actions.retain(|a| {
            matches!(a, Action::MoveRemote { .. })
                || !moves
                    .iter()
                    .any(|(from, to)| a.rel() == from || a.rel() == to)
        });
        for action in &mut actions {
            if let Action::DeleteLocal { rel } = action {
                if recreate.contains(&rel.as_str()) {
                    let rel = rel.clone();
                    *action = if local.iter().any(|l| l.rel == rel && l.is_dir) {
                        Action::MkdirRemote { rel }
                    } else {
                        Action::Upload { rel }
                    };
                }
            }
        }
        let mut planned: Vec<Action> = moves
            .into_iter()
            .map(|(from, to)| Action::MoveLocal { from, to })
            .collect();
        planned.append(&mut actions);
        sort_plan(&mut planned);
        planned
    }

    type Tree = (Vec<LocalEntry>, Vec<RemoteEntry>, Vec<DbEntry>);

    /// A synchronized tree where each side then renames, edits, deletes and
    /// adds files, taking names from a pool small enough to collide: chains,
    /// swaps and renames onto names that are or were taken.
    fn shuffled_tree(seed: u64) -> Tree {
        const NAMES: [&str; 10] = [
            "a", "b", "c", "d/a", "d/b", "d/s/c", "e/a", "e/b", "f/a", "f/s/b",
        ];
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut roll = move |sides: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % sides
        };
        let mut local: BTreeMap<String, LocalEntry> = BTreeMap::new();
        let mut remote: BTreeMap<String, RemoteEntry> = BTreeMap::new();
        let mut journal: BTreeMap<String, DbEntry> = BTreeMap::new();
        for (i, name) in NAMES.iter().enumerate() {
            if roll(3) == 0 {
                continue;
            }
            let (id, inode) = (format!("id{i}"), i as u64 + 1);
            journal.insert(name.to_string(), {
                let mut entry = db(name, 10, 100, &id, Some(&id));
                entry.inode = inode;
                entry
            });
            let here = match roll(5) {
                0 => None,
                1 => Some(loc(name, 11, 200, inode)),
                2 => Some(loc(NAMES[roll(10) as usize], 10, 100, inode)),
                _ => Some(loc(name, 10, 100, inode)),
            };
            if let Some(l) = here {
                local.insert(l.rel.clone(), l);
            }
            let there = match roll(6) {
                0 => None,
                1 => Some(rem(name, "edited", Some(&id))),
                2 | 3 => Some(rem(NAMES[roll(10) as usize], &id, Some(&id))),
                4 => Some(rem(NAMES[roll(10) as usize], "edited", Some(&id))),
                _ => Some(rem(name, &id, Some(&id))),
            };
            if let Some(r) = there {
                remote.entry(r.path.clone()).or_insert(r);
            }
        }
        for (i, name) in NAMES.iter().enumerate() {
            if roll(10) == 0 {
                local
                    .entry(name.to_string())
                    .or_insert_with(|| loc(name, 12, 300, 100 + i as u64));
            }
            if roll(10) == 0 {
                remote
                    .entry(name.to_string())
                    .or_insert_with(|| rem(name, "new", Some(&format!("new{i}"))));
            }
        }
        // The folders each side holds its files in.
        let dirs_of = |paths: Vec<&String>| -> Vec<String> {
            paths
                .into_iter()
                .flat_map(|p| p.match_indices('/').map(|(end, _)| p[..end].to_string()))
                .collect()
        };
        for dir in dirs_of(journal.keys().collect()) {
            let mut entry = db(&dir, 0, 0, "", None);
            entry.is_dir = true;
            journal.insert(dir.clone(), entry);
            if roll(2) == 0 {
                local.entry(dir.clone()).or_insert_with(|| ldir(&dir));
            }
        }
        for dir in dirs_of(local.keys().collect()) {
            local.insert(dir.clone(), ldir(&dir));
        }
        for dir in dirs_of(remote.keys().collect()) {
            remote.insert(dir.clone(), rdir(&dir));
        }
        (
            local.into_values().collect(),
            remote.into_values().collect(),
            journal.into_values().collect(),
        )
    }

    #[test]
    fn server_renames_are_planned_as_the_plain_search_does() {
        let renamed = |from: &[&str], to: &[&str], here: &[&str]| -> Tree {
            let id = |i: usize| format!("id{i}");
            (
                here.iter().map(|p| loc(p, 10, 100, 1)).collect(),
                to.iter()
                    .enumerate()
                    .map(|(i, p)| rem(p, "e", Some(&id(i))))
                    .collect(),
                from.iter()
                    .enumerate()
                    .map(|(i, p)| db(p, 10, 100, "e", Some(&id(i))))
                    .collect(),
            )
        };
        let mut edited = renamed(&["a"], &["b"], &["a"]);
        edited.0[0].size = 11;
        let mut onto_taken = renamed(&["d/a"], &["b"], &["d/a", "b"]);
        onto_taken.0[0].size = 11;
        onto_taken.0.push(ldir("d"));
        let mut cases = vec![
            // A chain, a swap, a name that existed and a folder.
            renamed(&["a", "b"], &["b", "c"], &["a", "b"]),
            renamed(&["a", "b"], &["b", "a"], &["a", "b"]),
            renamed(&["a", "b"], &["b"], &["a", "b"]),
            renamed(&["d/a", "d/s/b"], &["e/a", "e/s/b"], &["d/a", "d/s/b"]),
            edited,
            onto_taken,
        ];
        cases.extend((0..5_000).map(shuffled_tree));

        let (mut moved, mut kept) = (0, 0);
        for (case, (local, remote, journal)) in cases.iter().enumerate() {
            for complete in [true, false] {
                for policy in [
                    crate::ConflictPolicy::KeepBoth,
                    crate::ConflictPolicy::KeepNewest,
                ] {
                    let plan = reconcile(local, remote, journal, complete, policy);
                    assert_eq!(
                        plan,
                        slow_plan(local, remote, journal, complete, policy),
                        "case {case}: {local:?} {remote:?} {journal:?}"
                    );
                    moved += plan
                        .iter()
                        .filter(|a| matches!(a, Action::MoveLocal { .. }))
                        .count();
                    kept +=
                        usize::from(plan.iter().any(|a| matches!(a, Action::MoveRemote { .. })));
                }
            }
        }
        assert!(moved > 1_000 && kept > 100, "{moved} {kept}");
    }

    /// Looking each path up in the renames one by one took minutes at this
    /// size. The limit is many times what the lookups need unoptimized.
    #[test]
    fn planning_many_server_renames_does_not_grow_with_their_square() {
        const FILES: usize = 100_000;
        let old: Vec<String> = (0..FILES).map(|n| format!("old{n}")).collect();
        let local: Vec<_> = old.iter().map(|p| loc(p, 10, 100, 1)).collect();
        let journal: Vec<_> = (old.iter().enumerate())
            .map(|(n, p)| db(p, 10, 100, "e", Some(&n.to_string())))
            .collect();
        let remote: Vec<_> = (0..FILES)
            .map(|n| rem(&format!("new{n}"), "e", Some(&n.to_string())))
            .collect();

        let started = std::time::Instant::now();
        let actions = plan(&local, &remote, &journal);

        let took = started.elapsed();
        assert_eq!(actions.len(), FILES);
        assert!(took.as_secs() < 60, "{took:?}");
    }

    /// The engine asks for one DELETE per folder only if the folder comes
    /// before what it holds, with other names sorting in between.
    #[test]
    fn a_folder_is_deleted_on_the_server_before_what_it_holds() {
        let names = [
            "a", "a b", "a-b", "a.b", "a/b", "a/b-c", "a/b/c", "a0", "a-b/c",
        ];
        for turn in 0..names.len() {
            let mut names = names;
            names.rotate_left(turn);
            for reversed in [false, true] {
                if reversed {
                    names.reverse();
                }
                let mut plan: Vec<Action> = names.iter().map(|name| delete(name)).collect();
                sort_plan(&mut plan);
                for (at, action) in plan.iter().enumerate() {
                    let below = format!("{}/", action.rel());
                    assert!(
                        !plan[..at].iter().any(|a| a.rel().starts_with(&below)),
                        "{plan:?}"
                    );
                }
            }
        }
    }
}
