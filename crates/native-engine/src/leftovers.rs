//! The temporary files of downloads that nothing will finish (#452).
//!
//! Removing one takes proof that this engine made it: the journal noted the
//! download before it started, and the version marker next to the part holds
//! the version noted there. A name alone proves nothing.

use crate::db::StateDb;
use crate::http::HttpClient;
use crate::http::RemoteEntry;
use crate::reconcile::Action;
use crate::transfer::{sha1_hex_bytes, temp_path};
use crate::{EngineConfig, Error, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// `meta` key with the partial downloads the user was already told about.
const TOLD: &str = "told_leftovers";

/// What a download keeps on disk, after the name of its part file, in the
/// order it is removed: the proof goes last, so that an interrupted removal
/// can be finished later.
const SUFFIXES: [&str; 3] = ["", ".ranges", ".etag"];

fn split(rel: &str) -> (&str, &str) {
    rel.rsplit_once('/').unwrap_or(("", rel))
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn temp_name(name: &str) -> String {
    temp_path(Path::new(name))
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn temp_rel(rel: &str) -> String {
    let (dir, name) = split(rel);
    join(dir, &temp_name(name))
}

/// Whether `name` is one only the engine gives: see [`temp_path`].
fn is_own_name(name: &str) -> bool {
    name.strip_prefix(".nextsync-")
        .and_then(|rest| rest.strip_suffix(".part"))
        .is_some_and(|hash| hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether `rel` is reached through real folders only.
fn reachable(root: &Path, rel: &str) -> bool {
    rel.match_indices('/').all(|(end, _)| {
        std::fs::symlink_metadata(root.join(&rel[..end])).is_ok_and(|meta| meta.is_dir())
    })
}

fn is_file(root: &Path, rel: &str) -> bool {
    std::fs::symlink_metadata(root.join(rel)).is_ok_and(|meta| meta.is_file())
}

fn present(root: &Path, part: &str) -> bool {
    reachable(root, part)
        && SUFFIXES
            .iter()
            .any(|suffix| is_file(root, &format!("{part}{suffix}")))
}

/// The version the part was started from.
fn version(root: &Path, part: &str) -> Option<String> {
    let marker = format!("{part}.etag");
    (reachable(root, part) && is_file(root, &marker))
        .then(|| std::fs::read_to_string(root.join(marker)).ok())
        .flatten()
}

/// Whether `versions`, as noted, include the one a part was started from.
fn started(versions: &str, found: &str) -> bool {
    versions.split('\n').any(|version| version == found)
}

fn remove_part(root: &Path, part: &str, mut remove: impl FnMut(&Path) -> std::io::Result<()>) {
    for suffix in SUFFIXES {
        let file = format!("{part}{suffix}");
        if is_file(root, &file) {
            if let Err(e) = remove(&root.join(&file)) {
                log::warn!("{file}: {e}");
                return;
            }
        }
    }
}

/// Remove the engine's partial downloads in `dir`, a folder the server
/// deleted, with the same proof as [`retire`]. Anything else stays, and so
/// does the folder then (#432).
pub(crate) fn discard_in(db: &StateDb, root: &Path, dir: &str) -> Result<()> {
    for (rel, versions) in db.parts()? {
        if split(&rel).0 != dir {
            continue;
        }
        let part = temp_rel(&rel);
        if version(root, &part).is_some_and(|found| started(&versions, &found)) {
            remove_part(root, &part, |file| std::fs::remove_file(file));
        }
    }
    Ok(())
}

/// Note the downloads of `plan` before any of them writes a byte.
pub(crate) fn note(
    db: &StateDb,
    root: &Path,
    plan: &[Action],
    remote: &BTreeMap<&str, &RemoteEntry>,
) -> Result<()> {
    let noted = db.parts()?;
    for action in plan {
        let (Action::Download { rel, .. } | Action::Conflict { rel }) = action else {
            continue;
        };
        let Some(entry) = remote.get(rel.as_str()).filter(|entry| !entry.is_dir) else {
            continue;
        };
        let mut versions = entry.etag.clone();
        // The download may be cancelled before it replaces what an earlier
        // one left here, which is still ours then.
        if let Some(kept) = version(root, &temp_rel(rel)) {
            if kept != entry.etag && noted.get(rel).is_some_and(|old| started(old, &kept)) {
                versions = format!("{versions}\n{kept}");
            }
        }
        db.note_part(rel, &versions)?;
    }
    Ok(())
}

/// What looks abandoned and cannot be proven to be ours.
#[derive(Default)]
pub(crate) struct Notice {
    /// The ones not told about before.
    pub names: Vec<String>,
    told: String,
}

impl Notice {
    /// Only once a run has ended well enough to show `names`: one that fails
    /// shows nothing, and they would never be named again.
    pub fn remember(&self, db: &StateDb) -> Result<()> {
        if db.get_meta(TOLD)?.unwrap_or_default() != self.told {
            db.set_meta(TOLD, &self.told)?;
        }
        Ok(())
    }
}

pub(crate) struct Server<'a> {
    pub http: &'a HttpClient,
    pub url: &'a dyn Fn(&str) -> String,
    pub listed: &'a BTreeMap<&'a str, &'a RemoteEntry>,
}

impl Server<'_> {
    /// Whether the file is certainly not going to be downloaded. The listing
    /// may come from the journal, which lacks a file that never arrived, so
    /// the server is asked. Anything but "not found" says nothing.
    fn gone(&self, rel: &str, cfg: &EngineConfig) -> bool {
        if self.listed.contains_key(rel) {
            return false;
        }
        crate::local::ignored(rel, false, cfg)
            || matches!(
                self.http.propfind(&(self.url)(rel), "0"),
                Err(Error::NotFound(_))
            )
    }

    /// The same for a part of the engine, of whose file only a hash is left.
    fn nothing_for(&self, dir: &str, part: &str) -> bool {
        match self.http.propfind(&(self.url)(dir), "1") {
            Ok(entries) => !entries.iter().any(|e| temp_name(&e.path) == part),
            Err(e) => matches!(e, Error::NotFound(_)),
        }
    }
}

/// Remove the partial downloads of this engine whose file is gone from the
/// server. `markers` are the version markers the local scan saw.
pub(crate) fn retire(
    db: &StateDb,
    cfg: &EngineConfig,
    markers: &[String],
    server: &Server<'_>,
) -> Result<Notice> {
    let root = cfg.local_root.as_path();
    let noted = db.parts()?;
    // Where each noted download keeps its part.
    let places: BTreeMap<String, &str> = noted
        .keys()
        .map(|rel| (temp_rel(rel), rel.as_str()))
        .collect();
    let parts: BTreeSet<String> = places
        .keys()
        .cloned()
        .chain(
            markers
                .iter()
                .filter_map(|marker| marker.strip_suffix(".etag"))
                .map(str::to_string),
        )
        .collect();
    let told = db.get_meta(TOLD)?.unwrap_or_default();
    let mut still_told = Vec::new();
    let mut news = Vec::new();
    // Rows of the journal that some file on disk still needs.
    let mut needed: BTreeSet<&str> = BTreeSet::new();
    for part in &parts {
        if !present(root, part) {
            continue;
        }
        let (dir, name) = split(part);
        let found = version(root, part);
        let here = places.get(part).copied();
        needed.extend(here);
        // Only at the very path noted: anywhere else, a part with the same
        // name and version may be a copy the user made.
        let owner = here.filter(|rel| {
            found
                .as_deref()
                .zip(noted.get(*rel))
                .is_some_and(|(found, versions)| started(versions, found))
        });
        if let Some(rel) = owner {
            if server.gone(rel, cfg) {
                remove_part(root, part, |file| std::fs::remove_file(file));
            }
            continue;
        }
        // Without the marker it may be anything.
        if found.is_none() {
            continue;
        }
        let key = sha1_hex_bytes(part.as_bytes());
        if told.split(' ').any(|old| old == key) {
            still_told.push(key);
            continue;
        }
        let abandoned = if is_own_name(name) {
            server.nothing_for(dir, name)
        } else {
            name.strip_suffix(".part")
                .is_some_and(|file| server.gone(&join(dir, file), cfg))
        };
        if abandoned {
            still_told.push(key);
            news.push(part.clone());
        }
    }
    for rel in noted.keys().filter(|rel| !needed.contains(rel.as_str())) {
        db.forget_part(rel)?;
    }
    Ok(Notice {
        names: news,
        told: still_told.join(" "),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_goes_last_and_stays_when_something_else_cannot_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        for suffix in SUFFIXES {
            std::fs::write(dir.path().join(format!("p{suffix}")), "x").unwrap();
        }
        let mut tried = Vec::new();
        let mut remove = |refused: &str| {
            tried.clear();
            remove_part(dir.path(), "p", |file| {
                let name = file.file_name().unwrap().to_string_lossy().into_owned();
                tried.push(name.clone());
                if name == refused {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            });
            tried.clone()
        };

        assert_eq!(remove(""), ["p", "p.ranges", "p.etag"]);
        assert_eq!(remove("p"), ["p"]);
        assert_eq!(remove("p.ranges"), ["p", "p.ranges"]);
    }

    /// A run may be cancelled, or killed, between the note and the download.
    #[test]
    fn a_new_note_still_covers_the_part_an_earlier_one_left() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = StateDb::open(&root.join("journal.db")).unwrap();
        let marker = format!("{}.etag", temp_path(&root.join("a")).display());
        std::fs::write(&marker, "e1").unwrap();
        db.note_part("a", "e1").unwrap();
        let entry = RemoteEntry {
            path: "a".into(),
            is_dir: false,
            size: 1,
            etag: "e2".into(),
            fileid: None,
            mtime: None,
            checksum: None,
        };
        let remote = BTreeMap::from([("a", &entry)]);
        let plan = [Action::Conflict { rel: "a".into() }];

        note(&db, root, &plan, &remote).unwrap();
        assert_eq!(db.parts().unwrap()["a"], "e2\ne1");

        // A version nothing here was started from is not kept.
        std::fs::write(&marker, "theirs").unwrap();
        note(&db, root, &plan, &remote).unwrap();
        assert_eq!(db.parts().unwrap()["a"], "e2");
    }
}
