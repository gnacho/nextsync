//! Credential storage in the Secret Service.
//!
//! Per-account passwords are stored in the `login` collection (the one the
//! desktop session unlocks at sign-in, issue #58) falling back to the
//! default collection, keyed by `account_id`, so they survive a reinstall.
//! Accounts created by the Python `nextsync` app stored their secret with
//! `{server, username}` attributes instead; those entries are picked up
//! through [`CredentialsStore::get_for_account`] and adopted (re-stored
//! under `account_id`, leaving the legacy item untouched for the Python
//! app).
//!
//! Uses `secret_service::blocking` (feature `rt-tokio-crypto-rust`, DH
//! encrypted session). Blocking calls must not run on the async UI loop: a
//! sync run reads through [`lookup_off_thread`] (issue #494).
//!
//! Issue #221: every operation below runs on ONE process-wide Secret Service
//! session, created lazily on first use. Each `SecretService::connect`
//! negotiates a fresh D-Bus connection plus DH session, and the upstream
//! gnome-keyring crash (issue #216, Ubuntu bug 2161749) is a race in that
//! negotiation that any client can trigger: fewer sessions per process means
//! fewer chances to hit it. On a retryable failure (transport or stale
//! session after a daemon restart) the cached session is dropped and the
//! operation reconnects exactly once; domain errors (locked, missing item)
//! never reconnect. All access is serialized through a Mutex.
//!
//! Issue #178: resolved passwords are cached in process memory, so each
//! account costs one Secret Service session negotiation per process instead
//! of one per sync run (the desktop reference clients, e.g. Iotas, do the
//! same). The cache is written through on [`CredentialsStore::set`], evicted
//! on [`CredentialsStore::delete`], and invalidated when a sync run ends in
//! authentication failure so the next lookup re-reads the keyring. Secrets
//! therefore live in process memory for the whole session; a revoked
//! password is noticed on the next 401, not before.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use secret_service::blocking::SecretService;
use secret_service::EncryptionType;

/// Error produced by the credential store: a wrapped [`secret_service::Error`]
/// or an unreadable stored secret (issue #139).
#[derive(Debug)]
pub enum CredentialError {
    /// The Secret Service call failed (locked, unavailable, transport…).
    Service(secret_service::Error),
    /// The stored secret is not valid UTF-8 and cannot be used as a password.
    Utf8,
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CredentialError::Service(error) => write!(f, "{error}"),
            CredentialError::Utf8 => write!(f, "stored secret is not valid UTF-8"),
        }
    }
}

impl std::error::Error for CredentialError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CredentialError::Service(error) => Some(error),
            CredentialError::Utf8 => None,
        }
    }
}

impl From<secret_service::Error> for CredentialError {
    fn from(error: secret_service::Error) -> Self {
        CredentialError::Service(error)
    }
}

/// Attribute key used to index items by account id.
const ATTR_ACCOUNT_ID: &str = "account_id";

/// Attribute keys used by the legacy Python `nextsync` entries.
const ATTR_SERVER: &str = "server";
const ATTR_USERNAME: &str = "username";

/// Secret content type used for stored passwords.
const CONTENT_TYPE: &str = "text/plain";

/// Process-local password cache, keyed by account id (issue #178).
static PASSWORD_CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn cache_lock() -> MutexGuard<'static, HashMap<String, String>> {
    PASSWORD_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// How many times the stored password of each account was saved, removed or
/// forgotten.
static REVISIONS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();

fn revisions_lock() -> MutexGuard<'static, HashMap<String, u64>> {
    REVISIONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn revision_of(account_id: &str) -> u64 {
    revisions_lock().get(account_id).copied().unwrap_or(0)
}

fn bump_revision(account_id: &str) {
    *revisions_lock().entry(account_id.to_string()).or_insert(0) += 1;
}

/// Drop the cached password; reads already under way are stale from now on.
fn forget_cached(account_id: &str) {
    let mut cache = cache_lock();
    cache.remove(account_id);
    bump_revision(account_id);
}

/// Cache a password read at `revision`, unless it changed since.
fn cache_if_current(account_id: &str, revision: u64, password: &str) {
    let mut cache = cache_lock();
    if revision_of(account_id) == revision {
        cache.insert(account_id.to_string(), password.to_string());
    }
}

/// Process-wide Secret Service session (issue #221).
///
/// Created lazily on first use and reused by every operation, so a process
/// pays one DH session negotiation instead of one per keyring call. The
/// service is leaked on purpose: the desktop process lives for the whole
/// session, and the crate ties returned collections/items to `&'a self` with
/// the same `'a` as the struct, so a process-wide instance must be
/// `'static` anyway. A reconnect (e.g. after the daemon restarted) leaks one
/// more instance, which is negligible.
static SERVICE: OnceLock<Mutex<Option<&'static SecretService<'static>>>> = OnceLock::new();

fn service_lock() -> MutexGuard<'static, Option<&'static SecretService<'static>>> {
    SERVICE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Connect a fresh session against the live daemon (negotiates DH).
fn connect_service() -> Result<&'static SecretService<'static>, CredentialError> {
    let service: SecretService<'static> = SecretService::connect(EncryptionType::Dh)?;
    Ok(Box::leak(Box::new(service)))
}

/// Whether a failed operation may succeed on a fresh session (issue #221).
///
/// Domain errors are properties of the data, not of the connection, so
/// reconnecting cannot change them: locked keyring (#98, #214), missing
/// object, dismissed prompt, unreadable secret (#139). Everything else
/// (crypto/session mismatch, zbus transport failure, name owner gone after
/// a daemon restart) is worth exactly one retry on a new session.
fn is_retryable(error: &CredentialError) -> bool {
    !matches!(
        error,
        CredentialError::Utf8
            | CredentialError::Service(
                secret_service::Error::Locked
                    | secret_service::Error::NoResult
                    | secret_service::Error::Prompt
            )
    )
}

/// Run `op` against the cached session, reconnecting once on retryable
/// failures (issue #221).
///
/// Pure policy over an injectable session slot and factory so the cache and
/// reconnect behaviour are testable without a Secret Service:
/// - the session is created lazily and reused until an operation fails;
/// - on a retryable failure the cached session is dropped and exactly one
///   fresh session is created for a single retry (no loops);
/// - domain failures and connect failures are returned as-is.
fn run_with_session<S: Copy, T, E>(
    slot: &mut Option<S>,
    connect: &impl Fn() -> Result<S, E>,
    retryable: &impl Fn(&E) -> bool,
    op: &impl Fn(S) -> Result<T, E>,
) -> Result<T, E> {
    if slot.is_none() {
        *slot = Some(connect()?);
    }
    let session = slot.unwrap();
    match op(session) {
        Ok(value) => Ok(value),
        Err(error) if retryable(&error) => {
            *slot = None;
            *slot = Some(connect()?);
            op(slot.unwrap())
        }
        Err(error) => Err(error),
    }
}

