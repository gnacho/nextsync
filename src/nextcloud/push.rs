//! notify_push WebSocket client.
//!
//! Fase 4 (Task 4.1). A Rust port of the Python `NotifyPushClient`
//! (`nextcloud/push.py`): it discovers the notify_push endpoints over OCS,
//! authenticates (pre-auth token or app password), keeps the WebSocket alive
//! and reports file-change hints, `notify_notification` hints (issue #31) and
//! a [`PushState`] machine.
//!
//! Threading: the GLib main thread is never blocked. Every connect attempt
//! spawns one blocking worker thread (`std::thread` + an `async_channel`; the
//! worker performs the HTTP/TLS/WebSocket I/O with a 500 ms read timeout so a
//! disconnect is observed within a second). Events travel over the channel and
//! are consumed by a `glib::spawn_future_local` loop on the main context,
//! which applies the state machine, the exponential backoff timer
//! (`glib::timeout_add_local`) and the callbacks. Generations replicate the
//! Python `_generation` guard: every connect/disconnect bumps the counter and
//! events from a stale attempt are discarded.
//!
//! TLS follows the plan decision: `rustls` with the system root certificates
//! (`rustls-native-certs`). The WebSocket handshake is done manually and
//! *tolerantly* (see [`push_protocol`]) so servers behind openresty that send
//! `Upgrade: h2,h2c, websocket` are accepted.
//!
//! Provider duality: Nextcloud accounts use the notify_push WebSocket.
//! OpenCloud has no notify_push; when the server advertises `core.support-sse`
//! the same client listens to its Server-Sent Events stream instead (issue
//! #346).

use std::cell::RefCell;
use std::io::{self, Read, Write};

use crate::util::i18n::t;
use std::net::{TcpStream, ToSocketAddrs};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::Value;
use socket2::{SockRef, TcpKeepalive};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::{CloseFrame, Message, Role, WebSocket, WebSocketConfig};
use tungstenite::stream::MaybeTlsStream;

use crate::nextcloud::provider::Provider;
use crate::nextcloud::push_protocol::{
    basic_authorization, header_values, parse_http_head, parse_push_capability, parse_url,
    validate_push_transport, verify_websocket_handshake, HttpHead, PushEndpoints, UrlParts,
};
use crate::nextcloud::sse_protocol::{
    is_remote_change_event, parse_sse_capability, sse_subscribe_url, take_sse_frames,
    validate_sse_response, BodyFraming, SseFrame, SseLiveness,
};
use crate::state::PushState;
use crate::util::redact::Redactor;

/// The stream a push connection runs over: plain TCP or rustls TLS.
type PushStream = MaybeTlsStream<TcpStream>;

type LogCallback = Rc<dyn Fn(&str)>;

/// Reconnect delays in seconds, mirroring `NotifyPushClient.BACKOFF_SECONDS`.
pub const BACKOFF_SECONDS: [u64; 6] = [2, 5, 10, 30, 60, 300];

/// How long (ms) the push worker tolerates total connection inactivity
/// (no inbound text/ping/pong) before declaring the WebSocket dead and
/// reconnecting (issue #186). The official client keeps a 30s ping/pong
/// heartbeat; a half-dead TCP connection (e.g. a stuck proxy) otherwise sits
/// silently with no notifications flowing and no reconnect. 75s leaves room
/// for a normal idle server and a slow pong while still catching zombies.
pub const PUSH_HEARTBEAT_TIMEOUT_MS: u64 = 75_000;

/// Consecutive logins the push server may reject before the channel parks in
/// `AuthRequired` (issue #186), mirroring the official client's
/// `MAX_ALLOWED_FAILED_AUTHENTICATION_ATTEMPTS` (3). Only an explicit rejection
/// counts, an HTTP 401 included: a connection that closes for any other reason is retried for ever
/// (issue #401).
pub const MAX_PUSH_AUTH_ATTEMPTS: u32 = 3;

/// Shortest time between two catch-ups while the server keeps closing the
/// channel. notify_push does it right after authenticating a user over its
/// connection limit, so each one would cause a full reconciliation.
///
/// Shorter than the SSE one: the interval poll is off while a WebSocket is
/// connected, so nothing else covers the wait.
const WEBSOCKET_CATCH_UP_INTERVAL: Duration = Duration::from_secs(60);

/// The same for SSE, where a proxy may cut the stream every minute.
const SSE_CATCH_UP_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// How long a channel has to last to count as working. Short enough for a proxy that cuts idle streams every minute, long enough for a
/// server that authenticates and closes at once.
const STABLE_CONNECTION: Duration = Duration::from_secs(30);

/// Failures in a row that make the channel unavailable for the activity log.
/// A cut that the next attempt repairs is routine: a proxy may cause one every
/// minute.
const UNAVAILABLE_AFTER: u32 = 3;

/// Longest reason written to the activity log. It may quote the server.
const MAX_REASON_CHARS: usize = 300;

/// Seconds before asking again a server that has no push channel or rejects
/// the credentials (issue #401). The administrator may install notify_push
/// later, and OpenCloud also answers 401 when its own login service fails.
const RECHECK_SECONDS: u64 = 60 * 60;

/// Longest response body accepted. A capabilities document is far smaller.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Longest chunk size or trailer line accepted.
const MAX_LINE_BYTES: usize = 8 * 1024;

/// Longest WebSocket message or server-sent event accepted.
const MAX_EVENT_BYTES: usize = 1024 * 1024;

/// The only answer of notify_push that means the login is wrong. Every other
/// `err: ...` is a failure of the server itself (`src/connection.rs` and
/// `src/error.rs` in notify_push).
const INVALID_CREDENTIALS: &str = "err: Invalid credentials";

/// Longest blocking read, so the worker sees a stop or a deadline soon.
const READ_TICK: Duration = Duration::from_millis(500);

/// Time limits of one connection. Tests shorten them.
#[derive(Debug, Clone, Copy)]
struct PushTiming {
    /// One HTTP request or WebSocket handshake, from the TCP connect to the
    /// last byte of the response.
    request: Duration,
    /// From sending the login to its answer. notify_push gives up after 15
    /// seconds on its side.
    login: Duration,
    /// Silence that means a dead WebSocket.
    heartbeat: Duration,
}

impl Default for PushTiming {
    fn default() -> Self {
        Self {
            request: Duration::from_secs(30),
            login: Duration::from_secs(30),
            heartbeat: Duration::from_millis(PUSH_HEARTBEAT_TIMEOUT_MS),
        }
    }
}

/// When a blocking operation of the worker has to give up.
struct Limit<'a> {
    stop: &'a AtomicBool,
    until: Instant,
}

impl<'a> Limit<'a> {
    fn new(stop: &'a AtomicBool, timeout: Duration) -> Self {
        Self {
            stop,
            until: Instant::now() + timeout,
        }
    }

    fn check(&self) -> Result<(), String> {
        if self.stop.load(Ordering::SeqCst) {
            return Err("Push connection stopped.".to_string());
        }
        if Instant::now() >= self.until {
            return Err("The server did not answer in time.".to_string());
        }
        Ok(())
    }

    fn remaining(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }
}

/// A socket that stops reading when its [`Limit`] is over, for code that
/// loops on its own.
struct LimitedSocket<'a> {
    socket: &'a mut TcpStream,
    limit: &'a Limit<'a>,
}

impl Read for LimitedSocket<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.limit.check().map_err(io::Error::other)?;
        self.socket.read(buffer)
    }
}

impl Write for LimitedSocket<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.socket.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

/// The backoff delay for a given failed-attempt index (capped at the last
/// value, exactly like `BACKOFF_SECONDS[min(index, len - 1)]` in Python).
pub fn backoff_seconds(backoff_index: usize) -> u64 {
    BACKOFF_SECONDS[backoff_index.min(BACKOFF_SECONDS.len() - 1)]
}

/// A delay shortened by up to a quarter at random, so the clients of a server
/// that restarts do not all come back at once.
fn jittered(seconds: u64) -> f64 {
    seconds as f64 * rand::random_range(0.75..=1.0)
}

/// Whether the provider exposes a channel for remote change notifications.
///
/// Both do, by different means, and the worker discovers which from the same
/// capabilities payload: Nextcloud advertises `notify_push` endpoints and talks
/// WebSocket, OpenCloud advertises `core.support-sse` and talks Server-Sent
/// Events (issue #346).
pub fn remote_push_supported(provider: Provider) -> bool {
    // Exhaustive on purpose: a provider added later must state whether it has a
    // channel instead of inheriting `true` from this one.
    match provider {
        Provider::Nextcloud | Provider::OpenCloud => true,
    }
}

/// Whether the provider has the notifications API the desktop notifications
/// watcher polls (shares, comments, mentions; issue #31).
///
/// Nextcloud only. This used to be gated on [`remote_push_supported`], which
/// was the same predicate until OpenCloud gained a change channel of its own:
/// having one says nothing about serving `/ocs/v2.php/apps/notifications`.
pub fn server_notifications_supported(provider: Provider) -> bool {
    matches!(provider, Provider::Nextcloud)
}

/// Whether a connected channel is trustworthy enough to skip the periodic
/// remote-interval poll (issue #185).
///
/// Nextcloud only, and the reason is liveness. notify_push runs over a
/// WebSocket with ping/pong, so a stuck proxy is detected within
/// [`PUSH_HEARTBEAT_TIMEOUT_MS`] and the channel reconnects. OpenCloud's SSE
/// stream has no ping/pong and its server-side keepalive is off unless an admin
/// sets `SSE_KEEPALIVE_INTERVAL`, so on a default deployment a healthy idle
/// stream and a zombie one look identical from the client. Dropping the poll
/// there would turn one stuck connection into an account that silently stops
/// syncing, so SSE is an accelerator on top of the poll rather than a
/// replacement for it.
pub fn push_suppresses_interval_poll(provider: Provider) -> bool {
    matches!(provider, Provider::Nextcloud)
}

/// How the WebSocket authenticated (used to decide the password fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthMode {
    PreAuth,
    Password,
}

/// An event sent by a worker thread to the main context.
#[derive(Debug)]
struct PushEvent {
    /// The connect attempt this event belongs to (stale events are dropped).
    generation: u64,
    kind: PushEventKind,
}

#[derive(Debug)]
enum PushEventKind {
    /// Discovery/pre-auth/handshake failed; the main thread reconnects.
    DiscoverFailed(String),
    /// The server answered HTTP 401.
    AuthRequired,
    /// The push server rejected the login sent over the WebSocket.
    LoginRejected { auth_mode: AuthMode },
    /// The server does not advertise notify_push.
    Unsupported,
    /// The WebSocket sent `authenticated`.
    Authenticated,
    /// The WebSocket sent a `notify_file*` hint. Carries the numeric file ids
    /// from a `notify_file_id <json-array>` hint (issue #183); empty for a
    /// legacy `notify_file` hint (no ids), meaning an unknown location.
    FileNotification(Vec<i64>),
    /// The WebSocket sent a `notify_notification` hint (new server
    /// notification, issue #31).
    Notification,
    /// The connection closed without an intentional close.
    Closed {
        reason: String,
        auth_mode: AuthMode,
        authenticated: bool,
    },
}

/// Handle for one running worker thread.
struct PushConnection {
    /// Flip to `true` to make the worker stop within one read timeout.
    stop: Arc<AtomicBool>,
}

/// Shared state of a [`NotifyPushClient`] (all main-thread only).
struct PushInner {
    provider: Provider,
    server: String,
    username: String,
    password: String,
    enabled: bool,
    online: bool,
    generation: u64,
    backoff_index: usize,
    force_password_auth: bool,
    /// Consecutive rejected logins; see [`MAX_PUSH_AUTH_ATTEMPTS`].
    auth_failure_count: u32,
    /// Counts the current connection as working once it has lasted.
    stable: Option<glib::JoinHandle<()>>,
    stable_connection: Duration,
    connection: Option<PushConnection>,
    reconnect: Option<glib::JoinHandle<()>>,
    catch_up_interval: Duration,
    last_catch_up: Option<Instant>,
    /// A catch-up waiting for `catch_up_interval` to pass.
    pending_catch_up: Option<glib::JoinHandle<()>>,
    tls: Option<Arc<ClientConfig>>,
    timing: PushTiming,
    backoff_scale: f64,
    /// Receives the lines for the activity log.
    on_log: Option<LogCallback>,
    /// Failures since the channel last worked.
    failures: u32,
    /// Whether the log says that the channel is unavailable.
    logged_unavailable: bool,
    on_file_notification: Rc<dyn Fn(Vec<i64>)>,
    on_notification: Rc<dyn Fn()>,
    on_state: Rc<dyn Fn(PushState, String)>,
}

/// Client for the Nextcloud notify_push WebSocket protocol.
///
/// Cloneable (the clone shares the same state and callbacks). All methods are
/// meant to be called from the main thread.
#[derive(Clone)]
pub struct NotifyPushClient {
    inner: Rc<RefCell<PushInner>>,
}

impl NotifyPushClient {
    /// Create a client for an account bound to `provider`.
    ///
    /// `on_file_notification` fires on every remote file hint, carrying the
    /// notified file ids (empty for a legacy `notify_file` hint and for the
    /// catch-up after a connect),
    /// `on_notification`
    /// on every `notify_notification` server hint, `on_state` on every
    /// [`PushState`] transition (message included). All three run on the main
    /// thread.
    pub fn new(
        provider: Provider,
        on_file_notification: impl Fn(Vec<i64>) + 'static,
        on_notification: impl Fn() + 'static,
        on_state: impl Fn(PushState, String) + 'static,
    ) -> Self {
        Self {
            inner: Rc::new(RefCell::new(PushInner {
                provider,
                server: String::new(),
                username: String::new(),
                password: String::new(),
                enabled: false,
                online: true,
                generation: 0,
                backoff_index: 0,
                force_password_auth: false,
                auth_failure_count: 0,
                stable: None,
                stable_connection: STABLE_CONNECTION,
                connection: None,
                reconnect: None,
                catch_up_interval: match provider {
                    Provider::Nextcloud => WEBSOCKET_CATCH_UP_INTERVAL,
                    Provider::OpenCloud => SSE_CATCH_UP_INTERVAL,
                },
                last_catch_up: None,
                pending_catch_up: None,
                tls: None,
                timing: PushTiming::default(),
                backoff_scale: 1.0,
                on_log: None,
                failures: 0,
                logged_unavailable: false,
                on_file_notification: Rc::new(on_file_notification),
                on_notification: Rc::new(on_notification),
                on_state: Rc::new(on_state),
            })),
        }
    }

    /// Receive a line when the channel becomes unavailable and another when it
    /// works again, without secrets.
    pub fn set_on_log(&self, callback: impl Fn(&str) + 'static) {
        self.inner.borrow_mut().on_log = Some(Rc::new(callback));
    }

    /// Configure the account and (re)start the push channel as needed.
    ///
    /// Mirrors `configure`: a change in server/user/enabled disconnects first;
    /// push only starts when enabled *and* online.
    pub fn configure(&self, server: &str, username: &str, password: &str, enabled: bool) {
        let effective_enabled = enabled && remote_push_supported(self.inner.borrow().provider);
        let changed = {
            let mut inner = self.inner.borrow_mut();
            // The password participates in the change detection (issue #133):
            // after a re-authentication the worker must pick up the new
            // secret immediately, not keep the one captured at startup.
            let changed = (server, username, password, effective_enabled)
                != (
                    inner.server.as_str(),
                    inner.username.as_str(),
                    inner.password.as_str(),
                    inner.enabled,
                );
            inner.server = server.to_string();
            inner.username = username.to_string();
            inner.password = password.to_string();
            inner.enabled = effective_enabled;
            changed
        };
        if changed {
            self.disconnect(false);
        }
        if !effective_enabled {
            self.on_state(PushState::Disabled, t("Push notifications are disabled."));
        } else if self.inner.borrow().online {
            self.connect();
        }
    }

