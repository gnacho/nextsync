//! Local files and folders whose name cannot travel to the server (#451): a
//! name that is not UTF-8, which WebDAV has no way to write, and one with a
//! backslash, which both servers and the other systems take for a separator.
//!
//! They are left out of the sync but they exist. A synchronized file that got
//! such a name must not be read as deleted.

use crate::db::DbEntry;
use crate::reconcile::Action;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Whether a file or folder with this name can be synchronized.
pub fn can_travel(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| !name.contains('\\'))
}

/// A file or folder that is left out, and what identifies it whatever its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trace {
    /// Stands for its path, see [`key`].
    pub key: String,
    pub is_dir: bool,
    pub inode: u64,
    pub size: u64,
    pub mtime: i64,
}

/// Tells a path below the synchronized folder from any other one, also when it
/// is not text.
pub fn key(below_root: &Path) -> String {
    short_hash(below_root.as_os_str().as_bytes())
}

/// An entry that is left out because of its own name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unsynced {
    /// Its path in a form that can be shown.
    pub shown: String,
    /// The entry itself first, then everything below it.
    pub traces: Vec<Trace>,
}

impl Unsynced {
    /// Changes when the user has to be told again. What happens inside a
    /// folder does not count, and neither does its date, which moves with it.
    fn version(&self) -> String {
        let own = &self.traces[0];
        let version = if own.is_dir {
            format!("{}|dir|{}", self.shown, own.inode)
        } else {
            format!("{}|{}|{}", self.shown, own.size, own.mtime)
        };
        short_hash(version.as_bytes())
    }
}

/// `path` with every byte that is not text as `\xF1`, and line breaks and the
/// like escaped, so that it fits in one line of the activity log.
pub(crate) fn shown(path: &Path) -> String {
    let mut text = String::new();
    for chunk in path.as_os_str().as_bytes().utf8_chunks() {
        for c in chunk.valid().chars() {
            if c.is_control() {
                text.extend(c.escape_default());
            } else {
                text.push(c);
            }
        }
        for byte in chunk.invalid() {
            text.push_str(&format!("\\x{byte:02X}"));
        }
    }
    text
}

/// `meta` key for [`Memory`].
pub(crate) const MEMORY: &str = "held_by_local_name";

/// What a name that cannot travel stood for when it was last seen.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Holder {
    key: String,
    is_dir: bool,
    inode: u64,
    size: u64,
}

impl Holder {
    fn of(trace: &Trace) -> Self {
        Self {
            key: trace.key.clone(),
            is_dir: trace.is_dir,
            inode: trace.inode,
            size: trace.size,
        }
    }
}

/// Journal paths that stay on the server while any of `by` is here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Hold {
    by: BTreeSet<Holder>,
    paths: BTreeSet<String>,
}

/// Which synchronized paths are still here under a name that cannot travel.
///
/// It is stored, because an editor that saves through a temporary file leaves
/// nothing to recognize the old one by. It holds only paths of the journal that
/// are missing here, so it goes away with them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    holds: Vec<Hold>,
    /// Every such name while there are holds, and whether it came after them.
    seen: BTreeMap<String, bool>,
    /// The journal was damaged and does not say what was held.
    #[serde(skip)]
    lost: bool,
}

impl Memory {
    pub(crate) fn read(stored: Option<&str>, rebuilt: bool) -> Self {
        let lost = Self {
            lost: true,
            ..Self::default()
        };
        match stored {
            Some(text) => serde_json::from_str(text).unwrap_or(lost),
            None if rebuilt => lost,
            None => Self::default(),
        }
    }

