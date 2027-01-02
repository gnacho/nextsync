//! The user id of a Nextcloud account, which is what its DAV paths contain.
//!
//! People also sign in with an email or an LDAP attribute, and the browser
//! login hands that same name back. The official client asks the server for
//! the id and keeps the login name as the fallback (nc-desktop
//! `src/libsync/account.cpp`, `slotCredentialsFetched`).
//!
//! The id must only be used in URLs. The journal, the keyring and the account
//! ids are named after the login, so they survive this lookup (#380).

use crate::http::percent_encode_path;
use crate::Provider;
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Path of the endpoint that describes the signed-in user.
pub const ENDPOINT: &str = "/ocs/v2.php/cloud/user?format=json";

/// The same in OpenCloud, whose paths do not contain the id.
const OPENCLOUD_ENDPOINT: &str = "/graph/v1.0/me";

/// The one of `provider`.
pub fn endpoint(provider: Provider) -> &'static str {
    match provider {
        Provider::Nextcloud => ENDPOINT,
        Provider::OpenCloud => OPENCLOUD_ENDPOINT,
    }
}

/// Printed when the server answers with something that is not a usable id.
const UNUSABLE: &str = "user id: the server's answer has none that can be used";

/// Ids already answered, by server and login, until the process ends.
static KNOWN: Mutex<Option<HashMap<(String, String), String>>> = Mutex::new(None);

/// How long the folders of an account share one answer. They run one after
/// another, and this is less than the time between two polls.
pub(crate) const SHARED_FOR: Duration = Duration::from_secs(10);

/// The last answer to the runs of each account, with a hash of the password
/// that got it: another one may be of another user.
static SHARED: LazyLock<Mutex<HashMap<(String, String), Shared>>> = LazyLock::new(Mutex::default);

/// Only means something in this process.
static PASSWORDS: LazyLock<RandomState> = LazyLock::new(RandomState::new);

struct Shared {
    password: u64,
    id: String,
    asked: Instant,
}

fn shared() -> MutexGuard<'static, HashMap<(String, String), Shared>> {
    SHARED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Let the other folders of the account use `id`, asked for at `asked`.
pub(crate) fn share(server: &str, login: &str, password: &str, id: &str, asked: Instant) {
    let answer = Shared {
        password: PASSWORDS.hash_one(password),
        id: id.to_string(),
        asked,
    };
    shared().insert(key(server, login), answer);
}

/// The answer another folder of the account got with the same password less
/// than [`SHARED_FOR`] before `now`.
pub(crate) fn recent(server: &str, login: &str, password: &str, now: Instant) -> Option<String> {
    shared()
        .get(&key(server, login))
        .filter(|answer| answer.password == PASSWORDS.hash_one(password))
        .filter(|answer| now.saturating_duration_since(answer.asked) < SHARED_FOR)
        .map(|answer| answer.id.clone())
}

fn key(server: &str, login: &str) -> (String, String) {
    (server.trim_end_matches('/').to_string(), login.to_string())
}

/// The user part of a DAV path, encoded. `ask` fetches [`ENDPOINT`] and
/// returns its body, or `None` when it failed: then the login name is used
/// this time, and the next call asks again.
pub fn path_segment(server: &str, login: &str, ask: impl FnOnce() -> Option<Vec<u8>>) -> String {
    let key = key(server, login);
    let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let cached = known().as_ref().and_then(|ids| ids.get(&key).cloned());
    let id = cached.or_else(|| {
        let id = parse_or_say(Provider::Nextcloud, &ask()?)?;
        known().get_or_insert_default().insert(key, id.clone());
        Some(id)
    });
    encode(id.as_deref().unwrap_or(login))
}

/// `id` as one segment of a path.
pub(crate) fn encode(id: &str) -> String {
    percent_encode_path(id).replace('/', "%2F")
}

/// Whether two ids are of the same user. Nextcloud looks them up without case.
pub(crate) fn same(one: &str, other: &str) -> bool {
    one.to_lowercase() == other.to_lowercase()
}

/// Use `id` from now on: the server just answered with it.
pub(crate) fn remember(server: &str, login: &str, id: &str) {
    let key = key(server, login);
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    known.get_or_insert_default().insert(key, id.to_string());
}

/// Whether `body`, the answer of [`endpoint`] to a new sign-in, describes the
/// user of the account: one of those its journals were made with (`synced`),
/// or else the one this login already answered for. A different id is not
/// remembered. With nothing to compare with, the new id is kept.
pub fn confirm(
    provider: Provider,
    server: &str,
    login: &str,
    body: &[u8],
    synced: &[String],
) -> bool {
    shared().remove(&key(server, login));
    let Some(id) = parse(provider, body) else {
        return true;
    };
    if !synced.is_empty() {
        let known = synced.iter().any(|user| same(user, &id));
        if known {
            remember(server, login, &id);
        }
        return known;
    }
    let key = key(server, login);
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    *known
        .get_or_insert_default()
        .entry(key)
        .or_insert_with(|| id.clone())
        == id
}