    /// Turn the channel on or off without touching the stored credentials
    /// (issue #287): the Settings switch flips it while the app runs, and the
    /// password is only available from the keyring at startup.
    pub fn set_enabled(&self, enabled: bool) {
        let effective = enabled && remote_push_supported(self.inner.borrow().provider);
        if self.inner.borrow().enabled == effective {
            return;
        }
        self.inner.borrow_mut().enabled = effective;
        if effective {
            self.connect();
        } else {
            self.disconnect(false);
            self.on_state(PushState::Disabled, t("Push notifications are disabled."));
        }
    }

    /// Whether the channel is currently allowed to run.
    pub fn is_enabled(&self) -> bool {
        self.inner.borrow().enabled
    }

    /// Reflect the network status; disconnects (keeping the config) when
    /// going offline and reconnects when back online.
    pub fn set_online(&self, online: bool) {
        {
            let mut inner = self.inner.borrow_mut();
            inner.online = online;
            if online {
                // Coming back online is a fresh start: a channel parked after
                // repeated rejections may retry (issue #186), and the old
                // delays say nothing about the new network.
                inner.auth_failure_count = 0;
                inner.backoff_index = 0;
            }
        }
        if !online {
            self.disconnect(true);
        } else if self.inner.borrow().enabled {
            self.connect();
        }
    }

    /// Start a connect attempt (discovery + auth + WebSocket) unless one is
    /// already running or push is not enabled/online.
    pub fn connect(&self) {
        let (generation, server, username, password, force_password_auth, tls) = {
            let mut inner = self.inner.borrow_mut();
            if !inner.enabled
                || !inner.online
                || inner.connection.is_some()
                || inner.server.is_empty()
            {
                // No configured server yet (the credentials arrive later, from
                // the keyring): there is nothing to connect to.
                return;
            }
            inner.generation += 1;
            let generation = inner.generation;
            inner.cancel_reconnect();
            inner.cancel_stable();
            if inner.tls.is_none() {
                inner.tls = Some(build_tls_config());
            }
            (
                generation,
                inner.server.clone(),
                inner.username.clone(),
                inner.password.clone(),
                inner.force_password_auth,
                inner.tls.clone().expect("tls built above"),
            )
        };
        self.on_state(PushState::Connecting, t("Discovering server push support…"));
        self.spawn_worker(
            generation,
            server,
            username,
            password,
            force_password_auth,
            tls,
        );
    }

    /// Close the push channel. `keep_enabled` keeps the configuration and
    /// reports that a dropped connection is waiting to be opened again, instead
    /// of DISABLED.
    pub fn disconnect(&self, keep_enabled: bool) {
        let dropped = {
            let mut inner = self.inner.borrow_mut();
            inner.generation += 1;
            inner.cancel_reconnect();
            inner.cancel_stable();
            inner.failures = 0;
            if !keep_enabled {
                inner.logged_unavailable = false;
            }
            let connection = inner.connection.take();
            if let Some(connection) = &connection {
                connection.stop.store(true, Ordering::SeqCst);
            }
            inner.force_password_auth = false;
            inner.auth_failure_count = 0;
            inner.backoff_index = 0;
            // The interval is for a server that keeps closing. A connection
            // we drop ourselves catches up as soon as it is back.
            inner.last_catch_up = None;
            // Nor does one held back from before: coming due before the next
            // connect, it would start the interval again.
            if let Some(pending) = inner.pending_catch_up.take() {
                pending.abort();
            }
            connection.is_some()
        };
        if !keep_enabled {
            self.on_state(PushState::Disabled, t("Disconnected"));
        } else if dropped {
            self.on_state(
                PushState::Reconnecting,
                t("Waiting for a network connection"),
            );
        }
    }

    fn spawn_worker(
        &self,
        generation: u64,
        server: String,
        username: String,
        password: String,
        force_password_auth: bool,
        tls: Arc<ClientConfig>,
    ) {
        let (tx, rx) = async_channel::unbounded::<PushEvent>();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let timing = self.inner.borrow().timing;
        std::thread::spawn(move || {
            push_worker_main(WorkerInputs {
                generation,
                server,
                username,
                password,
                force_password_auth,
                tls,
                timing,
                stop: worker_stop,
                tx,
            });
        });
        self.inner.borrow_mut().connection = Some(PushConnection { stop });
        self.spawn_consumer(generation, rx);
    }

    /// Drain worker events on the main context, discarding stale generations.
    fn spawn_consumer(&self, generation: u64, rx: async_channel::Receiver<PushEvent>) {
        let client = self.clone();
        glib::spawn_future_local(async move {
            while let Ok(event) = rx.recv().await {
                if event.generation != client.inner.borrow().generation {
                    continue;
                }
                client.handle_event(event);
            }
            client.worker_gone(generation);
        });
    }

    /// A worker reports how its connection ended before it returns. One that
    /// did not has panicked, and nobody else would reconnect.
    fn worker_gone(&self, generation: u64) {
        {
            let mut inner = self.inner.borrow_mut();
            if inner.generation != generation || inner.connection.is_none() {
                return;
            }
            inner.connection = None;
        }
        self.schedule_reconnect("The push worker stopped unexpectedly.".to_string());
    }

    fn handle_event(&self, event: PushEvent) {
        match event.kind {
            PushEventKind::DiscoverFailed(reason) => {
                self.clear_connection();
                self.schedule_reconnect(reason);
            }
            PushEventKind::AuthRequired => {
                self.clear_connection();
                self.credentials_rejected("The server rejected the credentials (HTTP 401).");
            }
            PushEventKind::LoginRejected { auth_mode } => {
                self.clear_connection();
                let reason = "The push server rejected the login.";
                // A rejected token says nothing about the app password.
                let token = auth_mode == AuthMode::PreAuth;
                self.inner.borrow_mut().force_password_auth = token;
                if token {
                    self.schedule_reconnect(reason.to_string());
                } else {
                    self.credentials_rejected(reason);
                }
            }
            PushEventKind::Unsupported => {
                self.clear_connection();
                self.on_state(
                    PushState::Unsupported,
                    t("This server does not offer a push channel."),
                );
                self.schedule_recheck();
            }
            PushEventKind::Authenticated => {
                let mut inner = self.inner.borrow_mut();
                inner.force_password_auth = false;
                inner.auth_failure_count = 0;
                drop(inner);
                self.watch_stability();
                self.on_state(PushState::Connected, t("Connected"));
                self.request_catch_up();
            }
            PushEventKind::FileNotification(file_ids) => {
                self.channel_works();
                let callback = self.inner.borrow().on_file_notification.clone();
                callback(file_ids);
            }
            PushEventKind::Notification => {
                self.channel_works();
                let callback = self.inner.borrow().on_notification.clone();
                callback();
            }
            PushEventKind::Closed {
                reason,
                auth_mode,
                authenticated,
            } => {
                self.clear_connection();
                if !authenticated {
                    // Closed before the answer to a pre-auth token: try the
                    // app password next.
                    self.inner.borrow_mut().force_password_auth = auth_mode == AuthMode::PreAuth;
                }
                self.schedule_reconnect(reason);
            }
        }
    }

    /// The server said that the credentials are wrong. One answer is not
    /// enough to set the channel aside for an hour: a proxy or a server that is
    /// starting may give it too.
    fn credentials_rejected(&self, reason: &str) {
        let exhausted = {
            let mut inner = self.inner.borrow_mut();
            inner.auth_failure_count += 1;
            inner.auth_failure_count >= MAX_PUSH_AUTH_ATTEMPTS
        };
        if !exhausted {
            self.schedule_reconnect(reason.to_string());
            return;
        }
        self.note_failure(reason);
        self.on_state(
            PushState::AuthRequired,
            t("Push authentication failed after several attempts."),
        );
        self.schedule_recheck();
    }

    /// The channel delivered something or lasted, so the next failure is a new
    /// one. Authenticating is not enough: notify_push does it before closing
    /// on a user over the connection limit, and a proxy may cut a stream right
    /// after its headers.
    fn channel_works(&self) {
        let recovered = {
            let mut inner = self.inner.borrow_mut();
            inner.backoff_index = 0;
            inner.failures = 0;
            std::mem::take(&mut inner.logged_unavailable)
        };
        if recovered {
            self.log("push channel works again");
        }
    }

    fn watch_stability(&self) {
        let wait = self.inner.borrow().stable_connection;
        let client = self.clone();
        let handle = glib::MainContext::ref_thread_default().spawn_local(async move {
            glib::timeout_future(wait).await;
            client.inner.borrow_mut().stable = None;
            client.channel_works();
        });
        let mut inner = self.inner.borrow_mut();
        inner.cancel_stable();
        inner.stable = Some(handle);
    }

    /// The server does not repeat the notices sent while nobody was listening,
    /// so every connect asks for them as if one had arrived. A request inside
    /// the interval is delayed to its end, not dropped.
    fn request_catch_up(&self) {
        let wait = {
            let inner = self.inner.borrow();
            inner.last_catch_up.map_or(Duration::ZERO, |last| {
                inner.catch_up_interval.saturating_sub(last.elapsed())
            })
        };
        if wait.is_zero() {
            if let Some(pending) = self.inner.borrow_mut().pending_catch_up.take() {
                pending.abort();
            }
            self.catch_up();
            return;
        }
        if self.inner.borrow().pending_catch_up.is_some() {
            return;
        }
        let client = self.clone();
        let context = glib::MainContext::ref_thread_default();
        let handle = context.spawn_local(async move {
            glib::timeout_future(wait).await;
            client.inner.borrow_mut().pending_catch_up = None;
            client.catch_up();
        });
        self.inner.borrow_mut().pending_catch_up = Some(handle);
    }

    fn catch_up(&self) {
        let (on_file_notification, on_notification) = {
            let mut inner = self.inner.borrow_mut();
            inner.last_catch_up = Some(Instant::now());
            (
                inner.on_file_notification.clone(),
                inner.on_notification.clone(),
            )
        };
        on_file_notification(Vec::new());
        on_notification();
    }

    fn schedule_reconnect(&self, reason: String) {
        let delay = {
            let mut inner = self.inner.borrow_mut();
            if !inner.enabled || !inner.online {
                return;
            }
            let delay = jittered(backoff_seconds(inner.backoff_index));
            inner.backoff_index += 1;
            delay
        };
        self.note_failure(&reason);
        self.on_state(
            PushState::Reconnecting,
            t("Reconnecting in {seconds} seconds")
                .replace("{seconds}", &(delay.ceil() as u64).to_string()),
        );
        self.reconnect_after(delay);
    }

    /// Ask again much later, keeping the state shown.
    fn schedule_recheck(&self) {
        self.reconnect_after(jittered(RECHECK_SECONDS));
    }

    fn reconnect_after(&self, seconds: f64) {
        self.cancel_reconnect();
        let scale = self.inner.borrow().backoff_scale;
        let client = self.clone();
        let context = glib::MainContext::ref_thread_default();
        let handle = context.spawn_local(async move {
            glib::timeout_future(Duration::from_millis((seconds * 1000.0 * scale) as u64)).await;
            client.reconnect();
        });
        self.inner.borrow_mut().reconnect = Some(handle);
    }

    /// Log the failure that makes the channel unavailable, not each attempt.
    fn note_failure(&self, reason: &str) {
        let reason = {
            let mut inner = self.inner.borrow_mut();
            inner.failures += 1;
            if inner.logged_unavailable || inner.failures < UNAVAILABLE_AFTER {
                return;
            }
            inner.logged_unavailable = true;
            Redactor::from_secrets([inner.password.as_str()]).redact(reason)
        };
        let reason: String = reason
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MAX_REASON_CHARS)
            .collect();
        self.log(&format!("push channel unavailable, retrying: {reason}"));
    }

    fn log(&self, line: &str) {
        let callback = self.inner.borrow().on_log.clone();
        if let Some(callback) = callback {
            callback(line);
        }
    }

    fn reconnect(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.reconnect = None;
        inner.connection = None;
        drop(inner);
        self.connect();
    }

    fn cancel_reconnect(&self) {
        self.inner.borrow_mut().cancel_reconnect();
    }

    fn clear_connection(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.connection = None;
        inner.cancel_stable();
    }

    fn on_state(&self, state: PushState, message: impl Into<String>) {
        let callback = self.inner.borrow().on_state.clone();
        callback(state, message.into());
    }

    #[cfg(test)]
    fn set_catch_up_interval(&self, interval: Duration) {
        self.inner.borrow_mut().catch_up_interval = interval;
    }

    #[cfg(test)]
    fn set_backoff_scale(&self, scale: f64) {
        self.inner.borrow_mut().backoff_scale = scale;
    }
}

impl PushInner {
    fn cancel_stable(&mut self) {
        if let Some(handle) = self.stable.take() {
            handle.abort();
        }
    }

    fn cancel_reconnect(&mut self) {
        if let Some(handle) = self.reconnect.take() {
            handle.abort();
        }
    }
}

/// Build a `rustls` client configuration trusting the system roots.
fn build_tls_config() -> Arc<ClientConfig> {
    let mut root_store = RootCertStore::empty();
    let certificates = rustls_native_certs::load_native_certs();
    root_store.add_parsable_certificates(certificates.certs);
    Arc::new(
        ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth(),
    )
}

/// Everything a worker thread needs to run one connect attempt.
struct WorkerInputs {
    generation: u64,
    server: String,
    username: String,
    password: String,
    force_password_auth: bool,
    tls: Arc<ClientConfig>,
    timing: PushTiming,
    stop: Arc<AtomicBool>,
    tx: async_channel::Sender<PushEvent>,
}

