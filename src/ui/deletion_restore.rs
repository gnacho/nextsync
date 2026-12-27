//! Restore reviewed paths from local conflicted copies (issue #302).
//!
//! A file the server already dropped often survives on disk as the engine's
//! conflicted copy (`<name> (Nextcloud conflicted copy <date>)<ext>`). The
//! review offers this answer when at least one listed path has such a copy:
//! the newest copy is promoted to the original name ([`promote_copy`]) and the
//! folder is rescanned, so the restored content goes back to the server on
//! the next sync.
//!
//! Only local files are used: nothing is fetched from the Nextcloud versions
//! API (out of scope of the issue).

use libadwaita::prelude::*;

use crate::core::conflict_files::{promote_copy, system_trash, ConflictFile};
use crate::core::scheduler::Scheduler;
use crate::storage::config::ConflictPolicy;
use crate::util::i18n::{plural, t};

/// How to put a copy back under `policy`. With "keep newest" a newer server
/// version replaces the restored file, so the copy has to stay on disk or its
/// content would be gone.
pub fn promotion(policy: ConflictPolicy) -> fn(&ConflictFile) -> bool {
    match policy {
        ConflictPolicy::KeepBoth => |copy| promote_copy(copy, &system_trash),
        ConflictPolicy::KeepNewest => restore_keeping_copy,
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
        .and_then(|()| std::fs::rename(&aside, &conflict.original_path));
    if restored.is_err() {
        let _ = std::fs::remove_file(&aside);
    }
    restored.is_ok()
}

/// `promote` every copy, off the UI thread, then rescan the folder. Returns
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
    let window = window.clone();
    glib::spawn_future_local(async move {
        let Some(restored) = restore_copies(copies, promotion(policy), scheduler).await else {
            return;
        };
        let body = report(restored, total);
        let dialog = libadwaita::AlertDialog::new(Some(t("Restored local copies")), Some(&body));
        dialog.add_response("close", t("Close"));
        dialog.set_default_response(Some("close"));
        crate::ui::main_window::MainWindow::present_modal_dialog(&dialog, &window);
    });
}

/// What to say after the promotion attempt: the restored count, and the
/// failures when the totals do not match.
fn report(restored: usize, total: usize) -> String {
    let mut body = if restored == 0 {
        t("No file could be restored from its local conflicted copy.").to_string()
    } else {
        plural(
            restored as u64,
            t("1 file was restored from a local conflicted copy. If the server has another version, the restored one may end up as a conflicted copy again."),
            t("{count} files were restored from local conflicted copies. If the server has other versions, the restored ones may end up as conflicted copies again."),
        )
        .replacen("{count}", &restored.to_string(), 1)
    };
    if restored > 0 && restored < total {
        let failed = total - restored;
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
            report(1, 1),
            "1 file was restored from a local conflicted copy. If the server has another version, the restored one may end up as a conflicted copy again."
        );
        assert_eq!(
            report(3, 3),
            "3 files were restored from local conflicted copies. If the server has other versions, the restored ones may end up as conflicted copies again."
        );
    }

    #[test]
    fn report_names_the_failures() {
        english();
        assert_eq!(
            report(2, 3),
            "2 files were restored from local conflicted copies. If the server has other versions, the restored ones may end up as conflicted copies again. 1 copy could not be restored."
        );
        assert_eq!(
            report(0, 2),
            "No file could be restored from its local conflicted copy."
        );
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
