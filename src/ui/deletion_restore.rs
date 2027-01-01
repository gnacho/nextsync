//! Restore reviewed paths from local conflicted copies (issue #302).
//!
//! A file the server already dropped often survives on disk as the engine's
//! conflicted copy (`<name> (Nextcloud conflicted copy <date>)<ext>`). The
//! review offers this answer when at least one listed path has such a copy:
//! the newest copy is put back under the original name, unless something has
//! been written there in the meantime, and the folder is rescanned, so the
//! restored content goes back to the server on the next sync.
//!
//! Only local files are used: nothing is fetched from the Nextcloud versions
//! API (out of scope of the issue).

use std::io;
use std::path::Path;

use libadwaita::prelude::*;

use crate::core::conflict_files::ConflictFile;
use crate::core::scheduler::Scheduler;
use crate::storage::config::ConflictPolicy;
use crate::util::i18n::{plural, t};

/// How to put a copy back under `policy`. With "keep newest" a newer server
/// version replaces the restored file, so the copy has to stay on disk or its
/// content would be gone.
pub fn promotion(policy: ConflictPolicy) -> fn(&ConflictFile) -> bool {
    match policy {
        ConflictPolicy::KeepBoth => |copy| place(&copy.path, &copy.original_path).is_ok(),
        ConflictPolicy::KeepNewest => restore_keeping_copy,
    }
}

fn occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Move `from` to `to` without ever replacing what is there: the file may have
/// been written again since the review opened.
fn place(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::hard_link(from, to) {
        Ok(()) => std::fs::remove_file(from),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(error),
        // No hard links here (FAT and some network mounts).
        Err(_) if occupied(to) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(_) => std::fs::rename(from, to),
    }
}

/// Written aside, under a name the engine ignores: a copy cut short would
/// otherwise be the newest version of the file, and win.
fn restore_keeping_copy(conflict: &ConflictFile) -> bool {
    let mut aside = conflict.original_path.clone().into_os_string();
    aside.push(".restored.part");
    let restored = std::fs::copy(&conflict.path, &aside)
        .and_then(|_| {
            let modified = std::fs::metadata(&conflict.path)?.modified()?;
            // Not for writing: the copy may be read-only, and so is this one.
            std::fs::File::open(&aside)?.set_modified(modified)
        })
        .and_then(|()| place(Path::new(&aside), &conflict.original_path));
    if restored.is_err() {
        let _ = std::fs::remove_file(&aside);
    }
    restored.is_ok()
}

/// `promote` every copy whose file is still missing, off the UI thread, then rescan the folder. Returns
/// how many made it, or `None` when there is nothing to report.
pub async fn restore_copies(
    copies: Vec<ConflictFile>,
    promote: impl Fn(&ConflictFile) -> bool + Send + 'static,
    scheduler: Scheduler,
) -> Option<usize> {
    // The folder already says so.
    if scheduler.is_restoring() {
        return None;
    }
    // A file that is back keeps its journal entry, so it syncs as an edit.
    let copies: Vec<_> = copies
        .into_iter()
        .filter(|c| !occupied(&c.original_path))
        .collect();
    if copies.is_empty() {
        return Some(0);
    }
    let paths: Vec<_> = copies.iter().map(|c| c.original_path.clone()).collect();
    let Some(hold) = scheduler.forget_before_restoring(&paths) else {
        return Some(0);
    };
    let restored = gio::spawn_blocking(move || {
        let mut restored = 0usize;
        for conflict in &copies {
            if promote(conflict) {
                restored += 1;
            } else {
                eprintln!(
                    "restore: could not promote {} to {}",
                    conflict.path.display(),
                    conflict.original_path.display()
                );
            }
        }
        restored
    })
    .await;
    drop(hold);
    let restored = restored.ok()?;
    if restored > 0 {
        // Clears the alert and asks for a run.
        scheduler.restore_from_server();
    }
    Some(restored)
}

/// Restore the copies and report how many made it instead of claiming a
/// blanket success.
pub(crate) fn present_restore_copies(
    copies: Vec<ConflictFile>,
    policy: ConflictPolicy,
    scheduler: Scheduler,
    window: &libadwaita::ApplicationWindow,
) {
    if copies.is_empty() {
        return;
    }
    let total = copies.len();
    let rewritten = copies.iter().filter(|c| occupied(&c.original_path)).count();
    let window = window.clone();
    glib::spawn_future_local(async move {
        let Some(restored) = restore_copies(copies, promotion(policy), scheduler).await else {
            return;
        };
        let body = report(restored, total, rewritten);
        let dialog = libadwaita::AlertDialog::new(Some(t("Restored local copies")), Some(&body));
        dialog.add_response("close", t("Close"));
        dialog.set_default_response(Some("close"));
        crate::ui::main_window::MainWindow::present_modal_dialog(&dialog, &window);
    });
}

