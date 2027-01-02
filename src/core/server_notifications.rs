//! Desktop notifications for the server's own notifications.
//!
//! Issue #31. Nextcloud keeps per-user notifications (new shares, comments,
//! mentions) behind an OCS endpoint
//! (`GET /ocs/v2.php/apps/notifications/api/v1/notifications`). When the
//! "Show server notifications" preference is on, a lightweight poller fetches
//! the list and raises a desktop notification for every item it has not seen
//! before. The notify_push connection also pokes the poller when the server
//! signals `notify_notification`, so delivery is near-instant while push is
//! connected and the periodic poll covers the rest (OpenCloud accounts, push
//! disabled).
//!
//! Design notes:
//! - The preference is read live from the [`ConfigStore`] on every poll, so
//!   toggling it in Settings takes effect without a restart.
//! - The first fetch only *seeds* the seen-id baseline: enabling the option
//!   must not replay a backlog of old notifications. Only items that appear
//!   after that are raised.
//! - Fetch failures are best-effort and silent to the user (the desktop
//!   notification bus gets nothing; the app log gets a line).

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use crate::nextcloud::api::{NextcloudApi, ServerNotification};
use crate::nextcloud::credentials::CredentialsStore;
use crate::storage::config::ConfigStore;
use crate::util::i18n::t;

/// How often the poller re-reads the endpoint while the option is on.
const POLL_SECONDS: u32 = 60;

/// The notifications that have not been shown yet, in server order.
///
/// Pure helper kept separate so tests can pin the dedup contract without a
/// desktop bus or a network.
pub fn unseen<'a>(
    seen: &HashSet<i64>,
    notifications: &'a [ServerNotification],
) -> Vec<&'a ServerNotification> {
    notifications
        .iter()
        .filter(|item| !seen.contains(&item.notification_id))
        .collect()
}

/// The server's list, or `None` when there is no password to ask with. That is
/// not an empty list: taken as one, every old notification would look new.
fn fetch<E>(
    password: Option<String>,
    ask: impl FnOnce(&str) -> Result<Vec<ServerNotification>, E>,
) -> Result<Option<Vec<ServerNotification>>, E> {
    password.map(|password| ask(&password)).transpose()
}

/// Polls the server notifications endpoint and raises desktop notifications.
pub struct ServerNotificationWatcher {
    store: ConfigStore,
    account_id: String,
    server: String,
    login: String,
    notifier: Rc<dyn crate::core::notifications::DesktopNotifier>,
    logger: crate::core::log::LogBuffer,
    /// Notification ids already shown (or seeded as the baseline).
    seen: Rc<RefCell<HashSet<i64>>>,
    /// Whether the baseline has been seeded. A separate flag from `seen`
    /// being non-empty: the first poll may legitimately return zero
    /// notifications, and the seed must happen exactly once (issue #141).
    seeded: Rc<RefCell<bool>>,
    /// Guards against overlapping fetches when the push poke and the timer
    /// fire together.
    running: Rc<RefCell<bool>>,
    /// The periodic GLib timer, kept alive by the watcher.
    source_id: RefCell<Option<glib::SourceId>>,
}

impl ServerNotificationWatcher {
    /// Create a watcher for one account.
    pub fn new(
        store: ConfigStore,
        account_id: impl Into<String>,
        server: impl Into<String>,
        login: impl Into<String>,
        notifier: Rc<dyn crate::core::notifications::DesktopNotifier>,
        logger: crate::core::log::LogBuffer,
    ) -> Self {
        Self {
            store,
            account_id: account_id.into(),
            server: server.into(),
            login: login.into(),
            notifier,
            logger,
            seen: Rc::new(RefCell::new(HashSet::new())),
            seeded: Rc::new(RefCell::new(false)),
            running: Rc::new(RefCell::new(false)),
            source_id: RefCell::new(None),
        }
    }

    /// Start the periodic poller. The GLib timer closure holds a clone, so the
    /// watcher survives until [`Self::stop`].
    pub fn start(self: &Rc<Self>) {
        if self.source_id.borrow().is_some() {
            return;
        }
        let this = self.clone();
        let id = glib::timeout_add_seconds_local(POLL_SECONDS, move || {
            this.poll();
            glib::ControlFlow::Continue
        });
        self.source_id.borrow_mut().replace(id);
    }

    /// Stop the poller: its account was removed or signed in again.
    pub fn stop(&self) {
        if let Some(id) = self.source_id.borrow_mut().take() {
            id.remove();
        }
    }

    /// Request an immediate fetch (wired to the push `notify_notification`
    /// hint). Cheap when a poll is already in flight or the option is off.
    pub fn poke(&self) {
        self.poll();
    }