/// The full connect pipeline of one worker: discovery, pre-auth, handshake,
/// authentication and the message loop. Runs on its own thread.
fn push_worker_main(inputs: WorkerInputs) {
    let WorkerInputs {
        generation,
        server,
        username,
        password,
        force_password_auth,
        tls,
        timing,
        stop,
        tx,
    } = inputs;
    let capabilities_url = format!(
        "{}/ocs/v2.php/cloud/capabilities?format=json",
        server.trim_end_matches('/')
    );
    let authorization = basic_authorization(&username, &password);
    let headers = [
        ("Accept", "application/json"),
        ("OCS-APIREQUEST", "true"),
        ("Authorization", authorization.as_str()),
    ];

    let response = match http_request(
        &capabilities_url,
        "GET",
        &headers,
        &tls,
        &Limit::new(&stop, timing.request),
    ) {
        Ok(response) => response,
        Err(reason) => {
            let _ = tx.send_blocking(PushEvent {
                generation,
                kind: PushEventKind::DiscoverFailed(reason),
            });
            return;
        }
    };
    if response.status == 401 {
        let _ = tx.send_blocking(PushEvent {
            generation,
            kind: PushEventKind::AuthRequired,
        });
        return;
    }
    if !(200..300).contains(&response.status) {
        let _ = tx.send_blocking(PushEvent {
            generation,
            kind: PushEventKind::DiscoverFailed(format!(
                "Capabilities returned HTTP {}.",
                response.status
            )),
        });
        return;
    }
    let endpoints = match parse_capabilities(&response.body) {
        Ok(Some(endpoints)) => endpoints,
        Ok(None) => {
            // No notify_push block. OpenCloud announces its own channel in the
            // very same payload (`core.support-sse`), so switching transports
            // costs no extra round trip (issue #346).
            match parse_capabilities_sse(&response.body) {
                Ok(true) => {
                    sse_worker_main(SseWorkerInputs {
                        generation,
                        server,
                        authorization,
                        tls,
                        timing,
                        stop,
                        tx,
                    });
                }
                Ok(false) => {
                    let _ = tx.send_blocking(PushEvent {
                        generation,
                        kind: PushEventKind::Unsupported,
                    });
                }
                Err(reason) => {
                    let _ = tx.send_blocking(PushEvent {
                        generation,
                        kind: PushEventKind::DiscoverFailed(reason),
                    });
                }
            }
            return;
        }
        Err(reason) => {
            let _ = tx.send_blocking(PushEvent {
                generation,
                kind: PushEventKind::DiscoverFailed(reason),
            });
            return;
        }
    };
    if let Err(reason) = validate_push_transport(&server, &endpoints.websocket) {
        let _ = tx.send_blocking(PushEvent {
            generation,
            kind: PushEventKind::DiscoverFailed(reason),
        });
        return;
    }

    let mut pre_auth_token: Option<String> = None;
    if let Some(pre_auth_url) = &endpoints.pre_auth {
        if !force_password_auth {
            match http_request(
                pre_auth_url,
                "POST",
                &headers,
                &tls,
                &Limit::new(&stop, timing.request),
            ) {
                Ok(response) if (200..300).contains(&response.status) => {
                    pre_auth_token = parse_pre_auth_token(&response.body);
                }
                Ok(_) | Err(_) => {}
            }
        }
    }
    let auth_mode = if pre_auth_token.is_some() {
        AuthMode::PreAuth
    } else {
        AuthMode::Password
    };

    let mut websocket = match open_websocket(
        &endpoints.websocket,
        &tls,
        &Limit::new(&stop, timing.request),
    ) {
        Ok(websocket) => websocket,
        Err(reason) => {
            let _ = tx.send_blocking(PushEvent {
                generation,
                kind: PushEventKind::DiscoverFailed(reason),
            });
            return;
        }
    };

    // notify_push always reads two messages: a token goes in the place of the
    // password, after an empty user name.
    let (login_user, login_secret) = match pre_auth_token {
        Some(token) => (String::new(), token),
        None => (username, password),
    };
    let send_auth = websocket
        .send(Message::text(login_user))
        .and_then(|()| websocket.send(Message::text(login_secret)));
    if let Err(error) = send_auth {
        let _ = tx.send_blocking(PushEvent {
            generation,
            kind: PushEventKind::DiscoverFailed(format!(
                "Failed to send push credentials: {error}"
            )),
        });
        return;
    }

    let mut authenticated = false;
    let login_limit = Limit::new(&stop, timing.login);
    // What the server said that is not a notice: why it is about to close.
    let mut server_message: Option<String> = None;
    let closing = |reason: String, server_message: &Option<String>| match server_message {
        Some(message) => format!("{reason} The server said: {message}"),
        None => reason,
    };
    // Issue #186: track the last inbound activity (any text/ping/pong) so a
    // half-dead connection (no pongs, no server pings) is detected and
    // torn down; the main side reconnects through the existing backoff.
    let mut last_activity = Instant::now();
    loop {
        if stop.load(Ordering::SeqCst) {
            graceful_close(&mut websocket);
            return;
        }
        // Heartbeat: if nothing has arrived for the timeout, the connection is
        // dead (or the server stopped sending pings). Close so the main side
        // reconnects rather than silently missing all notifications.
        let silent = last_activity.elapsed() > timing.heartbeat;
        if silent || (!authenticated && login_limit.remaining().is_zero()) {
            let reason = if silent {
                "Push heartbeat timed out: no activity from the server."
            } else {
                "The push server did not answer the login."
            };
            let _ = tx.send_blocking(PushEvent {
                generation,
                kind: PushEventKind::Closed {
                    reason: closing(reason.to_string(), &server_message),
                    auth_mode,
                    authenticated,
                },
            });
            graceful_close(&mut websocket);
            return;
        }
        match websocket.read() {
            Ok(Message::Text(text)) => {
                last_activity = Instant::now();
                let text = text.as_str().trim();
                if text == "authenticated" {
                    authenticated = true;
                    // Issue #183: opt in to the modern file-id notifications so
                    // a change can be routed to the exact folder (the official
                    // client sends `listen n_id` right after authenticating).
                    let _ = websocket.send(Message::text("listen n_id"));
                    let _ = tx.send_blocking(PushEvent {
                        generation,
                        kind: PushEventKind::Authenticated,
                    });
                } else if text == "notify_file" {
                    let _ = tx.send_blocking(PushEvent {
                        generation,
                        kind: PushEventKind::FileNotification(Vec::new()),
                    });
                } else if text == "notify_file_id" || text.starts_with("notify_file_id ") {
                    // Issue #183: the modern hint carries a JSON array of
                    // numeric file ids (`notify_file_id [141, 142]`). Parse it
                    // so the event can be routed to the folder that contains
                    // the file; an empty or unparsable list falls back to the
                    // legacy fan-out (empty ids).
                    let ids = text
                        .strip_prefix("notify_file_id")
                        .map(parse_file_id_list)
                        .unwrap_or_default();
                    let _ = tx.send_blocking(PushEvent {
                        generation,
                        kind: PushEventKind::FileNotification(ids),
                    });
                } else if text == "notify_notification" {
                    let _ = tx.send_blocking(PushEvent {
                        generation,
                        kind: PushEventKind::Notification,
                    });
                } else if text == INVALID_CREDENTIALS && !authenticated {
                    let _ = tx.send_blocking(PushEvent {
                        generation,
                        kind: PushEventKind::LoginRejected { auth_mode },
                    });
                    graceful_close(&mut websocket);
                    return;
                } else if !text.starts_with("notify_") {
                    server_message = Some(text.chars().take(200).collect());
                }
            }
            Ok(Message::Ping(_)) => {
                last_activity = Instant::now();
                let _ = websocket.flush();
            }
            Ok(Message::Pong(_)) | Ok(Message::Frame(_)) | Ok(Message::Binary(_)) => {
                last_activity = Instant::now();
            }
            Ok(Message::Close(_)) => break,
            Err(tungstenite::Error::ConnectionClosed) => break,
            Err(tungstenite::Error::Io(error)) if is_would_block(&error) => continue,
            Err(error) => {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let _ = tx.send_blocking(PushEvent {
                    generation,
                    kind: PushEventKind::Closed {
                        reason: closing(
                            format!("Push connection closed with error: {error}."),
                            &server_message,
                        ),
                        auth_mode,
                        authenticated,
                    },
                });
                return;
            }
        }
    }
    if stop.load(Ordering::SeqCst) {
        return;
    }
    let _ = tx.send_blocking(PushEvent {
        generation,
        kind: PushEventKind::Closed {
            reason: closing("Push connection closed.".to_string(), &server_message),
            auth_mode,
            authenticated,
        },
    });
}

/// Perform the tolerant WebSocket handshake on a fresh connection.
fn open_websocket(
    url: &str,
    tls: &Arc<ClientConfig>,
    limit: &Limit,
) -> Result<WebSocket<PushStream>, String> {
    let parts = parse_url(url)?;
    let mut stream = connect_stream(&parts, tls, limit)?;
    let key = generate_websocket_key();
    let request = build_handshake_request(&parts, &key);
    write_stream(&mut stream, request.as_bytes())?;
    let (head, tail) = read_until_headers_done(&mut stream, limit)?;
    let head = parse_http_head(&head)?;
    verify_websocket_handshake(&head, &key)?;
    let websocket = WebSocket::from_partially_read(
        stream,
        tail,
        Role::Client,
        Some(
            WebSocketConfig::default()
                .max_message_size(Some(MAX_EVENT_BYTES))
                .max_frame_size(Some(MAX_EVENT_BYTES)),
        ),
    );
    Ok(websocket)
}

/// Send a close frame (best effort) before shutting the connection down.
fn graceful_close(websocket: &mut WebSocket<PushStream>) {
    let _ = websocket.close(Some(CloseFrame {
        code: CloseCode::Normal,
        reason: "Application state changed".into(),
    }));
    let _ = websocket.flush();
}

/// Generate a random `Sec-WebSocket-Key` (base64 of 16 random bytes, RFC 6455).
fn generate_websocket_key() -> String {
    let nonce: [u8; 16] = rand::random();
    data_encoding::BASE64.encode(&nonce)
}

/// Inputs of one SSE worker thread (issue #346).
///
/// Shorter than [`WorkerInputs`]: the stream authenticates with the same HTTP
/// header that fetched the capabilities, so there is no pre-auth token to
/// negotiate and no password fallback to force.
struct SseWorkerInputs {
    generation: u64,
    server: String,
    authorization: String,
    tls: Arc<ClientConfig>,
    timing: PushTiming,
    stop: Arc<AtomicBool>,
    tx: async_channel::Sender<PushEvent>,
}

/// Read `core.support-sse` out of a capabilities response body.
fn parse_capabilities_sse(body: &[u8]) -> Result<bool, String> {
    let payload: Value =
        serde_json::from_slice(body).map_err(|e| format!("Invalid capabilities response: {e}"))?;
    parse_sse_capability(&payload)
}

/// The OpenCloud counterpart of the notify_push message loop: one long-lived
/// authenticated GET whose body is an event stream.
///
/// Reuses the machinery around it unchanged. Every change event becomes a
/// [`PushEventKind::FileNotification`] with no ids, which is the same "a remote
/// change happened somewhere" fan-out a legacy `notify_file` hint produces, so
/// the main thread, the scheduler and the UI need to know nothing about the
/// transport.
fn sse_worker_main(inputs: SseWorkerInputs) {
    let SseWorkerInputs {
        generation,
        server,
        authorization,
        tls,
        timing,
        stop,
        tx,
    } = inputs;

    let fail = |reason: String| {
        let _ = tx.send_blocking(PushEvent {
            generation,
            kind: PushEventKind::DiscoverFailed(reason),
        });
    };
    let closed = |reason: String| {
        let _ = tx.send_blocking(PushEvent {
            generation,
            kind: PushEventKind::Closed {
                reason,
                // The stream carries its credentials in a header, so there is
                // no pre-auth token whose failure would justify a retry with
                // the password: every close is just a reconnect.
                auth_mode: AuthMode::Password,
                authenticated: true,
            },
        });
    };

    // Turning frames into events, called both for the bytes that shared the
    // read with the response headers and for every read after it.
    let deliver = |decoded: &mut Vec<u8>, liveness: &mut SseLiveness, now_ms: u64| {
        for frame in take_sse_frames(decoded) {
            match frame {
                // Only proof of life, but that is exactly what the liveness
                // tracker needs to learn the cadence.
                SseFrame::Comment(_) => liveness.note_comment(now_ms),
                SseFrame::Event { name, .. } => {
                    let name = name.unwrap_or_default();
                    if is_remote_change_event(&name) {
                        let _ = tx.send_blocking(PushEvent {
                            generation,
                            kind: PushEventKind::FileNotification(Vec::new()),
                        });
                    }
                }
            }
        }
    };

    let url = sse_subscribe_url(&server);
    let parts = match parse_url(&url) {
        Ok(parts) => parts,
        Err(reason) => return fail(reason),
    };
    let limit = Limit::new(&stop, timing.request);
    let mut stream = match connect_stream(&parts, &tls, &limit) {
        Ok(stream) => stream,
        Err(reason) => return fail(reason),
    };
    let request = build_http_request(
        "GET",
        &parts,
        &[
            ("Accept", "text/event-stream"),
            // Without it an intermediate cache may buffer the whole response,
            // which for a stream means nothing is delivered until it ends.
            ("Cache-Control", "no-cache"),
            ("OCS-APIREQUEST", "true"),
            ("Authorization", authorization.as_str()),
        ],
    );
    if let Err(reason) = write_stream(&mut stream, request.as_bytes()) {
        return fail(reason);
    }
    let (head, tail) = match read_until_headers_done(&mut stream, &limit) {
        Ok(parts) => parts,
        Err(reason) => return fail(reason),
    };
    let head = match parse_http_head(&head) {
        Ok(head) => head,
        Err(reason) => return fail(reason),
    };
    if head.status == 401 {
        let _ = tx.send_blocking(PushEvent {
            generation,
            kind: PushEventKind::AuthRequired,
        });
        return;
    }
    if let Err(reason) = validate_sse_response(&head) {
        return fail(reason);
    }

    // The headers arrive in the same read as the first body bytes, so whatever
    // came after them is already part of the stream.
    let mut framing = BodyFraming::from_head(&head);
    let mut raw = tail;
    let mut decoded: Vec<u8> = Vec::new();
    if let Err(reason) = framing.decode(&mut raw, &mut decoded) {
        return fail(reason);
    }
    let _ = tx.send_blocking(PushEvent {
        generation,
        kind: PushEventKind::Authenticated,
    });

    let started = Instant::now();
    let mut liveness = SseLiveness::new(0);
    // A server is free to put the first frames in the same packet as the
    // response headers, so they are delivered now: waiting for a read that may
    // never come would drop them.
    deliver(&mut decoded, &mut liveness, 0);
    if let BodyFraming::Chunked(decoder) = &framing {
        if decoder.finished() {
            return closed("The event stream ended.".to_string());
        }
    }
    let mut chunk = [0u8; 4096];
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let now_ms = started.elapsed().as_millis() as u64;
        if liveness.is_stale(now_ms) {
            return closed(
                "The event stream went silent between keepalives; reconnecting.".to_string(),
            );
        }
        match read_tick(&mut stream, &mut chunk, &stop) {
            // A read timeout: no bytes this tick, which on a stream is the
            // normal state of affairs rather than a problem.
            Ok(None) => continue,
            Ok(Some(0)) => return closed("The server closed the event stream.".to_string()),
            Ok(Some(read)) => {
                liveness.note_activity(now_ms);
                raw.extend_from_slice(&chunk[..read]);
                if let Err(reason) = framing.decode(&mut raw, &mut decoded) {
                    return closed(reason);
                }
                deliver(&mut decoded, &mut liveness, now_ms);
                // What is left is one unfinished event or chunk size.
                if decoded.len() > MAX_EVENT_BYTES || raw.len() > MAX_LINE_BYTES {
                    return closed("The server sent an event that is too large.".to_string());
                }
                if let BodyFraming::Chunked(decoder) = &framing {
                    if decoder.finished() {
                        return closed("The event stream ended.".to_string());
                    }
                }
            }
            Err(reason) => {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                return closed(reason);
            }
        }
    }
}

/// One read attempt that hands control back on a timeout.
///
/// [`read_retry`] loops until bytes arrive, which is right for a body of known
/// length and wrong for a stream: the loop has to check liveness and the stop
/// flag between reads. `Ok(None)` means the read timed out with nothing to
/// show, `Ok(Some(0))` that the peer closed.
fn read_tick(
    stream: &mut impl Read,
    chunk: &mut [u8],
    stop: &AtomicBool,
) -> Result<Option<usize>, String> {
    if stop.load(Ordering::SeqCst) {
        return Err("Push connection stopped.".to_string());
    }
    match stream.read(chunk) {
        Ok(read) => Ok(Some(read)),
        Err(error) if is_would_block(&error) => Ok(None),
        Err(error) => Err(format!("Read failed: {error}")),
    }
}

fn parse_capabilities(body: &[u8]) -> Result<Option<PushEndpoints>, String> {
    let payload: Value =
        serde_json::from_slice(body).map_err(|e| format!("Invalid capabilities response: {e}"))?;
    parse_push_capability(&payload)
}

/// Parse the id list trailing a `notify_file_id` hint.
///
/// The server sends `notify_file_id [141, 142]` (a JSON array of numeric
/// file ids). Anything that is not a JSON array of integers yields an empty
/// list, which the caller treats as the legacy "unknown file" fan-out.
fn parse_file_id_list(trailing: &str) -> Vec<i64> {
    let trimmed = trailing.trim();
    if !trimmed.starts_with('[') {
        return Vec::new();
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return Vec::new();
    };
    let Some(array) = value.as_array() else {
        return Vec::new();
    };
    array.iter().filter_map(|entry| entry.as_i64()).collect()
}