/// Run a credential operation on the process-wide session.
///
/// Serializes access (the session is shared by engine threads and UI) and
/// applies the reconnect-once policy. The lock is held for the whole
/// operation, including any unlock prompt: credential calls are fast, and
/// while the keyring prompts it is locked for everyone anyway.
fn with_service<T>(
    op: impl Fn(&'static SecretService<'static>) -> Result<T, CredentialError>,
) -> Result<T, CredentialError> {
    run_with_session(&mut service_lock(), &connect_service, &is_retryable, &op)
}

/// Drop the cached session so the next operation reconnects (tests only).
///
/// The pool is process-global and tests run in parallel threads: a test that
/// leaves the shared session in a bad state must reset the slot so it does
/// not poison unrelated tests.
#[cfg(test)]
pub(crate) fn reset_service_for_tests() {
    *service_lock() = None;
}

/// Result of looking up the account password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialLookup {
    /// A usable password was retrieved.
    Found(String),
    /// The keyring has no item for the account.
    Missing,
    /// The keyring is locked and could not answer.
    Locked,
    /// No keyring service is there to ask.
    Unavailable,
    /// The lookup failed for a reason not listed above, given here.
    Failed(String),
}

impl CredentialLookup {
    /// Whether the failure is transient infrastructure trouble (issue #85):
    /// the session bus or the secret service is not ready yet, the
    /// collection is locked, or the agent answered something unexpected.
    /// Retrying later is meaningful; nothing here says the password is bad.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            CredentialLookup::Locked | CredentialLookup::Unavailable | CredentialLookup::Failed(_)
        )
    }
}

/// Supplies the account password to a sync runner.
///
/// Kept behind a trait so tests can inject deterministic lookups instead of
/// talking to the Secret Service.
pub trait CredentialSource: Send + Sync + 'static {
    /// Resolve the password for the given account. May block: a sync run calls
    /// it through [`lookup_off_thread`].
    fn lookup(&self, account: &crate::storage::config::AccountConfig) -> CredentialLookup;

    /// Issue #214: ask for the locked keyring to be unlocked. Returns at
    /// once: the unlock prompt stays open on its own and a later lookup finds
    /// the password. `manual` marks a run the user asked for. Sources without
    /// an unlock facility do nothing.
    fn request_unlock(&self, _account: &crate::storage::config::AccountConfig, _manual: bool) {}

    /// Forget a password the server rejected, so that the next lookup reads
    /// the keyring again.
    fn invalidate(&self, _account_id: &str) {}

    /// Changes whenever the password of the account does, so that an answer
    /// asked for before is known to be stale.
    fn revision(&self, _account_id: &str) -> u64 {
        0
    }

    /// Sources with the same key read the same store, and share its reads.
    fn store_key(&self) -> usize {
        (self as *const Self).cast::<()>() as usize
    }
}

/// How long a sync run waits for the keyring.
pub const LOOKUP_LIMIT: Duration = Duration::from_secs(30);

/// A lookup running on its own thread. `done` closes once `answer` is set.
struct PendingLookup {
    revision: u64,
    answer: OnceLock<CredentialLookup>,
    done: async_channel::Receiver<()>,
}

type PendingLookups = HashMap<(usize, String), Arc<PendingLookup>>;

static PENDING: OnceLock<Mutex<PendingLookups>> = OnceLock::new();

fn pending_lock() -> MutexGuard<'static, PendingLookups> {
    PENDING
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Takes the lookup off the list when its thread ends, also by panic, and only
/// then wakes those who wait.
struct Finished {
    key: (usize, String),
    _done: async_channel::Sender<()>,
}

impl Drop for Finished {
    fn drop(&mut self) {
        pending_lock().remove(&self.key);
    }
}

/// Join the lookup under way for this account, or start one.
fn pending_lookup(
    source: &Arc<dyn CredentialSource>,
    account: &crate::storage::config::AccountConfig,
) -> Arc<PendingLookup> {
    let key = (source.store_key(), account.id.clone());
    let mut pending = pending_lock();
    if let Some(lookup) = pending.get(&key) {
        return Arc::clone(lookup);
    }
    let (sender, done) = async_channel::bounded(1);
    let lookup = Arc::new(PendingLookup {
        revision: source.revision(&account.id),
        answer: OnceLock::new(),
        done,
    });
    pending.insert(key.clone(), Arc::clone(&lookup));
    drop(pending);
    let finished = Finished { key, _done: sender };
    let (source, account, slot) = (Arc::clone(source), account.clone(), Arc::clone(&lookup));
    std::thread::spawn(move || {
        let _finished = finished;
        let _ = slot.answer.set(source.lookup(&account));
    });
    lookup
}

/// Read the password without blocking the caller's main loop, for `limit` at
/// most (issue #494). `None` means the keyring did not answer in time.
///
/// There is one thread per account at a time: a call that never returns keeps
/// that thread, and later runs wait on it instead of piling up more. It is not
/// a `gio` pool thread, so it does not starve the engine runs. An answer asked
/// for before the password changed is dropped and read again.
pub async fn lookup_off_thread(
    source: &Arc<dyn CredentialSource>,
    account: &crate::storage::config::AccountConfig,
    limit: Duration,
) -> Option<CredentialLookup> {
    let read = async {
        loop {
            let lookup = pending_lookup(source, account);
            // Nothing is ever sent: this returns when the channel closes.
            let _ = lookup.done.recv().await;
            if source.revision(&account.id) == lookup.revision {
                break lookup.answer.get().cloned().unwrap_or_else(|| {
                    CredentialLookup::Failed("the keyring call panicked".to_string())
                });
            }
        }
    };
    glib::future_with_timeout(limit, read).await.ok()
}

/// When to raise the unlock prompt. It steals the focus: one comes on its own
/// per process, later ones only on request, and never two at once.
#[derive(Default)]
struct UnlockGate {
    asked: AtomicBool,
    open: AtomicBool,
}

impl UnlockGate {
    fn begin(&self, manual: bool) -> bool {
        if self.open.load(Ordering::SeqCst) {
            return false;
        }
        let first = !self.asked.swap(true, Ordering::SeqCst);
        (first || manual) && !self.open.swap(true, Ordering::SeqCst)
    }

    /// The prompt was answered or dismissed.
    fn end(&self) {
        self.open.store(false, Ordering::SeqCst);
    }
}

static UNLOCK: UnlockGate = UnlockGate {
    asked: AtomicBool::new(false),
    open: AtomicBool::new(false),
};