/// Ask again next time: the account of this login was removed.
pub fn forget(server: &str, login: &str) {
    let key = key(server, login);
    shared().remove(&key);
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    known.get_or_insert_default().remove(&key);
}

/// The id in the answer of [`endpoint`], unless it could not be one path
/// segment. Each provider puts it in its own place, and one found anywhere else
/// is not the answer of that server.
fn parse(provider: Provider, body: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    let id = match provider {
        Provider::Nextcloud => json.pointer("/ocs/data/id"),
        Provider::OpenCloud => json.get("id"),
    };
    let id = id?.as_str()?;
    (!id.is_empty() && !id.contains('/') && crate::is_safe_rel(id)).then(|| id.to_string())
}

/// [`parse`], leaving a trace when there is no id.
pub(crate) fn parse_or_say(provider: Provider, body: &[u8]) -> Option<String> {
    let id = parse(provider, body);
    if id.is_none() {
        // Not `log::warn!`: the app installs no logger.
        eprintln!("{UNUSABLE}");
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn answer(id: &str) -> Option<Vec<u8>> {
        Some(format!(r#"{{"ocs":{{"data":{{"id":"{id}"}}}}}}"#).into_bytes())
    }

    #[test]
    fn two_accounts_on_one_server_keep_their_own_id() {
        let server = "https://cloud.example.com/two-accounts";
        let alice = "alice@example.com";
        let bob = "bob@example.com";
        assert_eq!(path_segment(server, alice, || answer("alice")), "alice");
        assert_eq!(path_segment(server, bob, || answer("bob")), "bob");
        assert_eq!(path_segment(server, alice, || None), "alice");
        assert_eq!(path_segment(server, bob, || None), "bob");
    }

    /// Runs itself again to read what it prints.
    #[test]
    fn an_unusable_answer_leaves_a_trace_without_its_data() {
        const CHILD: &str = "NEXTSYNC_TEST_UNUSABLE_ID";
        if std::env::var_os(CHILD).is_some() {
            let server = "https://cloud.example.com/unusable";
            let portal = b"<html>sign in</html>".to_vec();
            path_segment(server, "alice@example.com", || Some(portal));
            path_segment(server, "alice@example.com", || answer("se/cret"));
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("user_id::tests::an_unusable_answer_leaves_a_trace_without_its_data")
            .env(CHILD, "1")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{log}");
        assert_eq!(log.matches(UNUSABLE).count(), 2, "{log}");
        for private in ["alice", "cloud.example.com", "cret", "html"] {
            assert!(!log.contains(private), "{log}");
        }
    }

    #[test]
    fn only_the_answer_of_the_provider_counts() {
        use Provider::{Nextcloud, OpenCloud};
        let ocs = |id: &str| format!(r#"{{"ocs":{{"data":{{"id":{id}}}}}}}"#);
        for (provider, body, id) in [
            (Nextcloud, ocs(r#""ana""#), Some("ana")),
            (OpenCloud, r#"{"id":"ana"}"#.into(), Some("ana")),
            (Nextcloud, r#"{"id":"session"}"#.into(), None),
            (Nextcloud, r#"{"data":{"id":"ana"}}"#.into(), None),
            (OpenCloud, ocs(r#""ana""#), None),
            (Nextcloud, ocs(r#""""#), None),
            (Nextcloud, ocs("null"), None),
            (Nextcloud, ocs("7"), None),
            (OpenCloud, r#"{"id":""}"#.into(), None),
            (Nextcloud, "<html>sign in</html>".into(), None),
            (Nextcloud, String::new(), None),
        ] {
            assert_eq!(parse(provider, body.as_bytes()).as_deref(), id, "{body}");
        }
    }

    #[test]
    fn a_shared_answer_ends_with_its_time_its_password_and_its_account() {
        let (server, login) = ("https://cloud.example.com/shared", "ana@example.com");
        let asked = Instant::now();
        let recent = |password: &str, after| recent(server, login, password, asked + after);
        let share = || share(server, login, "secret", "ana", asked);
        let last = SHARED_FOR - Duration::from_millis(1);

        share();
        assert_eq!(recent("secret", last).as_deref(), Some("ana"));
        assert_eq!(recent("secret", SHARED_FOR), None);
        assert_eq!(recent("other", Duration::ZERO), None);
        forget(server, login);
        assert_eq!(recent("secret", Duration::ZERO), None);
        share();
        confirm(Provider::Nextcloud, server, login, b"", &[]);
        assert_eq!(recent("secret", Duration::ZERO), None, "signed in again");
    }
}
