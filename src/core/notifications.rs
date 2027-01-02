//! Desktop notifications for synchronization problems.
//!
//! Port of the Python app's `Gio.Notification` usage (application.py):
//! when a folder run ends in `AuthFailed`, `KeyringLocked` or `Failed`, a
//! desktop notification is sent so failures on an unfocused window are not
//! missed. The transport is injectable: production uses `notify-rust`
//! (org.freedesktop.Notifications); tests count callbacks instead.

use std::cell::Cell;
use std::rc::Rc;

/// Sink for desktop notifications.
pub trait DesktopNotifier {
    /// Send a notification; `summary` is the title, `body` the detail.
    fn send(&self, summary: &str, body: &str);

    /// Raise a critical desktop notification for a pending deletion review
    /// (issue #203). The notification explains synchronization was paused to
    /// protect the missing files and carries a "Review Now" action. `on_action`
    /// is fired on a worker thread with the action name (`"default"` for a body
    /// click, or `"__closed"` when the notification is dismissed).
    fn send_delete_review(
        &self,
        summary: &str,
        body: &str,
        on_action: Box<dyn Fn(&str) + Send + 'static>,
    );
}

/// Production notifier over org.freedesktop.Notifications (notify-rust).
pub struct FreedesktopNotifier;

/// A server that advertises `body-markup` reads the body as markup, and one
/// that does not shows entities as typed. The summary is never markup.
fn shown_body(body: &str, capabilities: &[String]) -> String {
    if capabilities.iter().any(|name| name == "body-markup") {
        glib::markup_escape_text(body).to_string()
    } else {
        body.to_string()
    }
}

fn escaped_for_desktop(body: &str) -> String {
    shown_body(body, &notify_rust::get_capabilities().unwrap_or_default())
}

impl DesktopNotifier for FreedesktopNotifier {
    fn send(&self, summary: &str, body: &str) {
        if let Err(error) = notify_rust::Notification::new()
            .summary(summary)
            .body(&escaped_for_desktop(body))
            .appname("nextsync")
            .show()
        {
            eprintln!("notification failed: {error}");
        }
    }

    fn send_delete_review(
        &self,
        summary: &str,
        body: &str,
        on_action: Box<dyn Fn(&str) + Send + 'static>,
    ) {
        let action_label = crate::util::i18n::t("Review Now").to_string();
        let mut notification = notify_rust::Notification::new();
        notification
            .summary(summary)
            .body(&escaped_for_desktop(body))
            .appname("nextsync")
            .urgency(notify_rust::Urgency::Critical)
            .action("default", &action_label);
        match notification.show() {
            Ok(handle) => {
                // `wait_for_action` blocks a worker thread until the user acts
                // on or dismisses the notification. Callers marshal back to the
                // GLib main loop before touching UI.
                std::thread::spawn(move || {
                    handle.wait_for_action(|action| on_action(action));
                });
            }
            Err(error) => eprintln!("notification failed: {error}"),
        }
    }
}

/// Test notifier recording every send.
#[derive(Default)]
pub struct CountingNotifier {
    pub sent: Cell<u32>,
    last_summary: Cell<Option<String>>,
    last_body: Cell<Option<String>>,
}

impl CountingNotifier {
    /// Summary of the most recent notification, if any.
    pub fn last_summary(&self) -> Option<String> {
        self.last_summary.take()
    }

    /// Body of the most recent notification, if any.
    pub fn last_body(&self) -> Option<String> {
        self.last_body.take()
    }
}

impl DesktopNotifier for CountingNotifier {
    fn send(&self, _summary: &str, body: &str) {
        self.sent.set(self.sent.get() + 1);
        self.last_body.set(Some(body.to_string()));
    }

    fn send_delete_review(
        &self,
        summary: &str,
        body: &str,
        _on_action: Box<dyn Fn(&str) + Send + 'static>,
    ) {
        self.sent.set(self.sent.get() + 1);
        self.last_summary.set(Some(summary.to_string()));
        self.last_body.set(Some(body.to_string()));
    }
}

/// Notification copy for one outcome.
///
/// Returns `None` for healthy outcomes (Success/Conflict) — notifications
/// exist to surface problems, not to celebrate.
pub fn failure_notification(outcome: &crate::core::scheduler::SyncOutcome) -> Option<&'static str> {
    use crate::core::scheduler::SyncOutcome;
    match outcome {
        SyncOutcome::AuthFailed => Some(crate::util::i18n::t(
            "The server rejected the account credentials.",
        )),
        SyncOutcome::KeyringLocked => Some(crate::util::i18n::t(
            "Password keyring is locked. Unlock it to synchronize.",
        )),
        SyncOutcome::KeyringUnavailable => Some(crate::util::i18n::t(
            "No password keyring service. Install or start one to synchronize.",
        )),
        SyncOutcome::NoCredentials => Some(crate::util::i18n::t(
            "No credentials are saved for this account.",
        )),
        SyncOutcome::AnotherUser => Some(crate::util::i18n::t(
            "This user name now belongs to another user of the server. Nothing was synchronized. Sign in again as the previous user, or remove the account and add it again, with another local folder if it is another person.",
        )),
        SyncOutcome::ConfiguredTwice => Some(crate::util::i18n::t(
            "This local folder is configured twice. Remove one of them.",
        )),
        SyncOutcome::Failed => Some(crate::util::i18n::t("A synchronization failed.")),
        // A transport failure is a transient network condition (the server is
        // unreachable), not a problem the account needs a notification for:
        // it resolves on the next automatic trigger once the server answers.
        // Silence it like the healthy outcomes (issue #162). The deletion guard
        // raises its own proactive review notification (issue #203), so it is
        // silent here too (issue #418).
        SyncOutcome::Success
        | SyncOutcome::Conflict
        | SyncOutcome::NetworkError
        | SyncOutcome::DeleteGuardBlocked => None,
    }
}