    pub(crate) fn text(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|e| Error::Journal(e.to_string()))
    }

    pub fn paths(&self) -> BTreeSet<&str> {
        let paths = self.holds.iter().flat_map(|hold| &hold.paths);
        paths.map(String::as_str).collect()
    }

    /// What is held now that `traces` are here. `missing` tells whether a path
    /// of the journal is not here under its own name.
    ///
    /// A path that was held stays so while the name that held it exists,
    /// whatever happened to that file. Otherwise the inode is enough, because
    /// it may have been edited since. A copy has one the journal does not know,
    /// so then the same size and date count. A folder is here with everything
    /// that was in it. In doubt the server keeps its file: the user is told
    /// about the name, and a deletion that was meant is applied once that entry
    /// is renamed or gone.
    pub fn update<'a>(
        &self,
        traces: impl IntoIterator<Item = &'a Trace>,
        journal: &BTreeMap<&str, &DbEntry>,
        missing: impl Fn(&str) -> bool,
    ) -> Self {
        let traces: BTreeMap<&str, &Trace> =
            traces.into_iter().map(|t| (t.key.as_str(), t)).collect();
        if traces.is_empty() {
            return Self::default();
        }
        let known: HashSet<u64> = journal.values().map(|row| row.inode).collect();
        // Each set is stored once, however many paths it holds.
        let mut sets = Sets::default();
        let mut inodes = HashMap::new();
        let mut versions = HashMap::new();
        let mut later = HashMap::new();
        let mut appeared = HashMap::new();
        let mut all = None;
        let held_before = !self.holds.is_empty();
        for trace in traces.values() {
            if trace.inode != 0 {
                sets.add(&mut inodes, (trace.is_dir, trace.inode), trace);
            }
            let sized = !trace.is_dir && trace.size > 0;
            if sized && !known.contains(&trace.inode) {
                sets.add(&mut versions, (trace.size, trace.mtime), trace);
            }
            let seen = self.seen.get(&trace.key);
            if held_before && seen.is_none() {
                sets.add(&mut appeared, trace.is_dir, trace);
            }
            if held_before && sized && seen.copied().unwrap_or(true) {
                sets.add(&mut later, trace.size, trace);
            }
            if self.lost {
                sets.add_to(&mut all, trace);
            }
        }
        let mut before: HashMap<&str, usize> = HashMap::new();
        for hold in &self.holds {
            let here: BTreeSet<Holder> = hold
                .by
                .iter()
                .filter_map(|holder| traces.get(holder.key.as_str()))
                .map(|trace| Holder::of(trace))
                .collect();
            let set = if here.is_empty() {
                // Renamed or copied to another name of this kind: by its inode
                // or its size, or else any that was not here the last time.
                let same = |h: &Holder| inodes.get(&(h.is_dir, h.inode)).copied();
                let copy = |h: &Holder| later.get(&h.size).filter(|_| !h.is_dir).copied();
                let new = |h: &Holder| appeared.get(&h.is_dir).copied();
                let by = || hold.by.iter();
                by().find_map(same)
                    .or_else(|| by().find_map(copy))
                    .or_else(|| by().find_map(new))
            } else {
                Some(sets.push(here))
            };
            if let Some(set) = set {
                before.extend(hold.paths.iter().map(|path| (path.as_str(), set)));
            }
        }
        let mut holds: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
        let mut folders: HashMap<&str, usize> = HashMap::new();
        // The journal is sorted, so a folder comes before what is in it.
        for (path, row) in journal {
            let version = || versions.get(&(row.size, row.mtime)).filter(|_| !row.is_dir);
            let set = before
                .get(path)
                .or_else(|| ancestors(path).find_map(|dir| folders.get(dir)))
                .or_else(|| inodes.get(&(row.is_dir, row.inode)))
                .or_else(version)
                .or(all.as_ref())
                .copied();
            let Some(set) = set else { continue };
            let gone = missing(path);
            // One that is here only speaks for its content if it was moved.
            if row.is_dir && (gone || Some(set) != all) {
                folders.insert(path, set);
            }
            if gone {
                holds.entry(set).or_default().insert(path.to_string());
            }
        }
        let seen = if holds.is_empty() {
            BTreeMap::new()
        } else {
            let after = |key: &str| self.seen.get(key).copied().unwrap_or(held_before);
            let keys = traces.keys();
            keys.map(|key| (key.to_string(), after(key))).collect()
        };
        let holds = holds
            .into_iter()
            .map(|(set, paths)| Hold {
                by: std::mem::take(&mut sets.0[set]),
                paths,
            })
            .collect();
        Self {
            holds,
            seen,
            lost: false,
        }
    }

    /// For a run that was refused: the names that are gone may come back, as
    /// when a disk was not mounted, so what they held is not released.
    pub(crate) fn keeping(mut self, before: &Self) -> Self {
        let now: BTreeSet<String> = self.paths().into_iter().map(str::to_string).collect();
        for hold in &before.holds {
            let mut hold = hold.clone();
            hold.paths.retain(|path| !now.contains(path));
            if !hold.paths.is_empty() {
                self.holds.push(hold);
            }
        }
        self.seen.extend(before.seen.clone());
        self
    }

    /// The names that keep each of `held` on the server.
    fn holding(&self, unsynced: &[Unsynced], held: &[String]) -> BTreeMap<String, String> {
        let mut entry_of: HashMap<&str, &str> = HashMap::new();
        for entry in unsynced {
            for trace in &entry.traces {
                entry_of.insert(&trace.key, &entry.shown);
            }
        }
        let held: HashSet<&str> = held.iter().map(String::as_str).collect();
        let mut names: BTreeMap<String, String> = BTreeMap::new();
        for hold in &self.holds {
            let mut paths = String::new();
            for path in hold
                .paths
                .iter()
                .filter(|path| held.contains(path.as_str()))
            {
                paths.push_str(path);
                paths.push('\0');
            }
            if paths.is_empty() {
                continue;
            }
            let entries: BTreeSet<&str> = hold
                .by
                .iter()
                .filter_map(|holder| entry_of.get(holder.key.as_str()).copied())
                .collect();
            for entry in entries {
                names.entry(entry.to_string()).or_default().push_str(&paths);
            }
        }
        names
    }
}