/// Extract the pre-auth token from the response body (plain text or JSON).
///
/// Mirrors `_request_pre_auth`: a JSON body yields `token` or
/// `ocs.data.token`; any other text is used verbatim.
fn parse_pre_auth_token(body: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(body).trim().to_string();
    if text.starts_with('{') {
        let Ok(data) = serde_json::from_str::<Value>(&text) else {
            return None;
        };
        return json_token(&data);
    }
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Read `token` (or `ocs.data.token`) out of a parsed JSON payload.
fn json_token(data: &Value) -> Option<String> {
    let top = data
        .get("token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if top.is_some() {
        return top;
    }
    data.get("ocs")
        .and_then(|ocs| ocs.get("data"))
        .and_then(|data| data.get("token"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Let the kernel notice a peer that is gone (issue #401). An OpenCloud stream
/// is silent for hours by default, and a router that forgets the connection
/// tells nobody. Dead connections fail about two minutes after the last byte.
fn enable_tcp_keepalive(tcp: &TcpStream) {
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(15))
        .with_retries(4);
    let _ = SockRef::from(tcp).set_tcp_keepalive(&keepalive);
}

/// Open a TCP (and TLS when `wss`) connection to the URL authority.
fn connect_stream(
    parts: &UrlParts,
    tls: &Arc<ClientConfig>,
    limit: &Limit,
) -> Result<PushStream, String> {
    let addrs = (parts.host.as_str(), parts.port)
        .to_socket_addrs()
        .map_err(|error| format!("Could not resolve {}: {error}", parts.host))?;
    let mut last_error = None;
    for addr in addrs {
        limit.check()?;
        let timeout = limit.remaining().clamp(READ_TICK, Duration::from_secs(10));
        let tcp = match TcpStream::connect_timeout(&addr, timeout) {
            Ok(tcp) => tcp,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(READ_TICK));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(30)));
        enable_tcp_keepalive(&tcp);
        if parts.scheme == "wss" || parts.scheme == "https" {
            let server_name = ServerName::try_from(parts.host.clone())
                .map_err(|_| format!("Invalid TLS server name: {}", parts.host))?;
            let connection = ClientConnection::new(Arc::clone(tls), server_name)
                .map_err(|error| format!("TLS setup failed: {error}"))?;
            let mut stream = StreamOwned::new(connection, tcp);
            let mut socket = LimitedSocket {
                socket: &mut stream.sock,
                limit,
            };
            while stream.conn.is_handshaking() {
                match stream.conn.complete_io(&mut socket) {
                    Err(error) if !is_would_block(&error) => {
                        return Err(format!("TLS handshake failed: {error}"));
                    }
                    _ => {}
                }
            }
            return Ok(PushStream::Rustls(stream));
        }
        return Ok(PushStream::Plain(tcp));
    }
    Err(format!(
        "Could not connect to {}:{}: {}",
        parts.host,
        parts.port,
        last_error.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// A parsed HTTP response (status + decoded body).
struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

/// Perform one HTTP/1.1 request over a fresh TLS/plain connection.
fn http_request(
    url: &str,
    method: &str,
    headers: &[(&str, &str)],
    tls: &Arc<ClientConfig>,
    limit: &Limit,
) -> Result<HttpResponse, String> {
    let parts = parse_url(url)?;
    let mut stream = connect_stream(&parts, tls, limit)?;
    let request = build_http_request(method, &parts, headers);
    write_stream(&mut stream, request.as_bytes())?;
    let (head, mut body) = read_until_headers_done(&mut stream, limit)?;
    let head = parse_http_head(&head)?;
    decode_body(&head, &mut body, &mut stream, limit)?;
    Ok(HttpResponse {
        status: head.status,
        body,
    })
}

/// Read the rest of an HTTP body according to the framing headers.
fn decode_body(
    head: &HttpHead,
    body: &mut Vec<u8>,
    stream: &mut PushStream,
    limit: &Limit,
) -> Result<(), String> {
    if let Some(length) = header_values(head, "content-length")
        .next()
        .and_then(|value| value.trim().parse::<usize>().ok())
    {
        if length > MAX_BODY_BYTES {
            return Err("The response is too large.".to_string());
        }
        if body.len() < length {
            let mut pending = read_exact_within(stream, length - body.len(), limit)?;
            body.append(&mut pending);
        }
        body.truncate(length);
        return Ok(());
    }
    let chunked = header_values(head, "transfer-encoding").any(|value| {
        value
            .split(',')
            .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
    });
    if chunked {
        *body = decode_chunked(body, stream, limit)?;
    } else {
        let mut tail = read_until_close(stream, limit)?;
        body.append(&mut tail);
    }
    Ok(())
}

/// Read until the header terminator, returning `(head, tail)` where `tail` is
/// any bytes already read past the blank line (they belong to the body or to
/// the WebSocket stream).
fn read_until_headers_done(
    stream: &mut impl Read,
    limit: &Limit,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match read_retry(stream, &mut chunk, limit)? {
            0 => return Err("Connection closed before the response headers.".to_string()),
            n => {
                buffer.extend_from_slice(&chunk[..n]);
                if let Some(position) = find_subsequence(&buffer, b"\r\n\r\n") {
                    let tail = buffer.split_off(position + 4);
                    return Ok((buffer, tail));
                }
                if buffer.len() > 128 * 1024 {
                    return Err("Response headers too large.".to_string());
                }
            }
        }
    }
}

/// Read exactly `length` bytes, tolerating read timeouts within `limit`.
fn read_exact_within(
    stream: &mut impl Read,
    length: usize,
    limit: &Limit,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(length);
    let mut chunk = [0u8; 4096];
    while out.len() < length {
        match read_retry(stream, &mut chunk, limit)? {
            0 => return Err("Connection closed before the response body.".to_string()),
            n => out.extend_from_slice(&chunk[..n]),
        }
    }
    out.truncate(length);
    Ok(out)
}

/// Read until the peer closes the connection.
fn read_until_close(stream: &mut impl Read, limit: &Limit) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match read_retry(stream, &mut chunk, limit)? {
            0 => return Ok(out),
            n => out.extend_from_slice(&chunk[..n]),
        }
        if out.len() > MAX_BODY_BYTES {
            return Err("The response is too large.".to_string());
        }
    }
}

/// Read one chunk from the stream, retrying on timeouts within `limit`.
fn read_retry(stream: &mut impl Read, chunk: &mut [u8], limit: &Limit) -> Result<usize, String> {
    loop {
        limit.check()?;
        match stream.read(chunk) {
            Ok(n) => return Ok(n),
            Err(error) if is_would_block(&error) => continue,
            Err(error) => return Err(format!("Read failed: {error}")),
        }
    }
}

/// Decode a chunked transfer-encoding body (`body` already holds the prefix).
fn decode_chunked(
    body: &mut Vec<u8>,
    stream: &mut impl Read,
    limit: &Limit,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let size_line = take_line(body, stream, limit)?;
        let size = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size, 16)
            .map_err(|_| format!("Malformed chunk size: {size_line}"))?;
        if size == 0 {
            loop {
                let trailer = take_line(body, stream, limit)?;
                if trailer.is_empty() {
                    break;
                }
            }
            return Ok(out);
        }
        if size > MAX_BODY_BYTES - out.len() {
            return Err("The response is too large.".to_string());
        }
        ensure_buffered(body, stream, size + 2, limit)?;
        out.extend_from_slice(&body[..size]);
        body.drain(..size + 2);
    }
}

/// Ensure `pending` holds at least `n` bytes, reading from `stream` as needed.
fn ensure_buffered(
    pending: &mut Vec<u8>,
    stream: &mut impl Read,
    n: usize,
    limit: &Limit,
) -> Result<(), String> {
    while pending.len() < n {
        let mut chunk = [0u8; 4096];
        let got = read_retry(stream, &mut chunk, limit)?;
        if got == 0 {
            return Err("Connection closed inside a chunk.".to_string());
        }
        pending.extend_from_slice(&chunk[..got]);
    }
    Ok(())
}

/// Extract one `\r\n`-terminated line from `pending` (reading more if needed).
fn take_line(
    pending: &mut Vec<u8>,
    stream: &mut impl Read,
    limit: &Limit,
) -> Result<String, String> {
    loop {
        if let Some(position) = find_subsequence(pending, b"\r\n") {
            let line: Vec<u8> = pending.drain(..position).collect();
            pending.drain(..2);
            return Ok(String::from_utf8_lossy(&line).into_owned());
        }
        if pending.len() > MAX_LINE_BYTES {
            return Err("The response has a line that is too long.".to_string());
        }
        // What is buffered has no whole line, so asking for less than one more
        // byte would read nothing and loop for ever.
        ensure_buffered(pending, stream, pending.len() + 1, limit)?;
    }
}

fn write_stream(stream: &mut impl Write, data: &[u8]) -> Result<(), String> {
    stream
        .write_all(data)
        .map_err(|error| format!("Write failed: {error}"))
}

fn is_would_block(error: &io::Error) -> bool {
    // Not `TimedOut`: that is the kernel giving up on a dead connection, while
    // a read timeout is `WouldBlock`.
    error.kind() == io::ErrorKind::WouldBlock
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Build the WebSocket upgrade request (RFC 6455 client opening handshake).
fn build_handshake_request(parts: &UrlParts, key: &str) -> String {
    format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: {key}\r\n\
         \r\n",
        path = parts.path,
        authority = host_authority(parts),
    )
}

/// Build a plain HTTP/1.1 request (used for capabilities and pre-auth).
fn build_http_request(method: &str, parts: &UrlParts, headers: &[(&str, &str)]) -> String {
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n",
        path = parts.path,
        authority = host_authority(parts),
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request
}

/// The `Host` header value: an IPv6 literal goes in brackets, and the port is
/// included unless it is the default one of the scheme.
fn host_authority(parts: &UrlParts) -> String {
    let host = if parts.host.contains(':') {
        format!("[{}]", parts.host)
    } else {
        parts.host.clone()
    };
    let default = match parts.scheme.as_str() {
        "https" | "wss" => 443,
        _ => 80,
    };
    if parts.port == default {
        host
    } else {
        format!("{host}:{}", parts.port)
    }
}