/// What to say after the promotion attempt: the restored count, and the
/// failures when the totals do not match. `rewritten` files were there again
/// and were left alone.
fn report(restored: usize, total: usize, rewritten: usize) -> String {
    let failed = total.saturating_sub(restored + rewritten);
    let mut body = if restored == 0 && failed == 0 {
        String::new()
    } else if restored == 0 {
        t("No file could be restored from its local conflicted copy.").to_string()
    } else {
        plural(
            restored as u64,
            t("1 file was restored from a local conflicted copy. If the server has another version, the restored one may end up as a conflicted copy again."),
            t("{count} files were restored from local conflicted copies. If the server has other versions, the restored ones may end up as conflicted copies again."),
        )
        .replacen("{count}", &restored.to_string(), 1)
    };
    if restored > 0 && failed > 0 {
        body.push(' ');
        body.push_str(
            &plural(
                failed as u64,
                t("1 copy could not be restored."),
                t("{count} copies could not be restored."),
            )
            .replacen("{count}", &failed.to_string(), 1),
        );
    }
    if rewritten > 0 {
        if !body.is_empty() {
            body.push(' ');
        }
        body.push_str(
            &t("Files written again in the meantime were left as they are, and their copies are still on disk: {count}.")
                .replacen("{count}", &rewritten.to_string(), 1),
        );
    }
    body
}

/// Label of the review answer, with the count of files it would restore.
pub(crate) fn restore_response_label(count: usize) -> String {
    plural(
        count as u64,
        t("Restore 1 file from its local conflicted copy"),
        t("Restore {count} files from local conflicted copies"),
    )
    .replacen("{count}", &count.to_string(), 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::i18n::{set_locale, Locale};

    fn english() {
        set_locale(Locale::English);
    }

    #[test]
    fn report_counts_restored_files() {
        english();
        assert_eq!(
            report(1, 1, 0),
            "1 file was restored from a local conflicted copy. If the server has another version, the restored one may end up as a conflicted copy again."
        );
        assert_eq!(
            report(3, 3, 0),
            "3 files were restored from local conflicted copies. If the server has other versions, the restored ones may end up as conflicted copies again."
        );
    }

    #[test]
    fn report_names_the_failures() {
        english();
        assert_eq!(
            report(2, 3, 0),
            "2 files were restored from local conflicted copies. If the server has other versions, the restored ones may end up as conflicted copies again. 1 copy could not be restored."
        );
        assert_eq!(
            report(0, 2, 0),
            "No file could be restored from its local conflicted copy."
        );
    }

    #[test]
    fn report_names_the_files_left_alone() {
        english();
        let left = "Files written again in the meantime were left as they are, and their copies are still on disk: 2.";
        assert_eq!(report(0, 2, 2), left);
        assert_eq!(report(1, 3, 2), format!("{} {left}", report(1, 1, 0)));
    }

    /// Issue #448: the list of copies is built while the file is missing, and
    /// the file may be written again before the button is pressed.
    #[test]
    fn restoring_never_replaces_a_file_that_is_back() {
        for policy in [ConflictPolicy::KeepBoth, ConflictPolicy::KeepNewest] {
            let dir = tempfile::tempdir().expect("tempdir");
            let name = "report (Nextcloud conflicted copy 2026-08-11 09-30-00).txt";
            std::fs::write(dir.path().join(name), "old copy").expect("write");
            let copy = crate::core::conflict_files::ConflictIndex::new(dir.path())
                .copies("report.txt")
                .remove(0);
            std::fs::write(&copy.original_path, "new content").expect("write");

            assert!(!promotion(policy)(&copy), "{policy:?}");

            let read = |path: &Path| std::fs::read_to_string(path).ok();
            assert_eq!(read(&copy.original_path).as_deref(), Some("new content"));
            assert_eq!(read(&copy.path).as_deref(), Some("old copy"));
            assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 2);
        }
    }

    #[test]
    fn response_label_is_plural() {
        english();
        assert_eq!(
            restore_response_label(1),
            "Restore 1 file from its local conflicted copy"
        );
        assert_eq!(
            restore_response_label(4),
            "Restore 4 files from local conflicted copies"
        );
    }
}