#[cfg(not(test))]
fn raise_unlock_prompt(account: &crate::storage::config::AccountConfig) {
    let account = account.clone();
    std::thread::spawn(move || {
        if let Err(error) =
            CredentialsStore::unlock_for(&account.id, &account.server_url, &account.login_name)
        {
            eprintln!("keyring: could not unlock: {error}");
        }
        UNLOCK.end();
    });
}

/// Tests count the prompts instead of reaching a real keyring.
#[cfg(test)]
static PROMPTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
fn raise_unlock_prompt(_account: &crate::storage::config::AccountConfig) {
    PROMPTS.fetch_add(1, Ordering::SeqCst);
}

/// [`CredentialSource`] backed by the desktop Secret Service.
pub struct KeyringCredentialSource;

impl CredentialSource for KeyringCredentialSource {
    fn lookup(&self, account: &crate::storage::config::AccountConfig) -> CredentialLookup {
        classify_lookup(CredentialsStore::get_for_account(
            &account.id,
            &account.server_url,
            &account.login_name,
        ))
    }

    fn request_unlock(&self, account: &crate::storage::config::AccountConfig, manual: bool) {
        if UNLOCK.begin(manual) {
            raise_unlock_prompt(account);
        }
    }

    fn invalidate(&self, account_id: &str) {
        CredentialsStore::invalidate(account_id);
    }

    fn revision(&self, account_id: &str) -> u64 {
        revision_of(account_id)
    }

    fn store_key(&self) -> usize {
        0
    }
}

/// What a keyring answer means for a sync run.
fn classify_lookup(result: Result<Option<String>, CredentialError>) -> CredentialLookup {
    match result {
        Ok(Some(password)) => CredentialLookup::Found(password),
        // A secret that is not text is as good as none: signing in again
        // replaces it.
        Ok(None) | Err(CredentialError::Utf8) => CredentialLookup::Missing,
        Err(CredentialError::Service(
            secret_service::Error::Locked | secret_service::Error::Prompt,
        )) => CredentialLookup::Locked,
        Err(CredentialError::Service(error)) if no_service(&error) => CredentialLookup::Unavailable,
        Err(error) => CredentialLookup::Failed(error.to_string()),
    }
}

/// Whether there is no keyring service at all. A session bus without one
/// answers with a D-Bus error, not with `Unavailable`.
fn no_service(error: &secret_service::Error) -> bool {
    let text = error.to_string();
    matches!(error, secret_service::Error::Unavailable)
        || [
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.Spawn.ServiceNotFound",
        ]
        .iter()
        .any(|name| text.contains(name))
}

/// The answer to a search with no readable item. A locked keyring is not a
/// missing password (issue #98): the item may be listed as locked, or the
/// locked collection may list nothing at all.
fn nothing_readable(
    locked_items: bool,
    collection_locked: impl FnOnce() -> bool,
) -> Result<Option<String>, CredentialError> {
    if locked_items || collection_locked() {
        Err(CredentialError::Service(secret_service::Error::Locked))
    } else {
        Ok(None)
    }
}

/// Remove what can be removed. A locked copy stays, and the caller is told.
fn remove_found<T>(
    unlocked: Vec<T>,
    locked: Vec<T>,
    remove: impl FnMut(T) -> Result<(), CredentialError>,
) -> Result<(), CredentialError> {
    unlocked.into_iter().try_for_each(remove)?;
    if locked.is_empty() {
        Ok(())
    } else {
        Err(CredentialError::Service(secret_service::Error::Locked))
    }
}

/// An unreadable state counts as unlocked: nothing says a password is there.
fn locked_state<C>(
    collection: Result<C, CredentialError>,
    is_locked: impl FnOnce(C) -> Result<bool, CredentialError>,
) -> bool {
    collection.and_then(is_locked).unwrap_or(false)
}

fn collection_is_locked(service: &SecretService<'_>) -> bool {
    locked_state(
        collection(service),
        |collection| Ok(collection.is_locked()?),
    )
}

/// Prefer the `login` collection (unlocked automatically by the desktop
/// session) and fall back to the default collection (issue #58).
///
/// The default collection is not always the login keyring: on GNOME it can
/// point at a separate, password-less keyring that never gets unlocked, in
/// which case every write fails with a locked error.
fn collection<'a>(
    service: &'a SecretService<'_>,
) -> Result<secret_service::blocking::Collection<'a>, CredentialError> {
    service
        .get_collection_by_alias("login")
        .or_else(|_| service.get_default_collection())
        .map_err(CredentialError::from)
}

/// How a sign-in saves its password; tests put their own in place of the
/// keyring.
pub(crate) type SavePassword = Arc<dyn Fn(&str, &str) -> Result<(), CredentialError> + Send + Sync>;

/// Stores and retrieves account passwords in the Secret Service collection
/// the desktop session unlocks (`login`, falling back to default).
pub struct CredentialsStore;

impl CredentialsStore {
    /// Save (or replace) the password for an account.
    pub fn set(account_id: &str, password: &str) -> Result<(), CredentialError> {
        // Before the write too: an adoption under way must not overwrite it.
        bump_revision(account_id);
        with_service(|service| Self::write(service, account_id, password))?;
        let mut cache = cache_lock();
        cache.insert(account_id.to_string(), password.to_string());
        bump_revision(account_id);
        Ok(())
    }

    fn write(
        service: &SecretService<'_>,
        account_id: &str,
        password: &str,
    ) -> Result<(), CredentialError> {
        let collection = collection(service)?;
        collection.create_item(
            &format!("nextsync-{account_id}"),
            HashMap::from([(ATTR_ACCOUNT_ID, account_id)]),
            password.as_bytes(),
            true,
            CONTENT_TYPE,
        )?;
        Ok(())
    }

    /// Read the password for an account, if stored.
    ///
    /// Returns `Ok(None)` when no item matches; requires the default collection
    /// to be unlocked (the normal state of a desktop session).
    pub fn get(account_id: &str) -> Result<Option<String>, CredentialError> {
        with_service(|service| {
            let result = service.search_items(HashMap::from([(ATTR_ACCOUNT_ID, account_id)]))?;
            let Some(item) = result.unlocked.first() else {
                return nothing_readable(!result.locked.is_empty(), || {
                    collection_is_locked(service)
                });
            };
            let secret = item.get_secret()?;
            match std::str::from_utf8(&secret) {
                Ok(password) => Ok(Some(password.to_string())),
                // The stored bytes are not a usable password (issue #139): a
                // silent lossy substitution would authenticate with a different
                // string and fail opaquely. Surface it as an error instead.
                Err(_) => Err(CredentialError::Utf8),
            }
        })
    }

