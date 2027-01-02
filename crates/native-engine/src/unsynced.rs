//! Entries the server has and this system cannot hold: a backslash is a legal
//! name there and not here (#389). They are never listed, so the deletions that
//! would lose them, or mistake them for deleted, are left out of the plan.

use crate::db::DbEntry;
use crate::reconcile::Action;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct Rejected {
    pub path: String,
    pub is_dir: bool,
    pub fileid: Option<String>,
    /// Hidden or excluded: it would not be synchronized anyway.
    pub ignored: bool,
}

pub(crate) struct Held {
    pub plan: Vec<Action>,
    /// Paths deleted on the server that are kept here.
    pub kept: Vec<String>,
    /// The entries that kept a deletion from being applied.
    pub held_by: Vec<String>,
}

pub(crate) fn within(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/'))
}

pub(crate) fn hold_deletions(
    plan: Vec<Action>,
    rejected: &[Rejected],
    journal: &[DbEntry],
) -> Held {
    // Anything may have been moved into a folder that cannot be listed, unless
    // it is one that would be ignored with everything in it.
    let blind: Vec<&str> = rejected
        .iter()
        .filter(|r| !r.ignored && (r.is_dir || r.fileid.is_none()))
        .map(|r| r.path.as_str())
        .collect();
    // Synchronized files that now carry one of these names.
    let renamed: BTreeMap<&str, &str> = journal
        .iter()
        .filter_map(|e| {
            let id = e.fileid.as_deref()?;
            let now = rejected.iter().find(|r| r.fileid.as_deref() == Some(id))?;
            Some((e.path.as_str(), now.path.as_str()))
        })
        .collect();
    let mut kept = Vec::new();
    let mut held_by = BTreeSet::new();
    let plan = plan
        .into_iter()
        .filter(|action| match action {
            Action::DeleteLocal { rel } => {
                let causes: Vec<&str> = renamed
                    .iter()
                    .filter(|(old, _)| **old == rel.as_str() || within(old, rel))
                    .map(|(_, now)| *now)
                    .chain(blind.iter().copied())
                    .collect();
                let keep = !causes.is_empty();
                if keep {
                    kept.push(rel.clone());
                    held_by.extend(causes.into_iter().map(str::to_string));
                }
                !keep
            }
            // A recursive DELETE would take what was never shown here.
            Action::DeleteRemote { rel } => {
                let inside: Vec<&Rejected> =
                    rejected.iter().filter(|r| within(&r.path, rel)).collect();
                held_by.extend(inside.iter().map(|r| r.path.clone()));
                inside.is_empty()
            }
            _ => true,
        })
        .collect();
    Held {
        plan,
        kept,
        held_by: held_by.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejected_file_without_an_id_holds_every_server_deletion() {
        let rejected = [Rejected {
            path: "docs/x\\y".into(),
            is_dir: false,
            fileid: None,
            ignored: false,
        }];
        let plan = vec![Action::DeleteLocal {
            rel: "other.txt".into(),
        }];
        let held = hold_deletions(plan, &rejected, &[]);
        assert!(held.plan.is_empty());
        assert_eq!(held.held_by, ["docs/x\\y"]);
    }
}
