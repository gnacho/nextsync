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
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

/// Path of the endpoint that describes the signed-in user.
pub const ENDPOINT: &str = "/ocs/v2.php/cloud/user?format=json";

/// Ids already answered, by server and login, until the process ends.
static KNOWN: Mutex<Option<HashMap<(String, String), String>>> = Mutex::new(None);

/// The user part of a DAV path, encoded. `ask` fetches [`ENDPOINT`] and
/// returns its body, or `None` when it failed: then the login name is used
/// this time, and the next call asks again.
pub fn path_segment(server: &str, login: &str, ask: impl FnOnce() -> Option<Vec<u8>>) -> String {
    let key = (server.trim_end_matches('/').to_string(), login.to_string());
    let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let cached = known().as_ref().and_then(|ids| ids.get(&key).cloned());
    let id = cached.or_else(|| {
        let id = parse(&ask()?)?;
        known().get_or_insert_default().insert(key, id.clone());
        Some(id)
    });
    percent_encode_path(id.as_deref().unwrap_or(login)).replace('/', "%2F")
}

/// `ocs.data.id`, unless it could not be one path segment.
fn parse(body: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    let id = json.pointer("/ocs/data/id")?.as_str()?;
    (!id.is_empty() && !id.contains('/') && crate::is_safe_rel(id)).then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