    /// Read the password for an account, falling back to the legacy entry.
    ///
    /// Serves the in-memory cache first (issue #178); on a miss, tries the
    /// `account_id` item first; when absent, searches the legacy
    /// Python `nextsync` attributes (`{server, username}`). A legacy hit is
    /// adopted: the secret is re-stored under `account_id` so later lookups
    /// hit the fast path, while the legacy item itself is left in place for
    /// the Python app. Adoption failure is not fatal — the password is still
    /// returned. Successful keyring resolutions populate the cache.
    pub fn get_for_account(
        account_id: &str,
        server: &str,
        login: &str,
    ) -> Result<Option<String>, CredentialError> {
        if let Some(cached) = cache_lock().get(account_id) {
            return Ok(Some(cached.clone()));
        }
        let revision = revision_of(account_id);
        let own = Self::get(account_id);
        match &own {
            Ok(Some(password)) => {
                cache_if_current(account_id, revision, password);
                return own;
            }
            // A locked keyring does not hide a legacy item kept elsewhere.
            Ok(None) | Err(CredentialError::Service(secret_service::Error::Locked)) => {}
            Err(_) => return own,
        }
        let legacy = with_service(|service| {
            let result = service.search_items(HashMap::from([
                (ATTR_SERVER, server),
                (ATTR_USERNAME, login),
            ]))?;
            let Some(item) = result.unlocked.first() else {
                return nothing_readable(!result.locked.is_empty(), || {
                    collection_is_locked(service)
                });
            };
            Ok(Some(
                String::from_utf8_lossy(&item.get_secret()?).into_owned(),
            ))
        })?;
        let Some(password) = legacy else {
            return own;
        };
        // Not into a locked collection: that would wait on a prompt here.
        // Nor over a password saved while the old entry was being read.
        if own.is_ok() {
            let _ = with_service(|service| {
                if revision_of(account_id) != revision {
                    return Ok(());
                }
                Self::write(service, account_id, &password)
            });
        }
        cache_if_current(account_id, revision, &password);
        Ok(Some(password))
    }

    /// Ask the keyring to unlock the place that holds this account's
    /// password (issue #214). Blocks until the prompt is answered, so it runs
    /// off the main thread and on its own connection: waiting on the shared
    /// session would hold every other keyring call.
    pub fn unlock_for(account_id: &str, server: &str, login: &str) -> Result<(), CredentialError> {
        let service = SecretService::connect(EncryptionType::Dh)?;
        for attributes in [
            HashMap::from([(ATTR_ACCOUNT_ID, account_id)]),
            HashMap::from([(ATTR_SERVER, server), (ATTR_USERNAME, login)]),
        ] {
            if let Some(item) = service.search_items(attributes)?.locked.first() {
                item.unlock()?;
                return Ok(());
            }
        }
        let collection = collection(&service)?;
        if collection.is_locked()? {
            collection.unlock()?;
        }
        Ok(())
    }

    /// Drop the cached password for an account (issue #178).
    ///
    /// Called when a sync run proves the credential wrong (authentication
    /// failure), so the next lookup re-reads the keyring instead of
    /// replaying the stale secret.
    pub fn invalidate(account_id: &str) {
        forget_cached(account_id);
    }

    /// Delete the stored password for an account, if any.
    pub fn delete(account_id: &str) -> Result<(), CredentialError> {
        forget_cached(account_id);
        let removed = with_service(|service| {
            let result = service.search_items(HashMap::from([(ATTR_ACCOUNT_ID, account_id)]))?;
            remove_found(result.unlocked, result.locked, |item| Ok(item.delete()?))
        });
        // A read that started during the removal may still have seen it.
        forget_cached(account_id);
        removed
    }
}

#[cfg(test)]
pub(crate) fn seed_cache_for_tests(account_id: &str, password: &str) {
    cache_lock().insert(account_id.to_string(), password.to_string());
}

