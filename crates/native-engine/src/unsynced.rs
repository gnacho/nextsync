//! Entries the server has and this system cannot hold: a backslash is a legal
//! name there and not here (#389). They are never listed, so the deletions that
//! would lose them, or mistake them for deleted, are left out of the plan.

use crate::db::DbEntry;
use crate::reconcile::Action;
use std::collections::{BTreeSet, HashSet};

pub(crate) struct Rejected {
    pub path: String,
    pub is_dir: bool,
    pub fileid: Option<String>,
}

/// Returns the plan and the paths deleted on the server that are kept here.
pub(crate) fn hold_deletions(
    plan: Vec<Action>,
    rejected: &[Rejected],
    journal: &[DbEntry],
) -> (Vec<Action>, Vec<String>) {
    if rejected.is_empty() {
        return (plan, Vec::new());
    }
    // Anything may have been moved into a folder that cannot be listed.
    let hold_all = rejected.iter().any(|r| r.is_dir || r.fileid.is_none());
    // Synchronized files that now carry one of these names.
    let ids: HashSet<&str> = rejected
        .iter()
        .filter_map(|r| r.fileid.as_deref())
        .collect();
    let renamed: BTreeSet<&str> = journal
        .iter()
        .filter(|e| e.fileid.as_deref().is_some_and(|id| ids.contains(id)))
        .map(|e| e.path.as_str())
        .collect();
    let within = |path: &str, dir: &str| {
        path.strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    let mut held = Vec::new();
    let plan = plan
        .into_iter()
        .filter(|action| match action {
            Action::DeleteLocal { rel } => {
                let keep = hold_all || renamed.iter().any(|p| *p == rel || within(p, rel));
                if keep {
                    held.push(rel.clone());
                }
                !keep
            }
            // A recursive DELETE would take what was never shown here.
            Action::DeleteRemote { rel } => !rejected.iter().any(|r| within(&r.path, rel)),
            _ => true,
        })
        .collect();
    (plan, held)
}