/// Sets of holders, named by their place.
#[derive(Default)]
struct Sets(Vec<BTreeSet<Holder>>);

impl Sets {
    fn push(&mut self, set: BTreeSet<Holder>) -> usize {
        self.0.push(set);
        self.0.len() - 1
    }

    fn add<K: std::hash::Hash + Eq>(
        &mut self,
        places: &mut HashMap<K, usize>,
        key: K,
        trace: &Trace,
    ) {
        let place = *places
            .entry(key)
            .or_insert_with(|| self.push(BTreeSet::new()));
        self.0[place].insert(Holder::of(trace));
    }

    fn add_to(&mut self, place: &mut Option<usize>, trace: &Trace) {
        let place = *place.get_or_insert_with(|| self.push(BTreeSet::new()));
        self.0[place].insert(Holder::of(trace));
    }
}

/// Takes out of `plan` the server deletions of what is still here under a name
/// that cannot travel, and of the folders above it. Returns their paths too.
pub(crate) fn hold_deletions(plan: Vec<Action>, memory: &Memory) -> (Vec<Action>, Vec<String>) {
    let here = memory.paths();
    let above: HashSet<&str> = here.iter().flat_map(|path| ancestors(path)).collect();
    let mut held = Vec::new();
    let plan = plan
        .into_iter()
        .filter(|action| match action {
            Action::DeleteRemote { rel }
                if here.contains(rel.as_str()) || above.contains(rel.as_str()) =>
            {
                held.push(rel.clone());
                false
            }
            _ => true,
        })
        .collect();
    (plan, held)
}

fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(end, _)| &path[..end])
}

/// What the user has not been told about yet.
pub(crate) struct News {
    pub names: Vec<String>,
    /// Those that keep a deletion from being applied.
    pub holding: Vec<String>,
    /// What to store so that the next run does not repeat them.
    pub told: String,
}

/// `held` are the deletions that were taken out of the plan, and `told` is what
/// the last run stored.
pub(crate) fn news(unsynced: &[Unsynced], memory: &Memory, held: &[String], told: &str) -> News {
    let before: HashSet<&str> = told.split(' ').collect();
    let mut told = Vec::new();
    let mut fresh = |version: String| {
        let fresh = !before.contains(version.as_str());
        told.push(version);
        fresh
    };
    let names = unsynced
        .iter()
        .filter(|entry| fresh(entry.version()))
        .map(|entry| entry.shown.clone())
        .collect();
    let holding = memory
        .holding(unsynced, held)
        .into_iter()
        .filter(|(name, paths)| fresh(short_hash(format!("{name}|holds|{paths}").as_bytes())))
        .map(|(name, _)| name)
        .collect();
    News {
        names,
        holding,
        told: told.join(" "),
    }
}

fn short_hash(data: &[u8]) -> String {
    crate::transfer::sha1_hex_bytes(data)[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_shown_in_one_readable_line() {
        let show = |bytes: &[u8]| shown(Path::new(OsStr::from_bytes(bytes)));
        assert_eq!(
            show(b"fotos/a\xf1o \xff\xfe.jpg"),
            "fotos/a\\xF1o \\xFF\\xFE.jpg"
        );
        assert_eq!(show("año\n\u{1b}[1m".as_bytes()), "año\\n\\u{1b}[1m");
        assert_eq!(show(b"a\\b"), "a\\b");
    }

    /// The server deletes a folder with everything in it.
    #[test]
    fn the_folders_above_what_is_held_stay_too() {
        let memory = Memory {
            holds: vec![Hold {
                paths: BTreeSet::from(["a/b/old.txt".to_string()]),
                ..Hold::default()
            }],
            ..Memory::default()
        };
        let plan = ["a", "a/b", "a/b/old.txt", "a/b/gone.txt", "a/bc"]
            .map(|rel| Action::DeleteRemote { rel: rel.into() });
        let (plan, held) = hold_deletions(plan.to_vec(), &memory);
        let left: Vec<&str> = plan.iter().map(Action::rel).collect();
        assert_eq!(left, ["a/b/gone.txt", "a/bc"]);
        assert_eq!(held, ["a", "a/b", "a/b/old.txt"]);
    }

    #[test]
    fn a_memory_that_cannot_be_read_is_not_an_empty_one() {
        assert!(!Memory::read(None, false).lost);
        assert!(!Memory::read(Some("{\"holds\":[],\"seen\":{}}"), true).lost);
        assert!(Memory::read(None, true).lost);
        assert!(Memory::read(Some("{\"holds\":"), false).lost);
    }

    #[test]
    fn only_text_without_backslashes_can_travel() {
        for (name, can) in [
            (&b"a.txt"[..], true),
            ("año \u{fffd}".as_bytes(), true),
            (b"a\xf1o", false),
            (b"a\\b", false),
        ] {
            assert_eq!(can_travel(OsStr::from_bytes(name)), can, "{name:?}");
        }
    }
}