/// Notify a finished run, naming the server error that made it fail (#478).
pub fn notify_for_result(
    notifier: &Rc<dyn DesktopNotifier>,
    enabled: bool,
    account_label: &str,
    result: &crate::core::scheduler::SyncResult,
) {
    match result.server_failure {
        Some(failure) if result.outcome == crate::core::scheduler::SyncOutcome::Failed => {
            if enabled {
                let body = crate::core::scheduler::server_failure_message(failure);
                notifier.send(
                    crate::util::i18n::t("NextSync"),
                    &format!("{account_label}: {body}"),
                );
            }
        }
        _ => match &result.error {
            // Issue #494: not the advice to install a keyring service.
            Some(error)
                if result.outcome == crate::core::scheduler::SyncOutcome::KeyringUnavailable =>
            {
                if enabled {
                    let body = crate::util::i18n::t("Could not read the password keyring: {error}")
                        .replace("{error}", error);
                    notifier.send(
                        crate::util::i18n::t("NextSync"),
                        &format!("{account_label}: {body}"),
                    );
                }
            }
            _ => notify_for_outcome(notifier, enabled, account_label, &result.outcome),
        },
    }
}

/// Whether the outcome deserves a notification, resolved against the pure
/// copy table (kept separate so tests do not need a desktop bus).
pub fn notify_for_outcome(
    notifier: &Rc<dyn DesktopNotifier>,
    enabled: bool,
    account_label: &str,
    outcome: &crate::core::scheduler::SyncOutcome,
) {
    if !enabled {
        return;
    }
    let Some(body) = failure_notification(outcome) else {
        return;
    };
    notifier.send(
        crate::util::i18n::t("NextSync"),
        &format!("{account_label}: {body}"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::scheduler::SyncOutcome;

    #[test]
    fn healthy_outcomes_do_not_notify() {
        let notifier: Rc<dyn DesktopNotifier> = Rc::new(CountingNotifier::default());
        notify_for_outcome(&notifier, true, "acct", &SyncOutcome::Success);
        notify_for_outcome(&notifier, true, "acct", &SyncOutcome::Conflict);
    }

    #[test]
    fn failure_outcomes_notify_once() {
        for outcome in [
            SyncOutcome::Failed,
            SyncOutcome::AuthFailed,
            SyncOutcome::KeyringLocked,
        ] {
            let sent = Rc::new(CountingNotifier::default());
            let notifier: Rc<dyn DesktopNotifier> = sent.clone();
            notify_for_outcome(&notifier, true, "acct", &outcome);
            assert_eq!(sent.sent.get(), 1, "{outcome:?}");
        }
    }

    #[test]
    fn disabled_notifications_are_silent() {
        let sent = Rc::new(CountingNotifier::default());
        let notifier: Rc<dyn DesktopNotifier> = sent.clone();
        notify_for_outcome(&notifier, false, "acct", &SyncOutcome::Failed);
        assert_eq!(sent.sent.get(), 0);
    }

    #[test]
    fn delete_review_notification_records_the_copy() {
        let sent = Rc::new(CountingNotifier::default());
        let notifier: Rc<dyn DesktopNotifier> = sent.clone();
        notifier.send_delete_review(
            "Review Deletions",
            "Synchronization was paused before 12 files could be deleted.",
            Box::new(|_| {}),
        );
        assert_eq!(sent.sent.get(), 1);
        assert_eq!(sent.last_summary(), Some("Review Deletions".to_string()),);
        assert_eq!(
            sent.last_body(),
            Some("Synchronization was paused before 12 files could be deleted.".to_string()),
        );
    }

    #[test]
    fn the_body_is_escaped_only_for_a_desktop_that_reads_markup() {
        let body = r#"<a href="x">a&b</a>"#;
        let markup = vec!["body".to_string(), "body-markup".to_string()];
        assert_eq!(
            shown_body(body, &markup),
            "&lt;a href=&quot;x&quot;&gt;a&amp;b&lt;/a&gt;"
        );
        assert_eq!(shown_body(body, &["body".to_string()]), body);
    }

    /// Issue #494: an unexpected keyring error is quoted, escaped once on the
    /// way out, instead of advising to install a service.
    #[test]
    fn an_unknown_keyring_error_is_quoted_and_escaped() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let counting = Rc::new(CountingNotifier::default());
        let notifier: Rc<dyn DesktopNotifier> = counting.clone();
        let result = crate::core::scheduler::SyncResult {
            outcome: SyncOutcome::KeyringUnavailable,
            error: Some("bus <closed>".into()),
            ..Default::default()
        };
        notify_for_result(&notifier, true, "a&b", &result);
        let body = counting.last_body().unwrap();
        assert_eq!(
            body,
            "a&b: Could not read the password keyring: bus <closed>"
        );
        assert_eq!(
            shown_body(&body, &["body-markup".to_string()]),
            "a&amp;b: Could not read the password keyring: bus &lt;closed&gt;"
        );
        notify_for_result(&notifier, false, "a&b", &result);
        assert_eq!(counting.sent.get(), 1);
        crate::util::i18n::reset_locale();
    }
}