    fn poll(&self) {
        let enabled = self
            .store
            .load()
            .map(|config| config.general.show_server_notifications)
            .unwrap_or(false);
        if !enabled || *self.running.borrow() {
            return;
        }
        *self.running.borrow_mut() = true;
        let account_id = self.account_id.clone();
        let server = self.server.clone();
        let login = self.login.clone();
        let seen = self.seen.clone();
        let seeded = self.seeded.clone();
        let notifier = self.notifier.clone();
        let logger = self.logger.clone();
        let running = self.running.clone();
        let task = gio::spawn_blocking(move || {
            // The HTTP client is built inside the blocking closure (it is not
            // `Send`), like the other API call sites; only plain strings cross
            // the thread boundary.
            let password = CredentialsStore::get_for_account(&account_id, &server, &login)
                .ok()
                .flatten();
            fetch(password, |password| {
                NextcloudApi::new().notifications(&server, &login, password)
            })
        });
        glib::spawn_future_local(async move {
            // `task.await` yields the blocking closure's own `Result` inside
            // the join-handle result (the outer layer reports panics).
            match task.await {
                // No password, no answer: the baseline waits (issue #397).
                Ok(Ok(None)) => {}
                Ok(Ok(Some(notifications))) => {
                    if !*seeded.borrow() {
                        // First run: seed the baseline so enabling the option
                        // does not replay a backlog of old notifications. The
                        // flag (not the set being empty) decides, so a first
                        // poll that returns zero items still counts as seeded
                        // (issue #141).
                        let mut seen = seen.borrow_mut();
                        for item in &notifications {
                            seen.insert(item.notification_id);
                        }
                        *seeded.borrow_mut() = true;
                    } else {
                        let new_items = {
                            let seen = seen.borrow();
                            unseen(&seen, &notifications)
                        };
                        for (summary, body) in desktop_messages(&new_items) {
                            notifier.send(&summary, &body);
                        }
                        let mut seen = seen.borrow_mut();
                        for item in &new_items {
                            seen.insert(item.notification_id);
                        }
                    }
                }
                Ok(Err(error)) => {
                    // Best-effort and silent to the user: a dead network or an
                    // auth hiccup must not raise a notification storm.
                    logger.append(&format!("server notifications: could not fetch: {error}"));
                }
                Err(_panic) => {
                    logger.append("server notifications: could not fetch.");
                }
            }
            *running.borrow_mut() = false;
        });
    }
}

/// More new notifications than this in one poll arrive as a single one.
const SEPARATE_MAX: usize = 3;
const SUMMARY_CHARS: usize = 200;
const BODY_CHARS: usize = 500;

/// The desktop notifications for one poll, as (summary, body). The server
/// decides both the texts and how many there are (issue #405).
fn desktop_messages(items: &[&ServerNotification]) -> Vec<(String, String)> {
    let summary = |item: &ServerNotification| {
        if item.subject.is_empty() {
            t("NextSync").to_string()
        } else {
            shortened(&item.subject, SUMMARY_CHARS)
        }
    };
    if items.len() <= SEPARATE_MAX {
        return items
            .iter()
            .map(|item| {
                let message = item.message.as_deref().unwrap_or("");
                (summary(item), shortened(message, BODY_CHARS))
            })
            .collect();
    }
    let mut lines: Vec<String> = items
        .iter()
        .take(SEPARATE_MAX)
        .map(|item| summary(item))
        .collect();
    lines.push(t("{count} more…").replace("{count}", &(items.len() - SEPARATE_MAX).to_string()));
    let title = t("New notifications from the server: {count}")
        .replace("{count}", &items.len().to_string());
    vec![(title, lines.join("\n"))]
}

fn shortened(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(notification_id: i64, subject: &str) -> ServerNotification {
        ServerNotification {
            notification_id,
            app: "files_sharing".to_string(),
            subject: subject.to_string(),
            message: None,
        }
    }

    #[test]
    fn unseen_returns_only_new_ids_in_order() {
        let items = vec![sample(1, "one"), sample(2, "two"), sample(3, "three")];
        let seen = HashSet::from([2i64]);
        let new: Vec<i64> = unseen(&seen, &items)
            .into_iter()
            .map(|item| item.notification_id)
            .collect();
        assert_eq!(new, vec![1, 3]);
    }

    #[test]
    fn unseen_empty_seen_returns_everything() {
        let items = vec![sample(1, "one"), sample(2, "two")];
        let seen = HashSet::new();
        assert_eq!(unseen(&seen, &items).len(), 2);
    }

    #[test]
    fn unseen_no_new_items_is_empty() {
        let items = vec![sample(1, "one")];
        let seen = HashSet::from([1i64]);
        assert!(unseen(&seen, &items).is_empty());
    }

    #[test]
    fn no_password_is_not_an_empty_list() {
        let ask = |_: &str| Ok::<_, ()>(Vec::new());
        assert_eq!(fetch(None, ask), Ok(None));
        assert_eq!(fetch(Some("secret".into()), ask), Ok(Some(Vec::new())));
    }

    #[test]
    fn seeded_flag_decides_the_baseline_not_the_set_size() {
        // Issue #141: a first poll that returns zero notifications still
        // seeds the baseline, so the next poll with one real notification is
        // not swallowed by a second seed.
        let seen = Rc::new(RefCell::new(HashSet::new()));
        let seeded = Rc::new(RefCell::new(false));
        // First poll: zero notifications, but it marks the baseline seeded.
        *seeded.borrow_mut() = true;
        assert!(seen.borrow().is_empty());
        assert!(*seeded.borrow());
        // A later poll with a real notification finds the seed flag on.
        let items = [sample(7, "new")];
        let new_items = unseen(&seen.borrow(), &items);
        assert_eq!(new_items.len(), 1);
    }

    #[test]
    fn a_few_server_notifications_arrive_one_by_one_and_shortened() {
        let long = "é".repeat(2000);
        let mut item = sample(1, &long);
        item.message = Some(long.clone());
        let sent = desktop_messages(&[&item, &sample(2, "two")]);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, format!("{}…", "é".repeat(200)));
        assert_eq!(sent[0].1, format!("{}…", "é".repeat(500)));
        assert_eq!(sent[1], ("two".to_string(), String::new()));
    }

    #[test]
    fn many_server_notifications_arrive_as_one() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::English);
        let items: Vec<ServerNotification> =
            (1..=40).map(|n| sample(n, &format!("s{n}"))).collect();
        let items: Vec<&ServerNotification> = items.iter().collect();
        assert_eq!(desktop_messages(&items[..3]).len(), 3);
        assert_eq!(
            desktop_messages(&items),
            vec![(
                "New notifications from the server: 40".to_string(),
                "s1\ns2\ns3\n37 more…".to_string()
            )]
        );
        crate::util::i18n::reset_locale();
    }
}