#[cfg(test)]
pub(crate) fn cached_for_tests(account_id: &str) -> Option<String> {
    cache_lock().get(account_id).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_ACCOUNT: &str = "5fcc57b6eeae77370e1f1b1a1a608d97511bab8cf29c0e02beabeb3e9a393592";
    // Each keyring test owns its own account id: they delete the item at the
    // start and in their cleanup, so a shared id makes them delete each
    // other's secret when cargo runs them in parallel threads.
    const TEST_LEGACY_ACCOUNT: &str =
        "4d1c8f2a6b9e0d3c7a5f1b8e2d6c9a4f0b3e7d1c5a8f2b6e9d4c0a3f7b1e5d8c";
    const TEST_PASSWORD: &str = "correct-horse-battery-staple";
    const TEST_LEGACY_SERVER: &str = "https://legacy-unit-test.example.net";
    const TEST_LEGACY_LOGIN: &str = "legacy-unit-test@example.net";

    /// Removes the test item even if the test panics.
    struct Cleanup;

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = CredentialsStore::delete(TEST_ACCOUNT);
        }
    }

    #[test]
    #[ignore = "writes to a Secret Service, see CONTRIBUTING.md"]
    fn roundtrip_set_get_delete() {
        match SecretService::connect(EncryptionType::Dh) {
            Ok(_) => {}
            Err(_) => {
                eprintln!("no Secret Service session bus available; skipping");
                return;
            }
        }
        let _guard = Cleanup;

        let _ = CredentialsStore::delete(TEST_ACCOUNT);

        CredentialsStore::set(TEST_ACCOUNT, TEST_PASSWORD).expect("set should succeed");
        // The session collection is shared with the desktop keyring daemon and
        // does not always answer the first read right after a write.
        let mut stored = None;
        for _ in 0..5 {
            stored = CredentialsStore::get(TEST_ACCOUNT).expect("get should succeed");
            if stored.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(stored.as_deref(), Some(TEST_PASSWORD));

        // Replacing an existing item must not create a duplicate.
        CredentialsStore::set(TEST_ACCOUNT, TEST_PASSWORD).expect("set should succeed");

        let missing = CredentialsStore::get(
            "00003196e1aae95b1ef0cd15afaae5394c80144fcc6dd24f056d49bac25c6f3a",
        )
        .expect("get should succeed");
        assert!(missing.is_none());

        CredentialsStore::delete(TEST_ACCOUNT).expect("delete should succeed");
        let gone = CredentialsStore::get(TEST_ACCOUNT).expect("get should succeed");
        assert!(gone.is_none());
    }

    /// Removes the legacy-attribute test item even if the test panics.
    struct LegacyCleanup;

    impl Drop for LegacyCleanup {
        fn drop(&mut self) {
            if let Ok(service) = SecretService::connect(EncryptionType::Dh) {
                if let Ok(result) = service.search_items(HashMap::from([
                    (ATTR_SERVER, TEST_LEGACY_SERVER),
                    (ATTR_USERNAME, TEST_LEGACY_LOGIN),
                ])) {
                    for item in result.unlocked.iter().chain(result.locked.iter()) {
                        let _ = item.delete();
                    }
                }
            }
            let _ = CredentialsStore::delete(TEST_LEGACY_ACCOUNT);
        }
    }

    /// A legacy Python-era entry (`{server, username}` attributes) must be
    /// found by `get_for_account`, returned, and adopted under `account_id`.
    #[test]
    #[ignore = "writes to a Secret Service, see CONTRIBUTING.md"]
    fn legacy_python_entry_is_found_and_adopted() {
        match SecretService::connect(EncryptionType::Dh) {
            Ok(_) => {}
            Err(_) => {
                eprintln!("no Secret Service session bus available; skipping");
                return;
            }
        }
        let _guard = LegacyCleanup;

        let _ = CredentialsStore::delete(TEST_LEGACY_ACCOUNT);
        let service = SecretService::connect(EncryptionType::Dh).expect("connect");
        let collection = collection(&service).expect("collection");
        collection
            .create_item(
                "NextSync — legacy test entry",
                HashMap::from([
                    (ATTR_SERVER, TEST_LEGACY_SERVER),
                    (ATTR_USERNAME, TEST_LEGACY_LOGIN),
                ]),
                TEST_PASSWORD.as_bytes(),
                true,
                CONTENT_TYPE,
            )
            .expect("legacy item stored");

        // No Rust-key item yet: the fallback must find the legacy secret.
        let resolved = CredentialsStore::get_for_account(
            TEST_LEGACY_ACCOUNT,
            TEST_LEGACY_SERVER,
            TEST_LEGACY_LOGIN,
        )
        .expect("get_for_account should succeed");
        assert_eq!(resolved.as_deref(), Some(TEST_PASSWORD));

        // The legacy hit must have been adopted under `account_id`.
        let adopted = CredentialsStore::get(TEST_LEGACY_ACCOUNT).expect("get should succeed");
        assert_eq!(adopted.as_deref(), Some(TEST_PASSWORD));

        // The legacy item itself must survive for the Python app.
        let still_there = service
            .search_items(HashMap::from([
                (ATTR_SERVER, TEST_LEGACY_SERVER),
                (ATTR_USERNAME, TEST_LEGACY_LOGIN),
            ]))
            .expect("legacy search");
        assert!(
            !still_there.unlocked.is_empty() || !still_there.locked.is_empty(),
            "legacy item must be left in place"
        );

        // Without any match (random account, unknown server) → Ok(None).
        let missing = CredentialsStore::get_for_account(
            "00003196e1aae95b1ef0cd15afaae5394c80144fcc6dd24f056d49bac25c6f3a",
            "https://nonexistent.example.net",
            "nobody@example.net",
        )
        .expect("get_for_account should succeed");
        assert!(missing.is_none());
    }

    fn service(error: secret_service::Error) -> Result<Option<String>, CredentialError> {
        Err(CredentialError::Service(error))
    }

    /// Issue #397: each keyring answer has its own meaning, and only a real
    /// absence counts as "no saved password".
    #[test]
    fn keyring_answers_are_told_apart() {
        use secret_service::Error;
        assert_eq!(
            classify_lookup(Ok(Some("secret".into()))),
            CredentialLookup::Found("secret".into())
        );
        assert_eq!(classify_lookup(Ok(None)), CredentialLookup::Missing);
        assert_eq!(
            classify_lookup(service(Error::Locked)),
            CredentialLookup::Locked
        );
        assert_eq!(
            classify_lookup(service(Error::Prompt)),
            CredentialLookup::Locked
        );
        assert_eq!(
            classify_lookup(service(Error::Unavailable)),
            CredentialLookup::Unavailable
        );
        let dbus = zbus::fdo::Error::ServiceUnknown("no such name".into());
        assert_eq!(
            classify_lookup(service(Error::ZbusFdo(dbus))),
            CredentialLookup::Unavailable
        );
        // Issue #494: anything else is not a missing service.
        let dbus = zbus::fdo::Error::AccessDenied("not for you".into());
        assert_eq!(
            classify_lookup(service(Error::ZbusFdo(dbus))),
            CredentialLookup::Failed(
                "zbus fdo error: org.freedesktop.DBus.Error.AccessDenied: not for you".into()
            )
        );
        assert_eq!(
            classify_lookup(Err(CredentialError::Utf8)),
            CredentialLookup::Missing
        );
    }

    /// A session bus of its own, with no service on it and none to start.
    struct EmptyBus {
        daemon: std::process::Child,
        address: String,
        _dir: tempfile::TempDir,
    }

    impl EmptyBus {
        fn start() -> Self {
            use std::io::BufRead;
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("bus.conf");
            let xml = format!(
                "<busconfig><type>session</type><listen>unix:dir={}</listen>\
                 <policy context=\"default\"><allow send_destination=\"*\"/>\
                 <allow own=\"*\"/><allow eavesdrop=\"true\"/></policy></busconfig>",
                dir.path().display()
            );
            std::fs::write(&config, xml).unwrap();
            let mut daemon = std::process::Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("dbus-daemon is needed for this test");
            let mut address = String::new();
            std::io::BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            Self {
                daemon,
                address: address.trim().to_string(),
                _dir: dir,
            }
        }
    }

    impl Drop for EmptyBus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    /// Issue #494: the answer a real session bus gives without a keyring still
    /// counts as "no service", so the advice to install one stays.
    #[test]
    fn a_bus_without_a_keyring_has_no_service() {
        let bus = EmptyBus::start();
        let connection = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .method_timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let error = SecretService::connect_with_existing(EncryptionType::Dh, connection)
            .err()
            .expect("there is no service");
        assert_eq!(
            classify_lookup(Err(error.into())),
            CredentialLookup::Unavailable
        );
    }

    #[test]
    fn a_locked_keyring_is_not_a_missing_password() {
        let locked = |result| matches!(classify_lookup(result), CredentialLookup::Locked);
        assert!(locked(nothing_readable(true, || false)));
        assert!(locked(nothing_readable(false, || true)));
        assert!(matches!(nothing_readable(false, || false), Ok(None)));
    }

    /// Issue #396: a password left behind in a locked keyring is an error,
    /// and the reachable copies are removed all the same.
    #[test]
    fn removal_reports_a_password_left_in_a_locked_keyring() {
        let mut removed = Vec::new();
        let mut remove = |unlocked, locked| {
            remove_found(unlocked, locked, |item| {
                removed.push(item);
                Ok(())
            })
        };
        assert!(remove(vec![1], vec![]).is_ok());
        assert!(matches!(
            remove(vec![2, 3], vec![4]),
            Err(CredentialError::Service(secret_service::Error::Locked))
        ));
        assert_eq!(removed, [1, 2, 3]);
    }

    #[test]
    fn the_collection_state_is_read() {
        assert!(locked_state(Ok(true), Ok));
        assert!(!locked_state(Ok(false), Ok));
        assert!(!locked_state(Err::<bool, _>(CredentialError::Utf8), Ok));
    }

    /// Issue #397: one prompt on its own, another only when the user asks and
    /// the previous one is gone.
    #[test]
    fn the_unlock_is_asked_again_only_on_request() {
        let account: crate::storage::config::AccountConfig =
            serde_json::from_value(serde_json::json!({
                "id": "unlock",
                "server_url": "https://unlock.example.com",
                "login_name": "ana",
            }))
            .unwrap();
        let ask = |manual| {
            KeyringCredentialSource.request_unlock(&account, manual);
            PROMPTS.load(Ordering::SeqCst)
        };
        assert_eq!(ask(false), 1);
        assert_eq!(ask(true), 1, "the first prompt is still open");
        UNLOCK.end();
        assert_eq!(ask(false), 1);
        assert_eq!(ask(true), 2);
        assert_eq!(ask(true), 2);
        UNLOCK.end();
    }

    /// A keyring that answers only when told to, with the password it had when
    /// asked.
    struct HeldKeyring {
        calls: std::sync::atomic::AtomicUsize,
        password: Mutex<(u64, String)>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl HeldKeyring {
        fn new() -> (Arc<Self>, std::sync::mpsc::Sender<()>) {
            let (sender, release) = std::sync::mpsc::channel();
            let keyring = Self {
                calls: Default::default(),
                password: Mutex::new((0, "old".to_string())),
                release: Mutex::new(release),
            };
            (Arc::new(keyring), sender)
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl CredentialSource for HeldKeyring {
        fn lookup(&self, _: &crate::storage::config::AccountConfig) -> CredentialLookup {
            let password = self.password.lock().unwrap().1.clone();
            self.calls.fetch_add(1, Ordering::SeqCst);
            let _ = self.release.lock().unwrap().recv();
            CredentialLookup::Found(password)
        }

        fn revision(&self, _: &str) -> u64 {
            self.password.lock().unwrap().0
        }
    }

    fn held_account() -> crate::storage::config::AccountConfig {
        serde_json::from_value(serde_json::json!({
            "id": "held",
            "server_url": "https://held.example.com",
            "login_name": "ana",
        }))
        .unwrap()
    }

    fn on_a_main_loop<T>(future: impl std::future::Future<Output = T>) -> T {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| context.block_on(future))
            .unwrap()
    }

    const SHORT: Duration = Duration::from_millis(30);
    const LONG: Duration = Duration::from_secs(20);

    /// Issue #494: runs that give up leave one thread behind, not one each,
    /// and the next one gets the answer once it comes.
    #[test]
    fn a_keyring_that_hangs_holds_one_thread_per_account() {
        let (keyring, release) = HeldKeyring::new();
        let source: Arc<dyn CredentialSource> = keyring.clone();
        let account = held_account();
        on_a_main_loop(async {
            for _ in 0..3 {
                assert_eq!(lookup_off_thread(&source, &account, SHORT).await, None);
            }
            assert_eq!(keyring.calls(), 1);
            release.send(()).unwrap();
            assert_eq!(
                lookup_off_thread(&source, &account, LONG).await,
                Some(CredentialLookup::Found("old".into()))
            );
            // Answered, or a new read after it: never a stuck entry.
            drop(release);
            assert_eq!(
                lookup_off_thread(&source, &account, LONG).await,
                Some(CredentialLookup::Found("old".into()))
            );
        });
    }

    /// Issue #494: two folders of an account share the read, and one whose
    /// password changed meanwhile is not used.
    #[test]
    fn an_answer_from_before_a_new_password_is_read_again() {
        let (keyring, release) = HeldKeyring::new();
        let source: Arc<dyn CredentialSource> = keyring.clone();
        let account = held_account();
        let changer = {
            let keyring = keyring.clone();
            std::thread::spawn(move || {
                while keyring.calls() == 0 {
                    std::thread::sleep(Duration::from_millis(1));
                }
                // Long enough for both runs to be waiting.
                std::thread::sleep(Duration::from_millis(100));
                *keyring.password.lock().unwrap() = (1, "new".to_string());
                release.send(()).unwrap();
                while keyring.calls() == 1 {
                    std::thread::sleep(Duration::from_millis(1));
                }
                // And for both to be waiting on the second read.
                std::thread::sleep(Duration::from_millis(100));
                release.send(()).unwrap();
            })
        };
        let (first, second) = on_a_main_loop(async {
            let other = {
                let (source, account) = (source.clone(), account.clone());
                glib::spawn_future_local(
                    async move { lookup_off_thread(&source, &account, LONG).await },
                )
            };
            (
                lookup_off_thread(&source, &account, LONG).await,
                other.await.unwrap(),
            )
        });
        changer.join().unwrap();
        let new = Some(CredentialLookup::Found("new".into()));
        assert_eq!((first, second), (new.clone(), new));
        assert_eq!(keyring.calls(), 2);
    }

    /// Answers with the account it was asked about, once the gate closes.
    struct PerAccount(Mutex<std::sync::mpsc::Receiver<()>>);

    impl CredentialSource for PerAccount {
        fn lookup(&self, account: &crate::storage::config::AccountConfig) -> CredentialLookup {
            let _ = self.0.lock().unwrap().recv();
            CredentialLookup::Found(format!("password of {}", account.id))
        }
    }

    /// Issue #494: a read under way is shared by one account only, or its
    /// password would be sent to another account's server.
    #[test]
    fn two_accounts_reading_at_once_get_their_own_password() {
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let source: Arc<dyn CredentialSource> = Arc::new(PerAccount(Mutex::new(gate)));
        let account = held_account();
        let mut other = held_account();
        other.id = "other".into();
        let answers = on_a_main_loop(async {
            let [first, second] = [account, other].map(|account| {
                let source = source.clone();
                glib::spawn_future_local(
                    async move { lookup_off_thread(&source, &account, LONG).await },
                )
            });
            // Both are waiting by now: neither lookup can answer yet.
            glib::timeout_future(SHORT).await;
            drop(release);
            (first.await.unwrap(), second.await.unwrap())
        });
        assert_eq!(
            answers,
            (
                Some(CredentialLookup::Found("password of held".into())),
                Some(CredentialLookup::Found("password of other".into())),
            )
        );
    }

    /// Issue #494: every folder has its own source, and all of them read the
    /// one keyring, so they share the read of their account.
    #[test]
    fn every_keyring_source_shares_one_store() {
        let sources: [Arc<dyn CredentialSource>; 2] = [
            Arc::new(KeyringCredentialSource),
            Arc::new(KeyringCredentialSource),
        ];
        assert_eq!(sources[0].store_key(), sources[1].store_key());
    }

    /// A keyring service that only stores, noting the revision of the account
    /// while the write is under way.
    struct FakeService;

    struct FakeCollection(Arc<Mutex<Option<u64>>>);

    const WRITTEN: &str = "written-account";

    #[zbus::interface(name = "org.freedesktop.Secret.Service")]
    impl FakeService {
        fn open_session(
            &self,
            _algorithm: &str,
            _input: zbus::zvariant::Value<'_>,
        ) -> (
            zbus::zvariant::Value<'static>,
            zbus::zvariant::OwnedObjectPath,
        ) {
            ("".into(), object_path("/org/freedesktop/secrets/session/s"))
        }

        fn read_alias(&self, _name: &str) -> zbus::zvariant::OwnedObjectPath {
            object_path("/org/freedesktop/secrets/collection/login")
        }
    }

    #[zbus::interface(name = "org.freedesktop.Secret.Collection")]
    impl FakeCollection {
        fn create_item(
            &self,
            _properties: HashMap<String, zbus::zvariant::OwnedValue>,
            _secret: (zbus::zvariant::OwnedObjectPath, Vec<u8>, Vec<u8>, String),
            _replace: bool,
        ) -> (
            zbus::zvariant::OwnedObjectPath,
            zbus::zvariant::OwnedObjectPath,
        ) {
            *self.0.lock().unwrap() = Some(revision_of(WRITTEN));
            (
                object_path("/org/freedesktop/secrets/collection/login/1"),
                object_path("/"),
            )
        }
    }

    fn object_path(path: &str) -> zbus::zvariant::OwnedObjectPath {
        zbus::zvariant::ObjectPath::try_from(path).unwrap().into()
    }

    const FAKE_KEYRING_CHILD: &str = "NEXTSYNC_TEST_FAKE_KEYRING_CHILD";

    /// Issue #494: a read that starts while a password is being saved may
    /// still find the old one, so it is stale once the save ends.
    #[test]
    fn a_read_started_during_a_save_is_stale() {
        // The session is process-wide: the fake one lives in a child process.
        if std::env::var_os(FAKE_KEYRING_CHILD).is_none() {
            let (_, module) = module_path!().split_once("::").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .arg(format!("{module}::a_read_started_during_a_save_is_stale"))
                .arg("--exact")
                .env(FAKE_KEYRING_CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let bus = EmptyBus::start();
        let during = Arc::new(Mutex::new(None));
        let connect = || {
            zbus::blocking::connection::Builder::address(bus.address.as_str())
                .unwrap()
                .method_timeout(Duration::from_secs(10))
        };
        let _server = connect()
            .name("org.freedesktop.secrets")
            .unwrap()
            .serve_at("/org/freedesktop/secrets", FakeService)
            .unwrap()
            .serve_at(
                "/org/freedesktop/secrets/collection/login",
                FakeCollection(during.clone()),
            )
            .unwrap()
            .build()
            .unwrap();
        let service =
            SecretService::connect_with_existing(EncryptionType::Plain, connect().build().unwrap())
                .unwrap();
        *service_lock() = Some(Box::leak(Box::new(service)));

        CredentialsStore::set(WRITTEN, "new").unwrap();

        let during = during.lock().unwrap().expect("the password was written");
        assert_ne!(revision_of(WRITTEN), during);
        assert_eq!(cached_for_tests(WRITTEN).as_deref(), Some("new"));
    }

    /// Issue #494: forgetting a password makes a read under way stale, and what
    /// it found stays out of the cache.
    #[test]
    fn a_stale_read_does_not_reach_the_cache() {
        let id = "stale-read";
        let revision = KeyringCredentialSource.revision(id);
        CredentialsStore::invalidate(id);
        assert_ne!(KeyringCredentialSource.revision(id), revision);
        cache_if_current(id, revision, "old");
        assert_eq!(cached_for_tests(id), None);
        cache_if_current(id, KeyringCredentialSource.revision(id), "new");
        assert_eq!(cached_for_tests(id).as_deref(), Some("new"));
    }

    #[test]
    fn utf8_error_is_describable_and_does_not_expose_the_secret() {
        // Issue #139: the Utf8 variant is constructible without a bus and
        // its message never echoes the bytes.
        let error = CredentialError::Utf8;
        let message = error.to_string();
        assert!(message.contains("UTF-8"));
        assert!(!message.contains("0xFF"));
    }

    const TEST_CACHE_ACCOUNT: &str =
        "7e3a9c1f5b28d4e6a0f2c8b1d3e5a7c9b0d2e4f6a8c0b2d4e6f8a0c2e4b6d8a0c2";
    // Distinct id per cache test: the cache is process-global and tests run
    // in parallel threads.
    const TEST_CACHE_ACCOUNT_WT: &str =
        "1a2b3c4d5e6f708192a3b4c5d6e7f80192a3b4c5d6e7f8091a2b3c4d5e6f7a8b9";

    /// Issue #178: a seeded cache entry is served without touching the
    /// Secret Service, and `invalidate` forces the next lookup back to the
    /// keyring.
    #[test]
    fn cache_serves_until_invalidated() {
        CredentialsStore::invalidate(TEST_CACHE_ACCOUNT);
        seed_cache_for_tests(TEST_CACHE_ACCOUNT, TEST_PASSWORD);

        // Served from memory: works even though nothing is stored under
        // this account in any keyring.
        let resolved = CredentialsStore::get_for_account(
            TEST_CACHE_ACCOUNT,
            "https://cache-unit-test.example.net",
            "cache-unit-test@example.net",
        )
        .expect("cached lookup should succeed");
        assert_eq!(resolved.as_deref(), Some(TEST_PASSWORD));

        CredentialsStore::invalidate(TEST_CACHE_ACCOUNT);
        assert!(cached_for_tests(TEST_CACHE_ACCOUNT).is_none());
        // After invalidation the cache no longer answers: the result now
        // depends on the real keyring (Ok(None) when available, an error
        // when there is no session bus at all).
        let after = CredentialsStore::get_for_account(
            TEST_CACHE_ACCOUNT,
            "https://cache-unit-test.example.net",
            "cache-unit-test@example.net",
        );
        assert!(after.map(|password| password.is_none()).unwrap_or(true));
    }

    /// Issue #178: `set` writes through to the cache and `delete` evicts it.
    #[test]
    #[ignore = "writes to a Secret Service, see CONTRIBUTING.md"]
    fn set_writes_through_and_delete_evicts() {
        match SecretService::connect(EncryptionType::Dh) {
            Ok(_) => {}
            Err(_) => {
                eprintln!("no Secret Service session bus available; skipping");
                return;
            }
        }
        struct CacheCleanup;
        impl Drop for CacheCleanup {
            fn drop(&mut self) {
                let _ = CredentialsStore::delete(TEST_CACHE_ACCOUNT_WT);
            }
        }
        let _guard = CacheCleanup;

        let _ = CredentialsStore::delete(TEST_CACHE_ACCOUNT_WT);
        CredentialsStore::set(TEST_CACHE_ACCOUNT_WT, TEST_PASSWORD).expect("set should succeed");
        assert_eq!(
            cached_for_tests(TEST_CACHE_ACCOUNT_WT).as_deref(),
            Some(TEST_PASSWORD)
        );

        // Remove the keyring item directly, bypassing the store: the cache
        // must keep serving the password regardless.
        let service = SecretService::connect(EncryptionType::Dh).expect("connect");
        let result = service
            .search_items(HashMap::from([(ATTR_ACCOUNT_ID, TEST_CACHE_ACCOUNT_WT)]))
            .expect("search");
        for item in result.unlocked {
            item.delete().expect("direct delete");
        }
        let resolved = CredentialsStore::get_for_account(
            TEST_CACHE_ACCOUNT_WT,
            "https://cache-unit-test.example.net",
            "cache-unit-test@example.net",
        )
        .expect("cached lookup should succeed");
        assert_eq!(resolved.as_deref(), Some(TEST_PASSWORD));

        CredentialsStore::delete(TEST_CACHE_ACCOUNT_WT).expect("delete should succeed");
        assert!(cached_for_tests(TEST_CACHE_ACCOUNT_WT).is_none());
    }

    /// Issue #221: the session pool policy (pure, no Secret Service needed).
    /// `run_with_session` gets an injectable slot, factory and classifier,
    /// with a Copy fake standing in for the leaked `&'static SecretService`.
    mod session_pool {
        use super::run_with_session;
        use std::cell::Cell;

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        struct FakeSession(u32);

        #[derive(Debug, PartialEq, Eq)]
        enum FakeError {
            /// Transport-like: a fresh session may fix it.
            Disconnected,
            /// Domain-like: reconnecting cannot help.
            Locked,
        }

        fn is_retryable(error: &FakeError) -> bool {
            *error == FakeError::Disconnected
        }

        /// Second and later operations reuse the cached session: the factory
        /// runs exactly once.
        #[test]
        fn second_operation_reuses_the_session() {
            let mut slot = None;
            let connects = Cell::new(0u32);
            let connect = || {
                connects.set(connects.get() + 1);
                Ok::<_, FakeError>(FakeSession(connects.get()))
            };
            let op = |session: FakeSession| Ok::<_, FakeError>(session.0);

            let first = run_with_session(&mut slot, &connect, &is_retryable, &op);
            let second = run_with_session(&mut slot, &connect, &is_retryable, &op);
            assert_eq!(first, Ok(1));
            assert_eq!(second, Ok(1));
            assert_eq!(connects.get(), 1, "factory must run once until a failure");
        }

        /// A transport failure drops the cached session and reconnects
        /// exactly once; the retry and the following operations run on the
        /// new session without any further connect.
        #[test]
        fn transport_failure_reconnects_exactly_once() {
            let mut slot = None;
            let connects = Cell::new(0u32);
            let connect = || {
                connects.set(connects.get() + 1);
                Ok::<_, FakeError>(FakeSession(connects.get()))
            };
            let op = |session: FakeSession| {
                if session.0 == 1 {
                    Err(FakeError::Disconnected)
                } else {
                    Ok(session.0)
                }
            };

            let retried = run_with_session(&mut slot, &connect, &is_retryable, &op);
            assert_eq!(retried, Ok(2), "the same call retries on the new session");
            assert_eq!(connects.get(), 2, "one reconnect after the failure");

            let next = run_with_session(&mut slot, &connect, &is_retryable, &op);
            assert_eq!(next, Ok(2));
            assert_eq!(connects.get(), 2, "the new session is cached and reused");
        }

        /// When both the original attempt and the single retry fail, the
        /// error is returned: there is no reconnect loop.
        #[test]
        fn retry_does_not_loop() {
            let mut slot = None;
            let connects = Cell::new(0u32);
            let connect = || {
                connects.set(connects.get() + 1);
                Ok::<_, FakeError>(FakeSession(connects.get()))
            };
            let op = |_: FakeSession| Err::<u32, _>(FakeError::Disconnected);

            let result = run_with_session(&mut slot, &connect, &is_retryable, &op);
            assert_eq!(result, Err(FakeError::Disconnected));
            assert_eq!(connects.get(), 2, "original + one retry, then give up");
        }

        /// Domain errors (locked, missing…) never reconnect: the error
        /// propagates as-is and the next operation still uses the cached
        /// session.
        #[test]
        fn domain_error_does_not_reconnect() {
            let mut slot = None;
            let connects = Cell::new(0u32);
            let connect = || {
                connects.set(connects.get() + 1);
                Ok::<_, FakeError>(FakeSession(connects.get()))
            };

            let locked = run_with_session(&mut slot, &connect, &is_retryable, &|_: FakeSession| {
                Err::<u32, _>(FakeError::Locked)
            });
            assert_eq!(locked, Err(FakeError::Locked));
            assert_eq!(connects.get(), 1, "domain errors must not reconnect");

            let next = run_with_session(
                &mut slot,
                &connect,
                &is_retryable,
                &|session: FakeSession| Ok(session.0),
            );
            assert_eq!(next, Ok(1), "the cached session survives domain errors");
            assert_eq!(connects.get(), 1);
        }

        /// A connect failure propagates without calling the operation and
        /// without retrying.
        #[test]
        fn connect_failure_propagates_without_retry() {
            let mut slot = None;
            let connects = Cell::new(0u32);
            let connect = || {
                connects.set(connects.get() + 1);
                Err::<FakeSession, _>(FakeError::Disconnected)
            };
            let op = |_: FakeSession| -> Result<u32, FakeError> {
                panic!("op must not run when connect fails");
            };

            let result = run_with_session(&mut slot, &connect, &is_retryable, &op);
            assert_eq!(result, Err(FakeError::Disconnected));
            assert_eq!(connects.get(), 1);
            assert!(slot.is_none(), "no stale session is cached");
        }

        /// The test-only reset is callable and idempotent. Parallel keyring
        /// tests share the process-wide slot, so asserting on its content
        /// would be racy; the cache/reconnect policy itself is covered by
        /// the fake-world tests above.
        #[test]
        fn reset_for_tests_is_callable_and_idempotent() {
            super::super::reset_service_for_tests();
            super::super::reset_service_for_tests();
        }
    }
}