/// A private main context for tests that may leave a push worker running.
///
/// A worker waking a task holds a temporary reference to its context. If the
/// test drops the last other one meanwhile, the worker destroys the context,
/// drops a task bound to the test thread and aborts the whole run. One leaked
/// reference keeps that from happening.
#[cfg(test)]
pub(crate) fn test_main_context() -> glib::MainContext {
    let context = glib::MainContext::new();
    std::mem::forget(context.clone());
    context
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::net::{Shutdown, SocketAddr, TcpListener};
    use std::sync::atomic::AtomicUsize;
    use std::thread::JoinHandle;
    use std::time::Instant;

    /// Serialize the GLib-pumping tests: `glib::timeout_add_local` briefly
    /// acquires the process-global default context, which is not re-entrant
    /// across threads.
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    type TestStates = Rc<RefCell<Vec<(PushState, String)>>>;
    type TestNotifications = Rc<Cell<u32>>;
    type TestFailures = Rc<RefCell<Vec<String>>>;
    /// The two messages of each login.
    type TestLogins = Arc<std::sync::Mutex<Vec<[String; 2]>>>;

    fn test_tls_config() -> Arc<ClientConfig> {
        Arc::new(
            ClientConfig::builder()
                .with_root_certificates(RootCertStore::empty())
                .with_no_client_auth(),
        )
    }

    fn test_client(provider: Provider) -> (NotifyPushClient, TestStates, TestNotifications) {
        let states = Rc::new(RefCell::new(Vec::new()));
        let notifications = Rc::new(Cell::new(0));
        let states_clone = Rc::clone(&states);
        let notifications_clone = Rc::clone(&notifications);
        let client = NotifyPushClient::new(
            provider,
            move |_file_ids| {
                notifications_clone.set(notifications_clone.get() + 1);
            },
            || {},
            move |state, message| {
                states_clone.borrow_mut().push((state, message));
            },
        );
        (client, states, notifications)
    }

    // ---- backoff and provider support ----------------------------------------

    #[test]
    fn backoff_seconds_caps_at_the_maximum() {
        assert_eq!(backoff_seconds(0), 2);
        assert_eq!(backoff_seconds(1), 5);
        assert_eq!(backoff_seconds(2), 10);
        assert_eq!(backoff_seconds(3), 30);
        assert_eq!(backoff_seconds(4), 60);
        assert_eq!(backoff_seconds(5), 300);
        assert_eq!(backoff_seconds(6), 300);
        assert_eq!(backoff_seconds(100), 300);
    }

    #[test]
    fn both_providers_have_a_remote_change_channel() {
        // Issue #346: OpenCloud used to have none, so the three predicates
        // below were one. They are not interchangeable any more.
        assert!(remote_push_supported(Provider::Nextcloud));
        assert!(remote_push_supported(Provider::OpenCloud));
    }

    #[test]
    fn only_nextcloud_has_the_notifications_api() {
        // Having a change channel says nothing about serving
        // `/ocs/v2.php/apps/notifications` (issue #31's watcher).
        assert!(server_notifications_supported(Provider::Nextcloud));
        assert!(!server_notifications_supported(Provider::OpenCloud));
    }

    #[test]
    fn only_nextcloud_replaces_the_interval_poll() {
        // The SSE stream has no ping/pong and its keepalive is off by default,
        // so a zombie stream is indistinguishable from an idle one: the poll
        // has to stay armed as the safety net (issue #185 vs issue #346).
        assert!(push_suppresses_interval_poll(Provider::Nextcloud));
        assert!(!push_suppresses_interval_poll(Provider::OpenCloud));
    }

    #[test]
    fn pre_auth_token_parses_text_and_json() {
        assert_eq!(
            parse_pre_auth_token(b"plain-token"),
            Some("plain-token".to_string())
        );
        assert_eq!(
            parse_pre_auth_token(br#"{"token":"json-token"}"#),
            Some("json-token".to_string())
        );
        assert_eq!(
            parse_pre_auth_token(br#"{"ocs":{"data":{"token":"nested-token"}}}"#),
            Some("nested-token".to_string())
        );
        assert_eq!(parse_pre_auth_token(b""), None);
        assert_eq!(parse_pre_auth_token(br#"{"broken"#), None);
        assert_eq!(
            parse_pre_auth_token(br#"{"ocs":{"data":{}}}"#),
            None,
            "a JSON body without a token yields None"
        );
    }

    // ---- facade state transitions (no network) --------------------------------

    #[test]
    fn enabling_push_now_works_for_opencloud() {
        // Issue #346: the Settings switch used to be silently inert on an
        // OpenCloud account.
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let context = test_main_context();
        context
            .with_thread_default(|| {
                let client = NotifyPushClient::new(Provider::OpenCloud, |_| {}, || {}, |_, _| {});
                client.set_enabled(true);
                assert!(client.is_enabled());
            })
            .expect("the test main context is available");
    }

    #[test]
    fn configure_disabled_reports_disabled_state() {
        let (client, states, _notifications) = test_client(Provider::Nextcloud);
        client.configure("https://cloud.example.com", "alice", "secret", false);
        let states = states.borrow();
        assert!(states
            .iter()
            .all(|(state, _)| *state == PushState::Disabled));
        assert_eq!(
            states.last().unwrap().1,
            t("Push notifications are disabled.")
        );
    }

    #[test]
    fn configure_with_a_new_password_reconnects() {
        // Issue #133: a re-authentication changes the password; the push
        // worker must pick it up immediately. Each configure with a changed
        // password disconnects and starts a fresh connect attempt.
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let context = test_main_context();
        context
            .with_thread_default(|| {
                let (client, states, _notifications) = test_client(Provider::Nextcloud);
                client.configure("https://cloud.example.com", "alice", "secret", true);
                client.configure("https://cloud.example.com", "alice", "new-secret", true);
                let states = states.borrow();
                let connects = states
                    .iter()
                    .filter(|(state, _)| matches!(state, PushState::Connecting))
                    .count();
                assert!(
                    connects >= 2,
                    "a password change must reconnect (states: {states:?})"
                );
            })
            .expect("the test main context is available");
    }

    #[test]
    fn configure_with_the_same_password_does_not_reconnect() {
        // Same server/user/password/enabled → nothing changes, so no new
        // connect attempt beyond the first.
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let context = test_main_context();
        context
            .with_thread_default(|| {
                let (client, states, _notifications) = test_client(Provider::Nextcloud);
                client.configure("https://cloud.example.com", "alice", "secret", true);
                client.configure("https://cloud.example.com", "alice", "secret", true);
                let states = states.borrow();
                let connects = states
                    .iter()
                    .filter(|(state, _)| matches!(state, PushState::Connecting))
                    .count();
                assert_eq!(connects, 1, "an identical configure must not reconnect");
            })
            .expect("the test main context is available");
    }

    #[test]
    fn opencloud_account_connects_like_a_nextcloud_one() {
        // Issue #346: it used to park in Disabled without ever trying. The
        // transport is decided later, from the capabilities payload, so the
        // client-side path up to the first connect is provider-agnostic.
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let context = test_main_context();
        context
            .with_thread_default(|| {
                let (client, states, _notifications) = test_client(Provider::OpenCloud);
                client.configure("https://cloud.example.com", "alice", "secret", true);
                let states = states.borrow();
                assert!(
                    states
                        .iter()
                        .any(|(state, _)| matches!(state, PushState::Connecting)),
                    "an OpenCloud account must now try to connect: {states:?}"
                );
                // The initial Disabled is the client's own starting state; what
                // matters is that it does not *end* there any more.
                assert_eq!(
                    states.last().map(|(state, _)| *state),
                    Some(PushState::Connecting),
                    "and must not park in Disabled: {states:?}"
                );
            })
            .expect("the test main context is available");
    }

    // ---- tolerant handshake + message loop (direct worker, no GLib) ----------

    /// A tiny configurable Nextcloud push server over local TCP.
    struct FakePushServer {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        pre_auth_requests: Arc<AtomicUsize>,
        ws_connections: Arc<AtomicUsize>,
    }

    impl FakePushServer {
        fn start(upgrade_header: &str, close_before_auth: bool, send_notification: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fake server");
            let addr = listener.local_addr().expect("local address");
            let stop = Arc::new(AtomicBool::new(false));
            let pre_auth_requests = Arc::new(AtomicUsize::new(0));
            let ws_connections = Arc::new(AtomicUsize::new(0));
            let handle = {
                let stop = Arc::clone(&stop);
                let pre_auth_requests = Arc::clone(&pre_auth_requests);
                let ws_connections = Arc::clone(&ws_connections);
                let upgrade_header = upgrade_header.to_string();
                let _ = listener.set_nonblocking(true);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((stream, _)) => handle_connection(
                                stream,
                                addr,
                                &upgrade_header,
                                close_before_auth,
                                send_notification,
                                &pre_auth_requests,
                                &ws_connections,
                            ),
                            Err(error) if is_would_block(&error) => {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self {
                addr,
                stop,
                handle: Some(handle),
                pre_auth_requests,
                ws_connections,
            }
        }

        fn server_url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn pre_auth_requests(&self) -> usize {
            self.pre_auth_requests.load(Ordering::SeqCst)
        }

        fn ws_connections(&self) -> usize {
            self.ws_connections.load(Ordering::SeqCst)
        }
    }

    impl Drop for FakePushServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn handle_connection(
        mut stream: TcpStream,
        addr: SocketAddr,
        upgrade_header: &str,
        close_before_auth: bool,
        send_notification: bool,
        pre_auth_requests: &AtomicUsize,
        ws_connections: &AtomicUsize,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            match stream.read(&mut chunk) {
                Ok(0) => return,
                Ok(n) => {
                    buffer.extend_from_slice(&chunk[..n]);
                    if let Some(position) = find_subsequence(&buffer, b"\r\n\r\n") {
                        break position + 4;
                    }
                }
                Err(error) if is_would_block(&error) => continue,
                Err(_) => return,
            }
        };
        let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
        let tail = buffer[head_end..].to_vec();
        let path = head
            .lines()
            .next()
            .unwrap_or("")
            .split_whitespace()
            .nth(1)
            .unwrap_or("")
            .to_string();

        if path.contains("capabilities") {
            let body = format!(
                r#"{{"ocs":{{"data":{{"capabilities":{{"notify_push":{{"endpoints":{{"websocket":"ws://{addr}/apps/notify_push/","pre_auth":"http://{addr}/apps/notify_push/pre_auth"}}}}}}}}}}}}"#
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            return;
        }
        if path.contains("pre_auth") {
            pre_auth_requests.fetch_add(1, Ordering::SeqCst);
            let body = r#"{"token":"sekrit-token"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            return;
        }
        if path.contains("notify_push") {
            ws_connections.fetch_add(1, Ordering::SeqCst);
            let key = head
                .lines()
                .find_map(|line| {
                    let colon = line.find(':')?;
                    let name = line[..colon].trim().to_ascii_lowercase();
                    if name == "sec-websocket-key" {
                        Some(line[colon + 1..].trim().to_string())
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            let accept = crate::nextcloud::push_protocol::websocket_accept_key(&key);
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: {upgrade_header}\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if stream.write_all(response.as_bytes()).is_err() {
                return;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let mut websocket = WebSocket::from_partially_read(stream, tail, Role::Server, None);
            // Consume the authentication frames (one token or user + password).
            let _ = websocket.read();
            let _ = websocket.read();
            if close_before_auth {
                close_gracefully(&mut websocket);
                return;
            }
            let _ = websocket.send(Message::text("authenticated"));
            let _ = websocket.send(Message::text("notify_file_id [42]"));
            if send_notification {
                let _ = websocket.send(Message::text("notify_notification"));
            }
            close_gracefully(&mut websocket);
            return;
        }
        let _ = stream.shutdown(Shutdown::Both);
    }

    /// Close a fake server's WebSocket by finishing the handshake instead of
    /// dropping the socket on whatever the peer has sent us.
    ///
    /// Issue #353: sending the close frame and returning left the client's own
    /// bytes - the close reply, at least - unread in the receive buffer. A
    /// close with unread input makes the kernel answer with an RST rather than
    /// a FIN, and an RST **discards what the peer has received but not yet
    /// read**. The client would lose a text frame it had been sent and report
    /// `Connection reset by peer (os error 104)` instead of a clean close.
    ///
    /// Reading until `ConnectionClosed` drains that input and completes the
    /// closing handshake, which is what the WebSocket spec asks for anyway. The
    /// same lesson is already written down for the SSE fake, which deliberately
    /// drops its stream instead of calling `shutdown(Both)`.
    fn close_gracefully(websocket: &mut WebSocket<TcpStream>) {
        let _ = websocket.close(None);
        let _ = websocket.flush();
        // The stream carries a 200 ms read timeout, so a WouldBlock here means
        // "nothing yet", not "nothing ever". The deadline bounds the wait for a
        // peer that never replies at all.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match websocket.read() {
                Ok(_) => continue,
                Err(tungstenite::Error::ConnectionClosed)
                | Err(tungstenite::Error::AlreadyClosed) => break,
                Err(tungstenite::Error::Io(error))
                    if is_would_block(&error) && Instant::now() < deadline =>
                {
                    continue
                }
                Err(_) => break,
            }
        }
    }

    #[test]
    fn tolerant_handshake_accepts_comma_separated_upgrade_header() {
        let server = FakePushServer::start("h2,h2c, websocket", false, false);
        let (tx, rx) = async_channel::unbounded::<PushEvent>();
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let tx = tx.clone();
            std::thread::spawn(move || {
                push_worker_main(WorkerInputs {
                    generation: 1,
                    server: server.server_url(),
                    username: "alice".to_string(),
                    password: "secret".to_string(),
                    force_password_auth: false,
                    tls: test_tls_config(),
                    timing: PushTiming::default(),
                    stop,
                    tx,
                });
            })
        };
        let events = collect_events(&rx, 3, Duration::from_secs(15));
        let _ = worker.join();
        let kinds: Vec<&str> = events
            .iter()
            .map(|event| match &event.kind {
                PushEventKind::Authenticated => "authenticated",
                PushEventKind::FileNotification(_) => "file_notification",
                PushEventKind::Closed { .. } => "closed",
                other => panic!("unexpected event: {other:?}"),
            })
            .collect();
        assert_eq!(kinds, vec!["authenticated", "file_notification", "closed"]);
    }

    // ---- OpenCloud SSE transport (issue #346) --------------------------------

    /// What the fake OpenCloud does with the subscribe request.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SseBehaviour {
        /// Advertises the channel and streams a keepalive, an event the client
        /// must ignore and a real change, then ends the body.
        Stream,
        /// Advertises the channel but rejects the credentials.
        Unauthorized,
        /// Announces no channel at all (an OpenCloud older than the service).
        NoChannel,
        /// A stream that ends without announcing any change.
        Quiet,
        /// Same stream, written as a single packet: headers and frames reach
        /// the client in one read, which a real server is free to do.
        OneWrite,
    }

    /// A tiny OpenCloud: the capabilities endpoint plus the event stream.
    struct FakeSseServer {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        /// Subscribe requests that arrived with the headers the protocol needs.
        well_formed_subscribes: Arc<AtomicUsize>,
    }

    impl FakeSseServer {
        fn start(behaviour: SseBehaviour) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fake server");
            let addr = listener.local_addr().expect("local address");
            let stop = Arc::new(AtomicBool::new(false));
            let well_formed_subscribes = Arc::new(AtomicUsize::new(0));
            let handle = {
                let stop = Arc::clone(&stop);
                let subscribes = Arc::clone(&well_formed_subscribes);
                let _ = listener.set_nonblocking(true);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                handle_sse_connection(stream, behaviour, &subscribes)
                            }
                            Err(error) if is_would_block(&error) => {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self {
                addr,
                stop,
                handle: Some(handle),
                well_formed_subscribes,
            }
        }

        fn server_url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn well_formed_subscribes(&self) -> usize {
            self.well_formed_subscribes.load(Ordering::SeqCst)
        }
    }

    impl Drop for FakeSseServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Write one HTTP chunk (the framing a Go server uses for a stream).
    fn write_chunk(stream: &mut TcpStream, payload: &str) {
        let _ = stream.write_all(format!("{:x}\r\n{payload}\r\n", payload.len()).as_bytes());
        let _ = stream.flush();
    }

    fn handle_sse_connection(
        mut stream: TcpStream,
        behaviour: SseBehaviour,
        well_formed_subscribes: &Arc<AtomicUsize>,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while find_subsequence(&head, b"\r\n\r\n").is_none() {
            match stream.read(&mut byte) {
                Ok(0) => return,
                Ok(_) => head.push(byte[0]),
                Err(_) => return,
            }
            if head.len() > 8192 {
                return;
            }
        }
        let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
        let path = head.lines().next().unwrap_or_default().to_string();

        if path.contains("/ocs/v2.php/cloud/capabilities") {
            // `support-sse` is the only field the client reads, but the rest is
            // there so the payload is shaped like the real one.
            let core = if behaviour == SseBehaviour::NoChannel {
                r#""pollinterval": 60"#
            } else {
                r#""pollinterval": 60, "support-sse": true"#
            };
            let body = format!(r#"{{"ocs":{{"data":{{"capabilities":{{"core":{{{core}}}}}}}}}}}"#);
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            let _ = stream.flush();
            return;
        }

        if !path.contains("/ocs/v2.php/apps/notifications/api/v1/notifications/sse") {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            return;
        }

        if behaviour == SseBehaviour::Unauthorized {
            let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
            let _ = stream.flush();
            return;
        }

        // The stream is useless without these two: one asks for the stream
        // instead of a buffered document, the other carries the user.
        if head.contains("accept: text/event-stream") && head.contains("authorization: basic ") {
            well_formed_subscribes.fetch_add(1, Ordering::SeqCst);
        }
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\n\r\n";
        if behaviour == SseBehaviour::OneWrite {
            let body = [
                ": keepalive\n\n",
                "id: 1\ndata: {\"itemid\":\"a!b\"}\nevent: file-locked\n\n",
                "id: 2\ndata: {\"itemid\":\"a!c\",\"etag\":\"x\"}\nevent: item-moved\n\n",
            ]
            .iter()
            .map(|payload| format!("{:x}\r\n{payload}\r\n", payload.len()))
            .collect::<String>();
            let _ = stream.write_all(format!("{head}{body}0\r\n\r\n").as_bytes());
            let _ = stream.flush();
            return;
        }
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.flush();
        // Field order and the comment shape are the server's own (`r3labs/sse`).
        write_chunk(&mut stream, ": keepalive\n\n");
        if behaviour == SseBehaviour::Quiet {
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
            return;
        }
        write_chunk(
            &mut stream,
            "id: 1\ndata: {\"itemid\":\"a!b\"}\nevent: file-locked\n\n",
        );
        write_chunk(
            &mut stream,
            "id: 2\ndata: {\"itemid\":\"a!c\",\"etag\":\"x\"}\nevent: item-moved\n\n",
        );
        let _ = stream.write_all(b"0\r\n\r\n");
        let _ = stream.flush();
        // Dropping the stream closes it gracefully. An explicit
        // `shutdown(Both)` can answer the peer's still-unread bytes with an
        // RST, which turns a fine response into a read error.
    }

    fn run_sse_worker(server: &FakeSseServer, expected: usize) -> Vec<PushEvent> {
        let (tx, rx) = async_channel::unbounded::<PushEvent>();
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let tx = tx.clone();
            let url = server.server_url();
            std::thread::spawn(move || {
                // The whole pipeline, discovery included: the transport is
                // chosen from the capabilities payload, not by the caller.
                push_worker_main(WorkerInputs {
                    generation: 1,
                    server: url,
                    username: "alice".to_string(),
                    password: "secret".to_string(),
                    force_password_auth: false,
                    tls: test_tls_config(),
                    timing: PushTiming::default(),
                    stop,
                    tx,
                });
            })
        };
        let events = collect_events(&rx, expected, Duration::from_secs(15));
        let _ = worker.join();
        events
    }

    #[test]
    fn an_opencloud_server_is_served_over_sse() {
        // Issue #346 end to end: discovery picks SSE off `core.support-sse`,
        // the stream is consumed, and only the event that can change content
        // becomes a notification.
        let server = FakeSseServer::start(SseBehaviour::Stream);
        let events = run_sse_worker(&server, 3);
        let kinds: Vec<&str> = events
            .iter()
            .map(|event| match &event.kind {
                PushEventKind::Authenticated => "authenticated",
                PushEventKind::FileNotification(_) => "file_notification",
                PushEventKind::Closed { .. } => "closed",
                other => panic!("unexpected event: {other:?}"),
            })
            .collect();
        // One notification, not two: `file-locked` came first and must be
        // dropped, `item-moved` must not.
        assert_eq!(kinds, vec!["authenticated", "file_notification", "closed"]);
        assert_eq!(
            server.well_formed_subscribes(),
            1,
            "the subscribe request must carry Accept and Authorization"
        );
    }

    #[test]
    fn frames_sharing_the_read_with_the_headers_are_not_lost() {
        // The read that brings the response headers can bring frames too, and
        // the worker used to decode them and then wait for a read to deliver
        // them, which on a server that said everything at once never came: the
        // change was dropped and the folder stayed stale until the next poll.
        let server = FakeSseServer::start(SseBehaviour::OneWrite);
        let events = run_sse_worker(&server, 3);
        let kinds: Vec<&str> = events
            .iter()
            .map(|event| match &event.kind {
                PushEventKind::Authenticated => "authenticated",
                PushEventKind::FileNotification(_) => "file_notification",
                PushEventKind::Closed { .. } => "closed",
                other => panic!("unexpected event: {other:?}"),
            })
            .collect();
        assert_eq!(kinds, vec!["authenticated", "file_notification", "closed"]);
    }

    #[test]
    fn a_rejected_sse_subscription_asks_for_credentials() {
        // A 401 on the stream must park the channel instead of reconnecting
        // forever on a credential the server has already refused.
        let server = FakeSseServer::start(SseBehaviour::Unauthorized);
        let events = run_sse_worker(&server, 1);
        assert!(
            matches!(
                events.first().map(|event| &event.kind),
                Some(PushEventKind::AuthRequired)
            ),
            "expected AuthRequired, got {:?}",
            events.iter().map(|event| &event.kind).collect::<Vec<_>>()
        );
    }

    #[test]
    fn an_opencloud_without_the_service_reports_no_channel() {
        // An older OpenCloud advertises neither notify_push nor support-sse:
        // the account falls back to interval polling, which is what
        // `Unsupported` means to the main thread.
        let server = FakeSseServer::start(SseBehaviour::NoChannel);
        let events = run_sse_worker(&server, 1);
        assert!(
            matches!(
                events.first().map(|event| &event.kind),
                Some(PushEventKind::Unsupported)
            ),
            "expected Unsupported, got {:?}",
            events.iter().map(|event| &event.kind).collect::<Vec<_>>()
        );
    }

    /// A `notify_notification` text message must surface as a
    /// `Notification` event (issue #31).
    #[test]
    fn notify_notification_text_emits_a_notification_event() {
        let server = FakePushServer::start("websocket", false, true);
        let (tx, rx) = async_channel::unbounded::<PushEvent>();
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let tx = tx.clone();
            std::thread::spawn(move || {
                push_worker_main(WorkerInputs {
                    generation: 1,
                    server: server.server_url(),
                    username: "alice".to_string(),
                    password: "secret".to_string(),
                    force_password_auth: false,
                    tls: test_tls_config(),
                    timing: PushTiming::default(),
                    stop,
                    tx,
                });
            })
        };
        let events = collect_events(&rx, 4, Duration::from_secs(15));
        let _ = worker.join();
        let kinds: Vec<&str> = events
            .iter()
            .map(|event| match &event.kind {
                PushEventKind::Authenticated => "authenticated",
                PushEventKind::FileNotification(_) => "file_notification",
                PushEventKind::Notification => "notification",
                PushEventKind::Closed { .. } => "closed",
                other => panic!("unexpected event: {other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "authenticated",
                "file_notification",
                "notification",
                "closed"
            ]
        );
    }

    /// Drain `count` events off the channel (used by worker-level tests).
    fn collect_events(
        rx: &async_channel::Receiver<PushEvent>,
        count: usize,
        timeout: Duration,
    ) -> Vec<PushEvent> {
        let mut events = Vec::new();
        let deadline = Instant::now() + timeout;
        while events.len() < count {
            if Instant::now() >= deadline {
                // Naming what did arrive is what turned #353 from "the test is
                // flaky" into a diagnosis: the missing event came with a
                // `Closed` carrying `Connection reset by peer`, which is the
                // whole story.
                let kinds: Vec<&PushEventKind> =
                    events.iter().map(|e: &PushEvent| &e.kind).collect();
                panic!(
                    "timed out; received {}/{} events: {kinds:?}",
                    events.len(),
                    count
                );
            }
            match rx.try_recv() {
                Ok(event) => events.push(event),
                Err(_) => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        events
    }

    // ---- facade reconnect with pre-auth fallback (GLib pump) -----------------

    #[test]
    fn pre_auth_fallback_to_password_after_unauthenticated_close() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let server = FakePushServer::start("websocket", true, false);
        let context = test_main_context();
        let (client, states, _notifications) = test_client(Provider::Nextcloud);
        context
            .with_thread_default(|| {
                client.set_backoff_scale(0.01);
                client.configure(&server.server_url(), "alice", "secret", true);
                let deadline = Instant::now() + Duration::from_secs(30);
                while server.ws_connections() < 2 && Instant::now() < deadline {
                    let _ = context.iteration(false);
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    server.ws_connections() >= 2,
                    "the second (password) attempt should happen"
                );
                assert_eq!(
                    server.pre_auth_requests(),
                    1,
                    "pre_auth must be skipped once the password fallback kicks in"
                );
                let reconnecting = states
                    .borrow()
                    .iter()
                    .any(|(state, _)| *state == PushState::Reconnecting);
                assert!(
                    reconnecting,
                    "a reconnect should have been scheduled: {:?}",
                    *states.borrow()
                );
                client.disconnect(false);
            })
            .expect("the test main context is available");
    }

    #[test]
    fn connect_failure_schedules_reconnect_with_backoff() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // An unbound port: every attempt fails fast at connect time.
        let context = test_main_context();
        let (client, states, _notifications) = test_client(Provider::Nextcloud);
        context
            .with_thread_default(|| {
                client.set_backoff_scale(0.001);
                client.configure("http://127.0.0.1:1/", "alice", "secret", true);
                let deadline = Instant::now() + Duration::from_secs(30);
                while Instant::now() < deadline {
                    let connecting = states
                        .borrow()
                        .iter()
                        .filter(|(state, _)| *state == PushState::Connecting)
                        .count();
                    if connecting >= 2 {
                        break;
                    }
                    let _ = context.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
                let (connecting, reconnecting) = {
                    let states = states.borrow();
                    (
                        states
                            .iter()
                            .filter(|(state, _)| *state == PushState::Connecting)
                            .count(),
                        states
                            .iter()
                            .any(|(state, _)| *state == PushState::Reconnecting),
                    )
                };
                assert!(
                    connecting >= 2,
                    "failed connects should retry with backoff: {:?}",
                    *states.borrow()
                );
                assert!(reconnecting);
                client.disconnect(false);
            })
            .expect("the test main context is available");
    }

    #[test]
    fn set_online_false_stops_reconnecting() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let context = test_main_context();
        let (client, states, _notifications) = test_client(Provider::Nextcloud);
        context
            .with_thread_default(|| {
                client.set_backoff_scale(0.001);
                client.configure("http://127.0.0.1:1/", "alice", "secret", true);
                // Wait until the first failure reached Reconnecting.
                let deadline = Instant::now() + Duration::from_secs(15);
                while Instant::now() < deadline {
                    if states
                        .borrow()
                        .iter()
                        .any(|(state, _)| *state == PushState::Reconnecting)
                    {
                        break;
                    }
                    let _ = context.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
                let states_before = states.borrow().len();
                client.set_online(false);
                let connecting_before = states
                    .borrow()
                    .iter()
                    .filter(|(state, _)| *state == PushState::Connecting)
                    .count();
                std::thread::sleep(Duration::from_millis(150));
                let (connecting_after, new_states) = {
                    let states = states.borrow();
                    (
                        states
                            .iter()
                            .filter(|(state, _)| *state == PushState::Connecting)
                            .count(),
                        states[states_before..].to_vec(),
                    )
                };
                assert_eq!(
                    connecting_before, connecting_after,
                    "going offline must cancel the reconnect timer"
                );
                // keep_enabled disconnects emit no new states at all.
                assert!(
                    new_states.is_empty(),
                    "set_online(false) must not emit states: {new_states:?}"
                );
                client.disconnect(true);
            })
            .expect("the test main context is available");
    }

    /// The other thread stands in for a worker in the middle of a wake, which
    /// is when it holds a reference. Without the leaked one it would destroy
    /// the task and abort the test run.
    #[test]
    fn another_thread_can_let_go_of_a_test_context_last() {
        let context = test_main_context();
        let held = context.clone();
        let client = Rc::new(());
        let task = Rc::clone(&client);
        context
            .with_thread_default(|| {
                glib::spawn_future_local(async move {
                    let _task = task;
                    std::future::pending::<()>().await;
                });
                while context.iteration(false) {}
            })
            .expect("the test main context is available");
        drop(context);
        std::thread::spawn(move || drop(held))
            .join()
            .expect("the other thread must not destroy the task");
        assert_eq!(Rc::strong_count(&client), 2, "the task is still there");
    }

    // ---- catching up after a (re)connect -------------------------------------

    /// Run a client against `server_url` until `done` holds (or a deadline),
    /// with the reconnect backoff shortened to milliseconds.
    fn pump_client(client: &NotifyPushClient, server_url: &str, done: impl Fn() -> bool) {
        client.set_backoff_scale(0.01);
        client.configure(server_url, "alice", "secret", true);
        let context = glib::MainContext::ref_thread_default();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done() && Instant::now() < deadline {
            let _ = context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn connected_count(states: &TestStates) -> usize {
        states
            .borrow()
            .iter()
            .filter(|(state, _)| *state == PushState::Connected)
            .count()
    }

    #[test]
    fn every_websocket_connect_asks_for_a_catch_up() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let server = FakePushServer::start("websocket", false, false);
        test_main_context()
            .with_thread_default(|| {
                // The fake server's own hint carries an id, a catch-up does not.
                let catch_ups = Rc::new(Cell::new(0));
                let notification_checks = Rc::new(Cell::new(0));
                let states: TestStates = Rc::default();
                let client = NotifyPushClient::new(
                    Provider::Nextcloud,
                    {
                        let catch_ups = Rc::clone(&catch_ups);
                        move |ids: Vec<i64>| {
                            if ids.is_empty() {
                                catch_ups.set(catch_ups.get() + 1);
                            }
                        }
                    },
                    {
                        let checks = Rc::clone(&notification_checks);
                        move || checks.set(checks.get() + 1)
                    },
                    {
                        let states = Rc::clone(&states);
                        move |state, message| states.borrow_mut().push((state, message))
                    },
                );
                client.set_catch_up_interval(Duration::ZERO);
                pump_client(&client, &server.server_url(), || {
                    connected_count(&states) >= 2
                });
                client.disconnect(false);

                let connected = connected_count(&states);
                assert!(connected >= 2, "states: {:?}", states.borrow());
                assert_eq!(catch_ups.get(), connected);
                assert_eq!(notification_checks.get(), connected);
            })
            .expect("the test main context is available");
    }

    #[test]
    fn a_flapping_event_stream_catches_up_once_per_interval() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let server = FakeSseServer::start(SseBehaviour::Quiet);
        test_main_context()
            .with_thread_default(|| {
                let (client, states, notifications) = test_client(Provider::OpenCloud);
                pump_client(&client, &server.server_url(), || {
                    connected_count(&states) >= 3
                });
                client.disconnect(false);

                assert!(
                    connected_count(&states) >= 3,
                    "states: {:?}",
                    states.borrow()
                );
                assert_eq!(notifications.get(), 1);
            })
            .expect("the test main context is available");
    }

    /// No further connect happens after the second one, so only the delayed
    /// request can deliver the second catch-up.
    #[test]
    fn a_held_back_catch_up_does_not_need_another_connect() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let server = FakeSseServer::start(SseBehaviour::Quiet);
        test_main_context()
            .with_thread_default(|| {
                let (client, states, notifications) = test_client(Provider::OpenCloud);
                client.set_catch_up_interval(Duration::from_secs(1));
                pump_client(&client, &server.server_url(), || {
                    connected_count(&states) >= 2
                });
                // Later closes wait for hours. One already handled is cancelled.
                client.set_backoff_scale(10_000.0);
                client.cancel_reconnect();
                let context = glib::MainContext::ref_thread_default();
                let deadline = Instant::now() + Duration::from_secs(10);
                while notifications.get() < 2 && Instant::now() < deadline {
                    let _ = context.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(connected_count(&states), 2);
                assert_eq!(notifications.get(), 2);
            })
            .expect("the test main context is available");
    }

    /// notify_push authenticates and then closes when a user is over its
    /// connection limit.
    #[test]
    fn a_flapping_websocket_catches_up_once_per_interval() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let server = FakePushServer::start("websocket", false, false);
        test_main_context()
            .with_thread_default(|| {
                let (client, states, notifications) = test_client(Provider::Nextcloud);
                pump_client(&client, &server.server_url(), || {
                    connected_count(&states) >= 4
                });
                client.disconnect(false);

                let connected = connected_count(&states);
                assert!(connected >= 4, "states: {:?}", states.borrow());
                // One `notify_file_id` per connection, plus a single catch-up.
                assert!(
                    notifications.get() <= connected as u32 + 1,
                    "{} notices for {connected} connections",
                    notifications.get()
                );
            })
            .expect("the test main context is available");
    }

    fn pump_until(done: impl Fn() -> bool) -> bool {
        let context = glib::MainContext::ref_thread_default();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done() && Instant::now() < deadline {
            let _ = context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        done()
    }

    /// A request held back from before the drop comes due while the network
    /// is away. The connect after it must still ask at once.
    #[test]
    fn a_request_due_while_offline_does_not_hold_back_the_next_connect() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let server = FakeSseServer::start(SseBehaviour::Quiet);
        test_main_context()
            .with_thread_default(|| {
                let (client, states, notifications) = test_client(Provider::OpenCloud);
                client.set_catch_up_interval(Duration::from_secs(3));
                pump_client(&client, &server.server_url(), || {
                    connected_count(&states) >= 2
                });
                assert_eq!(notifications.get(), 1, "the second one is held back");
                client.set_online(false);
                // Long enough for the held back one to come due, if it is kept.
                let until = Instant::now() + Duration::from_millis(3500);
                pump_until(|| Instant::now() >= until);
                let before = notifications.get();
                client.set_catch_up_interval(Duration::from_secs(300));
                let connects = connected_count(&states);
                client.set_online(true);
                assert!(pump_until(|| connected_count(&states) > connects));
                client.disconnect(false);
                assert_eq!(notifications.get(), before + 1);
            })
            .expect("the test main context is available");
    }

    /// Suspend and network changes must not wait for the interval.
    #[test]
    fn a_dropped_connection_catches_up_as_soon_as_it_is_back() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let server = FakeSseServer::start(SseBehaviour::Quiet);
        test_main_context()
            .with_thread_default(|| {
                let (client, states, notifications) = test_client(Provider::OpenCloud);
                pump_client(&client, &server.server_url(), || {
                    connected_count(&states) >= 2
                });
                assert_eq!(notifications.get(), 1, "the second one is held back");

                client.set_online(false);
                let before = connected_count(&states);
                client.set_online(true);
                let context = glib::MainContext::ref_thread_default();
                let deadline = Instant::now() + Duration::from_secs(15);
                while connected_count(&states) == before && Instant::now() < deadline {
                    let _ = context.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
                client.disconnect(false);

                assert!(connected_count(&states) > before);
                assert_eq!(notifications.get(), 2);
            })
            .expect("the test main context is available");
    }

    /// Real-server integration test (disabled by default).
    ///
    /// Requires a Nextcloud server with notify_push enabled. Run it with:
    ///
    /// ```sh
    /// NEXTSYNC_PUSH_SERVER=https://cloud.example.com \
    /// NEXTSYNC_PUSH_USER=alice \
    /// NEXTSYNC_PUSH_PASSWORD=secret \
    /// cargo test --lib nextcloud::push::tests::real_server_connect -- --ignored --nocapture
    /// ```
    ///
    /// The test asserts the client reaches `Connected` (through discovery,
    /// pre-auth and the WebSocket handshake) and then shuts down cleanly. It
    /// is `#[ignore]` because no real server is available in this environment;
    /// without the variables it reports success and does nothing.
    #[test]
    #[ignore = "requires a real Nextcloud server with notify_push"]
    fn real_server_connect() {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Ok(server) = std::env::var("NEXTSYNC_PUSH_SERVER") else {
            return;
        };
        let username = std::env::var("NEXTSYNC_PUSH_USER").unwrap_or_default();
        let password = std::env::var("NEXTSYNC_PUSH_PASSWORD").unwrap_or_default();
        let context = test_main_context();
        let (client, states, _notifications) = test_client(Provider::Nextcloud);
        context
            .with_thread_default(|| {
                client.configure(&server, &username, &password, true);
                let deadline = Instant::now() + Duration::from_secs(30);
                while Instant::now() < deadline {
                    let connected = states
                        .borrow()
                        .iter()
                        .any(|(state, _)| *state == PushState::Connected);
                    let terminal = states.borrow().iter().any(|(state, _)| {
                        matches!(
                            state,
                            PushState::AuthRequired | PushState::Unsupported | PushState::Disabled
                        )
                    });
                    if connected || terminal {
                        break;
                    }
                    let _ = context.iteration(false);
                    std::thread::sleep(Duration::from_millis(20));
                }
                let states = states.borrow().clone();
                assert!(
                    states
                        .iter()
                        .any(|(state, _)| *state == PushState::Connected),
                    "push never connected: {states:?}"
                );
                client.disconnect(false);
            })
            .expect("the test main context is available");
    }

    // ---- a channel that hangs, gives up or dies in silence (issue #401) ------

    /// One connection as a scripted server sees it.
    struct Peer {
        stream: TcpStream,
        addr: SocketAddr,
        /// Request line and headers, as received.
        head: String,
        /// How many requests came before this one, capabilities aside.
        nth: usize,
        stop: Arc<AtomicBool>,
        logins: TestLogins,
    }

    impl Peer {
        fn is_capabilities(&self) -> bool {
            self.head.contains("/cloud/capabilities")
        }

        fn send(&mut self, bytes: &str) {
            let _ = self.stream.write_all(bytes.as_bytes());
        }

        fn send_json(&mut self, body: &str) {
            self.send(&format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ));
        }

        fn send_capabilities(&mut self, pre_auth: bool) {
            let addr = self.addr;
            let pre_auth = if pre_auth {
                format!(r#","pre_auth":"http://{addr}/pre_auth""#)
            } else {
                String::new()
            };
            self.send_json(&format!(
                r#"{{"ocs":{{"data":{{"capabilities":{{"notify_push":{{"endpoints":{{"websocket":"ws://{addr}/ws"{pre_auth}}}}}}}}}}}}}"#
            ));
        }

        /// Say nothing else until the client leaves.
        fn hold(&mut self) {
            let _ = self
                .stream
                .set_read_timeout(Some(Duration::from_millis(20)));
            let mut chunk = [0u8; 512];
            while !self.stop.load(Ordering::SeqCst) {
                match self.stream.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(error) if is_would_block(&error) => {}
                    Err(_) => return,
                }
            }
        }

        /// Finish the handshake and read the login the way notify_push does:
        /// two text messages, or no answer at all.
        fn accept_login(&mut self) -> Option<WebSocket<TcpStream>> {
            let key = self
                .head
                .lines()
                .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))?
                .trim()
                .to_string();
            let accept = crate::nextcloud::push_protocol::websocket_accept_key(&key);
            self.send(&format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            ));
            let stream = self.stream.try_clone().ok()?;
            let mut websocket = WebSocket::from_raw_socket(stream, Role::Server, None);
            let user = websocket.read().ok()?.into_text().ok()?.to_string();
            let secret = websocket.read().ok()?.into_text().ok()?.to_string();
            self.logins.lock().unwrap().push([user, secret]);
            let _ = self
                .stream
                .set_read_timeout(Some(Duration::from_millis(200)));
            Some(websocket)
        }

        /// Log in, say `messages` and close.
        fn answer_login(&mut self, messages: &[&str]) {
            if let Some(mut websocket) = self.accept_login() {
                for message in messages {
                    let _ = websocket.send(Message::text(message.to_string()));
                }
                close_gracefully(&mut websocket);
            }
        }
    }

    /// A server whose answer to each request is a closure.
    struct ScriptedServer {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        requests: Arc<AtomicUsize>,
        logins: TestLogins,
    }

    impl ScriptedServer {
        fn start(script: impl Fn(&mut Peer) + Send + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fake server");
            let addr = listener.local_addr().expect("local address");
            let _ = listener.set_nonblocking(true);
            let stop = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(AtomicUsize::new(0));
            let logins = Arc::new(std::sync::Mutex::new(Vec::new()));
            let handle = {
                let (stop, requests, logins) = (
                    Arc::clone(&stop),
                    Arc::clone(&requests),
                    Arc::clone(&logins),
                );
                std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let Ok((mut stream, _)) = listener.accept() else {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        };
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut head = Vec::new();
                        let mut byte = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") {
                            match stream.read(&mut byte) {
                                Ok(1) => head.push(byte[0]),
                                _ => break,
                            }
                        }
                        let mut peer = Peer {
                            stream,
                            addr,
                            head: String::from_utf8_lossy(&head).into_owned(),
                            nth: requests.load(Ordering::SeqCst),
                            stop: Arc::clone(&stop),
                            logins: Arc::clone(&logins),
                        };
                        if !peer.is_capabilities() {
                            requests.fetch_add(1, Ordering::SeqCst);
                        }
                        script(&mut peer);
                    }
                })
            };
            Self {
                addr,
                stop,
                handle: Some(handle),
                requests,
                logins,
            }
        }

        /// A Nextcloud without pre-auth whose WebSocket follows `script`.
        fn websocket(script: impl Fn(&mut Peer) + Send + 'static) -> Self {
            Self::start(move |peer| {
                if peer.is_capabilities() {
                    peer.send_capabilities(false);
                } else {
                    script(peer);
                }
            })
        }

        /// An OpenCloud whose event stream follows `script`.
        fn event_stream(script: impl Fn(&mut Peer) + Send + 'static) -> Self {
            Self::start(move |peer| {
                if peer.is_capabilities() {
                    peer.send_json(
                        r#"{"ocs":{"data":{"capabilities":{"core":{"support-sse":true}}}}}"#,
                    );
                } else {
                    script(peer);
                }
            })
        }

        fn url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }

        fn logins(&self) -> Vec<[String; 2]> {
            self.logins.lock().unwrap().clone()
        }
    }

    impl Drop for ScriptedServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    const SSE_HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";

    /// Limits no test should reach.
    fn long_timing() -> PushTiming {
        PushTiming {
            request: Duration::from_secs(600),
            login: Duration::from_secs(600),
            heartbeat: Duration::from_secs(600),
        }
    }

    fn short_request() -> PushTiming {
        PushTiming {
            request: Duration::from_millis(300),
            ..long_timing()
        }
    }

    /// A worker on its own thread, and the events it sends.
    struct TestWorker {
        stop: Arc<AtomicBool>,
        rx: async_channel::Receiver<PushEvent>,
        thread: JoinHandle<()>,
    }

    impl TestWorker {
        fn start(server: String, timing: PushTiming) -> Self {
            let (tx, rx) = async_channel::unbounded();
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                push_worker_main(WorkerInputs {
                    generation: 1,
                    server,
                    username: "alice".to_string(),
                    password: "secret".to_string(),
                    force_password_auth: false,
                    tls: test_tls_config(),
                    timing,
                    stop: worker_stop,
                    tx,
                })
            });
            Self { stop, rx, thread }
        }

        /// Wait for the worker to end by itself. Hanging is what is tested, so
        /// the wait has a limit.
        fn finish(self) -> Vec<PushEventKind> {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !self.thread.is_finished() {
                assert!(Instant::now() < deadline, "the worker hangs");
                std::thread::sleep(Duration::from_millis(5));
            }
            self.thread.join().expect("the worker does not panic");
            std::iter::from_fn(|| self.rx.try_recv().ok())
                .map(|event| event.kind)
                .collect()
        }
    }

    fn run_worker(server: &ScriptedServer, timing: PushTiming) -> Vec<PushEventKind> {
        TestWorker::start(server.url(), timing).finish()
    }

    /// The reason of a worker that ended without reaching the channel.
    fn failure(events: &[PushEventKind]) -> &str {
        match events {
            [PushEventKind::DiscoverFailed(reason)] => reason,
            other => panic!("expected one failure, got {other:?}"),
        }
    }

    /// Run `body` with a client in a main context of its own.
    fn with_client(
        provider: Provider,
        body: impl FnOnce(&NotifyPushClient, &TestStates, &TestFailures),
    ) {
        let _guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        test_main_context()
            .with_thread_default(|| {
                let (client, states, _) = test_client(provider);
                let failures = Rc::new(RefCell::new(Vec::new()));
                let sink = Rc::clone(&failures);
                client.set_on_log(move |reason| sink.borrow_mut().push(reason.to_string()));
                client.set_backoff_scale(0.0001);
                body(&client, &states, &failures);
                client.disconnect(false);
            })
            .expect("the test main context is available");
    }

    fn has_state(states: &TestStates, wanted: PushState) -> bool {
        states.borrow().iter().any(|(state, _)| *state == wanted)
    }

    #[test]
    fn a_chunk_size_cut_by_a_packet_does_not_hang() {
        let server = ScriptedServer::start(|peer| {
            peer.send("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
            for part in ["1", "3\r", "\n{\"ocs\":{\"data\":", "{}}}\r\n0\r\n", "\r\n"] {
                std::thread::sleep(Duration::from_millis(30));
                peer.send(part);
            }
            peer.hold();
        });
        let events = run_worker(&server, long_timing());
        assert!(
            matches!(events[..], [PushEventKind::Unsupported]),
            "{events:?}"
        );
    }

    #[test]
    fn a_response_that_stops_half_way_runs_out_of_time() {
        for sent in [
            "",
            "HTTP/1.1 200 OK\r\nContent-Le",
            "HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n{\"ocs\"",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5",
            "HTTP/1.1 200 OK\r\n\r\n{\"ocs\"",
        ] {
            let server = ScriptedServer::start(move |peer| {
                peer.send(sent);
                peer.hold();
            });
            let events = run_worker(&server, short_request());
            assert_eq!(
                failure(&events),
                "The server did not answer in time.",
                "{sent:?}"
            );
        }
    }

    #[test]
    fn a_response_of_an_absurd_size_is_refused() {
        let endless = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{}",
            "1".repeat(3 * MAX_LINE_BYTES)
        );
        for sent in [
            "HTTP/1.1 200 OK\r\nContent-Length: 18446744073709551615\r\n\r\n{}".to_string(),
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n{}"
                .to_string(),
            endless,
        ] {
            let server = ScriptedServer::start(move |peer| {
                peer.send(&sent);
                peer.hold();
            });
            let events = run_worker(&server, long_timing());
            assert!(
                failure(&events).contains("too l"),
                "unexpected reason: {events:?}"
            );
        }
    }

    /// A TLS server that accepts the connection and never says hello.
    #[test]
    fn a_silent_tls_handshake_runs_out_of_time_and_can_be_stopped() {
        let server = ScriptedServer::start(|peer| peer.hold());
        let url = server.url().replace("http://", "https://");
        let events = TestWorker::start(url.clone(), short_request()).finish();
        assert!(failure(&events).contains("did not answer in time"));

        let worker = TestWorker::start(url, long_timing());
        std::thread::sleep(Duration::from_millis(100));
        worker.stop.store(true, Ordering::SeqCst);
        worker.finish();
    }

    #[test]
    fn stopping_does_not_wait_for_a_silent_server() {
        let silent_body = ScriptedServer::start(|peer| {
            peer.send("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5");
            peer.hold();
        });
        let silent_login = ScriptedServer::websocket(|peer| {
            let _websocket = peer.accept_login();
            peer.hold();
        });
        for server in [&silent_body, &silent_login] {
            let worker = TestWorker::start(server.url(), long_timing());
            std::thread::sleep(Duration::from_millis(150));
            worker.stop.store(true, Ordering::SeqCst);
            worker.finish();
        }
    }

    /// A healthy stream has no deadline of its own, so only the stop ends it.
    #[test]
    fn stopping_ends_a_healthy_event_stream() {
        let server = ScriptedServer::event_stream(|peer| {
            peer.send(SSE_HEAD);
            peer.hold();
        });
        let worker = TestWorker::start(server.url(), long_timing());
        let first = worker.rx.recv_blocking().expect("an event");
        assert!(matches!(first.kind, PushEventKind::Authenticated));
        let stopped = Instant::now();
        worker.stop.store(true, Ordering::SeqCst);
        assert!(worker.finish().is_empty());
        assert!(stopped.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_websocket_that_goes_silent_is_closed() {
        let unanswered = ScriptedServer::websocket(|peer| {
            let _websocket = peer.accept_login();
            peer.hold();
        });
        let events = run_worker(
            &unanswered,
            PushTiming {
                login: Duration::from_millis(300),
                ..long_timing()
            },
        );
        assert!(
            matches!(&events[..], [PushEventKind::Closed { reason, authenticated: false, .. }]
                if reason == "The push server did not answer the login."),
            "{events:?}"
        );

        let silent = ScriptedServer::websocket(|peer| {
            if let Some(mut websocket) = peer.accept_login() {
                let _ = websocket.send(Message::text("authenticated"));
                peer.hold();
            }
        });
        let events = run_worker(
            &silent,
            PushTiming {
                heartbeat: Duration::from_secs(1),
                ..long_timing()
            },
        );
        assert!(
            matches!(&events[..], [
                PushEventKind::Authenticated,
                PushEventKind::Closed { reason, authenticated: true, .. },
            ] if reason.starts_with("Push heartbeat timed out")),
            "{events:?}"
        );
    }

    #[test]
    fn pings_keep_a_quiet_websocket_open() {
        let server = ScriptedServer::websocket(|peer| {
            if let Some(mut websocket) = peer.accept_login() {
                let _ = websocket.send(Message::text("authenticated"));
                for _ in 0..15 {
                    std::thread::sleep(Duration::from_millis(100));
                    let _ = websocket.send(Message::Ping(Default::default()));
                }
                let _ = websocket.send(Message::text("notify_file"));
                close_gracefully(&mut websocket);
            }
        });
        let events = run_worker(
            &server,
            PushTiming {
                heartbeat: Duration::from_secs(1),
                ..long_timing()
            },
        );
        assert!(
            matches!(
                &events[..],
                [
                    PushEventKind::Authenticated,
                    PushEventKind::FileNotification(_),
                    PushEventKind::Closed { .. }
                ]
            ),
            "{events:?}"
        );
    }

    /// An idle OpenCloud stream says nothing for hours, so only the kernel can
    /// tell that the other end is gone.
    #[test]
    fn the_connection_has_tcp_keepalive() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("local address"));
        let stop = AtomicBool::new(false);
        let stream = connect_stream(
            &parse_url(&url).expect("a valid URL"),
            &test_tls_config(),
            &Limit::new(&stop, Duration::from_secs(10)),
        )
        .expect("connects");
        let PushStream::Plain(tcp) = stream else {
            panic!("expected a plain stream");
        };
        let socket = SockRef::from(&tcp);
        assert!(socket.keepalive().expect("readable option"));
        assert_eq!(
            socket.tcp_keepalive_time().expect("readable option"),
            Duration::from_secs(60)
        );
        assert!(
            !is_would_block(&io::Error::from(io::ErrorKind::TimedOut)),
            "a dead connection is an error, not a quiet one"
        );
    }

    #[test]
    fn three_rejected_logins_ask_for_credentials() {
        let server = ScriptedServer::websocket(|peer| {
            peer.answer_login(&["err: Invalid credentials"]);
        });
        with_client(Provider::Nextcloud, |client, states, failures| {
            client.set_backoff_scale(0.001);
            client.configure(&server.url(), "alice", "secret", true);
            assert!(pump_until(|| has_state(states, PushState::AuthRequired)));
            assert_eq!(server.requests(), MAX_PUSH_AUTH_ATTEMPTS as usize);
            assert_eq!(
                *failures.borrow(),
                ["push channel unavailable, retrying: The push server rejected the login."]
            );
        });
    }

    #[test]
    fn a_channel_that_closes_before_the_login_is_retried_until_it_works() {
        let server = ScriptedServer::websocket(|peer| match peer.nth {
            // Cut, closed, over the time of the server, and its backend down.
            0..=1 => {}
            2..=3 => peer.answer_login(&[]),
            4..=5 => peer.answer_login(&["Authentication timeout"]),
            6..=7 => peer.answer_login(&[
                "err: Error while sending authentication request to nextcloud: timeout",
            ]),
            8..=9 => peer.send("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n"),
            _ => {
                if let Some(mut websocket) = peer.accept_login() {
                    let _ = websocket.send(Message::text("authenticated"));
                    peer.hold();
                }
            }
        });
        with_client(Provider::Nextcloud, |client, states, failures| {
            client.configure(&server.url(), "alice", "secret", true);
            assert!(pump_until(|| has_state(states, PushState::Connected)));
            assert!(!has_state(states, PushState::AuthRequired));
            assert_eq!(server.requests(), 11);
            assert_eq!(failures.borrow().len(), 1, "{failures:?}");
        });
    }

    #[test]
    fn the_reason_of_a_close_quotes_the_server() {
        let server = ScriptedServer::websocket(|peer| {
            peer.answer_login(&["err: Error while sending authentication request to nextcloud"]);
        });
        let events = run_worker(&server, long_timing());
        assert!(
            matches!(&events[..], [PushEventKind::Closed { reason, .. }]
                if reason.contains("The server said: err: Error while sending")),
            "{events:?}"
        );
    }

    /// A proxy that cuts idle streams every minute must not fill the log.
    #[test]
    fn the_log_has_a_line_per_change_and_not_per_cut() {
        const CUTS: usize = 12;
        let server = ScriptedServer::event_stream(|peer| match peer.nth {
            0..CUTS => {
                peer.send(SSE_HEAD);
                std::thread::sleep(Duration::from_millis(150));
            }
            CUTS..20 => peer.send("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n"),
            _ => {
                peer.send(SSE_HEAD);
                peer.hold();
            }
        });
        with_client(Provider::OpenCloud, |client, states, lines| {
            client.inner.borrow_mut().stable_connection = Duration::from_millis(30);
            client.configure(&server.url(), "alice", "secret", true);
            assert!(pump_until(|| server.requests() > CUTS));
            assert_eq!(connected_count(states), CUTS);
            assert!(lines.borrow().is_empty(), "{lines:?}");

            assert!(pump_until(|| server.requests() > 20));
            assert!(pump_until(|| lines.borrow().len() >= 2));
            let lines = lines.borrow();
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert!(lines[0].starts_with("push channel unavailable, retrying: "));
            assert!(lines[0].contains("503"), "{lines:?}");
            assert_eq!(lines[1], "push channel works again");
        });
    }

    /// Authenticating and closing at once is a failure, so it must not
    /// alternate the two lines.
    #[test]
    fn a_flapping_channel_is_logged_once() {
        let server = ScriptedServer::websocket(|peer| peer.answer_login(&["authenticated"]));
        with_client(Provider::Nextcloud, |client, states, lines| {
            client.configure(&server.url(), "alice", "secret", true);
            assert!(pump_until(|| connected_count(states) >= 10));
            assert_eq!(lines.borrow().len(), 1, "{lines:?}");
        });
    }

    #[test]
    fn an_event_stream_that_fails_is_retried_until_it_works() {
        let server = ScriptedServer::event_stream(|peer| {
            match peer.nth {
            0..=1 => peer.send("HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n"),
            2..=4 => peer.send("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n"),
            5 => peer.send("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\nff\r\nevent: pos"),
            _ => {
                peer.send(SSE_HEAD);
                peer.hold();
            }
        }
        });
        with_client(Provider::OpenCloud, |client, states, _| {
            client.configure(&server.url(), "alice", "secret", true);
            assert!(pump_until(|| connected_count(states) == 2));
            assert!(!has_state(states, PushState::AuthRequired));
            assert_eq!(server.requests(), 7);
        });
    }

    /// An administrator may refuse the capabilities for a while (maintenance,
    /// a firewall). That says nothing about the password.
    #[test]
    fn forbidden_capabilities_do_not_ask_for_credentials() {
        let server = ScriptedServer::start(|peer| {
            peer.send("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
        });
        let events = run_worker(&server, long_timing());
        assert_eq!(failure(&events), "Capabilities returned HTTP 403.");
    }

    #[test]
    fn a_rejected_token_falls_back_to_the_password() {
        let server = ScriptedServer::start(|peer| {
            if peer.is_capabilities() {
                peer.send_capabilities(true);
            } else if peer.head.starts_with("POST /pre_auth") {
                peer.send_json("token-1");
            } else if let Some(mut websocket) = peer.accept_login() {
                let rejected = peer.logins.lock().unwrap().len() == 1;
                let answer = if rejected {
                    INVALID_CREDENTIALS
                } else {
                    "authenticated"
                };
                let _ = websocket.send(Message::text(answer));
                peer.hold();
            }
        });
        with_client(Provider::Nextcloud, |client, states, _| {
            client.configure(&server.url(), "alice", "secret", true);
            assert!(pump_until(|| has_state(states, PushState::Connected)));
            // notify_push always reads two messages: with the token alone it
            // would wait for the second one until it gives up.
            assert_eq!(server.logins(), [["", "token-1"], ["alice", "secret"]]);
            assert_eq!(client.inner.borrow().auth_failure_count, 0);
        });
    }

    #[test]
    fn a_rejected_token_does_not_count_as_a_rejected_password() {
        let server = ScriptedServer::start(|peer| {
            if peer.is_capabilities() {
                peer.send_capabilities(true);
            } else if peer.head.starts_with("POST /pre_auth") {
                peer.send_json("token-1");
            } else {
                peer.answer_login(&[INVALID_CREDENTIALS]);
            }
        });
        with_client(Provider::Nextcloud, |client, states, _| {
            client.set_backoff_scale(0.001);
            client.configure(&server.url(), "alice", "secret", true);
            assert!(pump_until(|| has_state(states, PushState::AuthRequired)));
            let logins = server.logins();
            let passwords = logins.iter().filter(|login| login[0] == "alice").count();
            assert_eq!(passwords, MAX_PUSH_AUTH_ATTEMPTS as usize, "{logins:?}");
            assert!(logins.len() > passwords, "{logins:?}");
        });
    }

    /// A proxy answers 401 for a moment while the server behind it starts.
    #[test]
    fn a_single_unauthorized_answer_is_confirmed_first() {
        let server = ScriptedServer::event_stream(|peer| match peer.nth {
            0..=1 => peer.send("HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n"),
            _ => {
                peer.send(SSE_HEAD);
                peer.hold();
            }
        });
        with_client(Provider::OpenCloud, |client, states, lines| {
            client.configure(&server.url(), "alice", "secret", true);
            assert!(pump_until(|| has_state(states, PushState::Connected)));
            assert!(!has_state(states, PushState::AuthRequired));
            assert!(lines.borrow().is_empty(), "{lines:?}");
        });
    }

    #[test]
    fn a_missing_channel_is_looked_for_again() {
        let asked = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&asked);
        let server = ScriptedServer::start(move |peer| {
            if !peer.is_capabilities() {
                if let Some(mut websocket) = peer.accept_login() {
                    let _ = websocket.send(Message::text("authenticated"));
                    peer.hold();
                }
            } else {
                match seen.fetch_add(1, Ordering::SeqCst) {
                    0 => peer.send_json(r#"{"ocs":{"data":{"capabilities":{}}}}"#),
                    1..=3 => peer.send("HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n"),
                    _ => peer.send_capabilities(false),
                }
            }
        });
        with_client(Provider::Nextcloud, |client, states, _| {
            // An hour becomes 360 ms.
            client.configure(&server.url(), "alice", "secret", true);
            assert!(pump_until(|| has_state(states, PushState::Connected)));
            assert!(has_state(states, PushState::Unsupported));
            assert!(has_state(states, PushState::AuthRequired));
        });
    }

    /// The events of a connection, handled without a server.
    fn close_after(client: &NotifyPushClient, kinds: Vec<PushEventKind>) -> usize {
        let generation = client.inner.borrow().generation;
        for kind in kinds {
            client.handle_event(PushEvent { generation, kind });
        }
        client.handle_event(PushEvent {
            generation,
            kind: PushEventKind::Closed {
                reason: "closed".to_string(),
                auth_mode: AuthMode::Password,
                authenticated: true,
            },
        });
        let index = client.inner.borrow().backoff_index;
        index
    }

    #[test]
    fn only_a_channel_that_works_restarts_the_backoff() {
        with_client(Provider::Nextcloud, |client, _, _| {
            {
                let mut inner = client.inner.borrow_mut();
                inner.enabled = true;
                inner.backoff_scale = 10_000.0;
            }
            use PushEventKind::{Authenticated, FileNotification};
            // notify_push accepts the login of a user over its connection
            // limit and then closes.
            assert_eq!(close_after(client, vec![Authenticated]), 1);
            assert_eq!(close_after(client, vec![Authenticated]), 2);
            assert_eq!(close_after(client, vec![Authenticated]), 3);
            let notice = FileNotification(Vec::new());
            assert_eq!(close_after(client, vec![Authenticated, notice]), 1);
            assert_eq!(close_after(client, vec![Authenticated]), 2);
            client.inner.borrow_mut().stable_connection = Duration::ZERO;
            client.watch_stability();
            assert!(pump_until(|| client.inner.borrow().stable.is_none()));
            assert_eq!(close_after(client, vec![Authenticated]), 1);
        });
    }

    /// The next attempt may be minutes away, longer than a connection needs to
    /// count as working.
    #[test]
    fn a_closed_connection_does_not_count_as_working_later() {
        with_client(Provider::Nextcloud, |client, _, lines| {
            let wait = Duration::from_millis(100);
            {
                let mut inner = client.inner.borrow_mut();
                inner.enabled = true;
                inner.backoff_scale = 10_000.0;
                inner.stable_connection = wait;
            }
            for _ in 0..UNAVAILABLE_AFTER {
                close_after(client, vec![PushEventKind::Authenticated]);
            }
            let closed = Instant::now();
            assert!(pump_until(|| closed.elapsed() > wait * 3));
            assert_eq!(client.inner.borrow().failures, UNAVAILABLE_AFTER);
            let lines = lines.borrow();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].starts_with("push channel unavailable, retrying: "));
        });
    }

    #[test]
    fn closed_connections_do_not_count_as_rejected_logins() {
        with_client(Provider::Nextcloud, |client, states, _| {
            {
                let mut inner = client.inner.borrow_mut();
                inner.enabled = true;
                inner.backoff_scale = 10_000.0;
            }
            let generation = client.inner.borrow().generation;
            for _ in 0..MAX_PUSH_AUTH_ATTEMPTS {
                client.handle_event(PushEvent {
                    generation,
                    kind: PushEventKind::Closed {
                        reason: "closed".to_string(),
                        auth_mode: AuthMode::Password,
                        authenticated: false,
                    },
                });
            }
            client.handle_event(PushEvent {
                generation,
                kind: PushEventKind::LoginRejected {
                    auth_mode: AuthMode::Password,
                },
            });
            assert!(!has_state(states, PushState::AuthRequired));
            assert_eq!(client.inner.borrow().auth_failure_count, 1);
        });
    }

    #[test]
    fn a_network_that_comes_back_restarts_the_backoff() {
        with_client(Provider::Nextcloud, |client, states, _| {
            client.configure("http://127.0.0.1:1/", "alice", "secret", true);
            assert!(pump_until(|| client.inner.borrow().backoff_index >= 4));
            client.set_backoff_scale(10_000.0);
            client.set_online(false);
            states.borrow_mut().clear();
            client.set_online(true);
            assert!(pump_until(|| has_state(states, PushState::Reconnecting)));
            assert_eq!(client.inner.borrow().backoff_index, 1);
        });
    }

    #[test]
    fn the_delays_are_spread_and_never_longer_than_the_table() {
        let delays: Vec<f64> = (0..200).map(|_| jittered(300)).collect();
        assert!(delays.iter().all(|delay| (225.0..=300.0).contains(delay)));
        assert!(delays.iter().any(|delay| *delay != delays[0]));
    }

    #[test]
    fn a_worker_that_dies_is_replaced() {
        let server = ScriptedServer::start(|peer| peer.hold());
        with_client(Provider::Nextcloud, |client, states, _| {
            client.configure(&server.url(), "alice", "secret", true);
            let generation = client.inner.borrow().generation;
            // A panic drops the sender without an event.
            let (tx, rx) = async_channel::unbounded();
            drop(tx);
            client.spawn_consumer(generation, rx);
            assert!(pump_until(|| {
                let connecting =
                    |(state, _): &&(PushState, String)| *state == PushState::Connecting;
                states.borrow().iter().filter(connecting).count() >= 2
            }));
        });
    }

    #[test]
    fn the_reported_reason_has_no_password() {
        let server = ScriptedServer::websocket(|peer| {
            peer.answer_login(&["err: bad login for alice:hunter2-hunter2"]);
        });
        with_client(Provider::Nextcloud, |client, _, failures| {
            client.configure(&server.url(), "alice", "hunter2-hunter2", true);
            assert!(pump_until(|| !failures.borrow().is_empty()));
            let failures = failures.borrow();
            assert!(failures[0].contains("The server said: err: bad login"));
            assert!(!failures[0].contains("hunter2"), "{failures:?}");
        });
    }

    #[test]
    fn an_ipv6_server_keeps_its_brackets() {
        let base = "https://[2001:db8::1]:8443";
        let sse = parse_url(&sse_subscribe_url(base)).expect("a valid URL");
        assert_eq!((sse.host.as_str(), sse.port), ("2001:db8::1", 8443));
        assert!(build_http_request("GET", &sse, &[]).contains("Host: [2001:db8::1]:8443\r\n"));

        let websocket = "wss://[2001:db8::1]:8443/push/ws";
        assert_eq!(validate_push_transport(base, websocket), Ok(()));
        let parts = parse_url(websocket).expect("a valid URL");
        let request = build_handshake_request(&parts, "key");
        assert!(
            request.starts_with("GET /push/ws HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(
            request.contains("Host: [2001:db8::1]:8443\r\n"),
            "{request}"
        );
    }

    #[test]
    fn the_host_header_omits_only_the_port_of_its_scheme() {
        for (url, host) in [
            ("https://cloud.example.com", "cloud.example.com"),
            ("wss://cloud.example.com:443/ws", "cloud.example.com"),
            ("https://cloud.example.com:80", "cloud.example.com:80"),
            ("http://cloud.example.com:443", "cloud.example.com:443"),
            ("http://[::1]", "[::1]"),
        ] {
            let parts = parse_url(url).expect("a valid URL");
            assert_eq!(host_authority(&parts), host, "{url}");
        }
    }

    #[test]
    fn parse_file_id_list_reads_a_json_array_of_ints() {
        assert_eq!(parse_file_id_list(" [141, 142]"), vec![141, 142]);
    }

    #[test]
    fn parse_file_id_list_returns_empty_for_non_array_or_non_int() {
        assert!(parse_file_id_list("").is_empty());
        assert!(parse_file_id_list("not a list").is_empty());
        assert!(parse_file_id_list("{}").is_empty());
        // Non-numeric entries are dropped but numeric ones are kept (the
        // official client ignores non-integer array entries).
        assert_eq!(parse_file_id_list("[141, \"two\"]"), vec![141]);
        assert!(parse_file_id_list("[\"a\",\"b\"]").is_empty());
    }
}
