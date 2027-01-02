//! Nextcloud HTTP/WebDAV API client.
//!
//! Port of `src/nextsync/nextcloud/api.py` (v0.4.0): a synchronous client used
//! by the remote folder picker (#25) and the setup wizard. Three operations:
//!
//! - [`NextcloudApi::validate_credentials`]: OCS user lookup
//!   (`GET /ocs/v2.php/cloud/user?format=json`) to check a server/user/password
//!   triple and fetch the account display name.
//! - [`NextcloudApi::probe_remote`]: shallow WebDAV PROPFIND (Depth 1, no file
//!   bodies) to check a folder exists and holds at least one entry.
//! - [`NextcloudApi::list_remote_folders`]: PROPFIND against the account root
//!   to list existing top-level folders as normalized paths (`/Documents`).
//! - [`NextcloudApi::revoke_app_password`]: invalidate the app password used
//!   for the session (`DELETE /ocs/v2.php/core/apppassword`) when an account is
//!   removed.
//! - [`NextcloudApi::notifications`]: list the account's server notifications
//!   (shares, comments, mentions) for desktop notifications.
//! - [`NextcloudApi::validate_opencloud_credentials`] /
//!   [`NextcloudApi::list_opencloud_spaces`] /
//!   [`NextcloudApi::probe_opencloud_space`]: OpenCloud has no OCS API, so its
//!   helpers talk to the LibreGraph API (`/graph/v1.0/me`, `/graph/v1.0/drives`)
//!   with `Basic user:app-token` for validation and space listing (verified
//!   against a real OpenCloud deployment: the WebDAV spaces root rejects
//!   PROPFIND with 405, so only Graph can list), and to
//!   `/remote.php/dav/spaces/<id>/` for the space probe.
//!
//! # HTTP client choice (verified)
//!
//! The crate had no HTTP client before this module (Cargo.toml checked).
//! [`ureq`] 3.2.0 was chosen over `reqwest` blocking because it is:
//! - synchronous/blocking and pure Rust with a `rustls` TLS backend, matching
//!   the crate's existing TLS stack (`rustls` 0.23 + `rustls-native-certs`,
//!   already used by the `tungstenite` push client) — verified in the official
//!   docs (docs.rs/ureq/3.2.0) and in ureq's `Cargo.toml` (feature `rustls`,
//!   dependency `rustls ^0.23.22`),
//! - MSRV 1.71.1 (verified in `Cargo.toml` of the `3.2.0` tag), below the
//!   crate's declared `rust-version = "1.83"`. ureq 3.3+/3.4 raised the MSRV to
//!   1.85, so the dependency is pinned with `~3.2` to avoid silently breaking
//!   the project's declared MSRV on a future `cargo update`.
//! - able to issue arbitrary HTTP methods (WebDAV PROPFIND): ureq routes any
//!   `http::Request` through `Agent::run`, and non-standard methods are allowed
//!   with `allow_non_standard_methods(true)` — the same pattern as ureq's own
//!   `propfind_with_body` test (`src/lib.rs`, issue #1034).
//! - status codes are *not* turned into errors (`http_status_as_error(false)`),
//!   so the API layer maps 401/403 to `ApiError::AuthRejected` and other
//!   non-2xx codes itself, exactly like the Python.
//!
//! The concrete library stays an implementation detail: the module's public
//! surface only exposes the injectable [`HttpClient`] trait (the Rust analogue
//! of the Python `HttpClient`), so tests can use a fake backend or a local
//! server without touching the network or the real HTTP library.
//!
//! XML is parsed with [`roxmltree`] (0.21, MSRV 1.60, namespace-aware), the
//! Rust counterpart of Python's `xml.etree.ElementTree`: the `{DAV:}` expanded
//! names map to `("DAV:", name)` tuples.
//!
//! # Deviations from `api.py` (motivated)
//!
//! - The Python API is callback-asynchronous; this port is synchronous and
//!   returns `Result`, per the crate's module contract.
//! - `validate_credentials` returns `Ok(None)` when the payload has no
//!   `display-name`, matching the Python (which passes `None` to its callback).

use std::error::Error;
use std::fmt;
use std::time::Duration;

use crate::nextcloud::provider::Provider;
use crate::storage::config::AccountConfig;
use crate::util::i18n::t;
use data_encoding::BASE64;
use native_engine::http::{parse_xml, read_listing, MAX_LISTING_BYTES};
use roxmltree::Node;

/// PROPFIND body requesting `resourcetype` and `getcontentlength` (no file
/// bodies are ever downloaded).
const PROPFIND_BODY: &[u8] = b"<?xml version=\"1.0\"?><d:propfind xmlns:d=\"DAV:\"><d:prop><d:resourcetype/><d:getcontentlength/></d:prop></d:propfind>";

/// PROPFIND body requesting only `<getetag/>`, used for the cheap root ETag
/// poll that gates the periodic remote reconciliation (issue #189). Unlike
/// [`PROPFIND_BODY`] it asks for a single property so the response is small
/// and the comparison is just the folder's own ETag.
const PROPFIND_ETAG_BODY: &[u8] = b"<?xml version=\"1.0\"?><d:propfind xmlns:d=\"DAV:\"><d:prop><d:getetag/></d:prop></d:propfind>";

/// PROPFIND body for the total size of one folder.
const PROPFIND_SIZE_BODY: &[u8] = b"<?xml version=\"1.0\"?><d:propfind xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\"><d:prop><oc:size/></d:prop></d:propfind>";

/// ownCloud namespace of the size property.
const OC_NS: &str = "http://owncloud.org/ns";

/// PROPFIND body for the trashbin listing (issue #38): the Nextcloud
/// trash properties plus the resource type.
const TRASH_PROPFIND_BODY: &[u8] = b"<?xml version=\"1.0\"?><d:propfind xmlns:d=\"DAV:\" xmlns:nc=\"http://nextcloud.org/ns\"><d:prop><d:resourcetype/><nc:trashbin-filename/><nc:trashbin-original-location/><nc:trashbin-deletion-time/></d:prop></d:propfind>";

/// Nextcloud namespace of the trashbin properties.
const NC_NS: &str = "http://nextcloud.org/ns";

/// Request timeout in seconds, mirroring the Python `HttpClient(timeout=30)`.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// WebDAV namespace URI (the `{DAV:}` of the Python `xml.etree`).
const DAV_NS: &str = "DAV:";

/// What the user reads when the server certificate is refused (issue #404).
/// It names what is required and promises nothing: a self-signed certificate
/// marked as an authority is refused even after trusting it.
pub(crate) const CERTIFICATE_MESSAGE: &str = "The server's certificate is not valid or not trusted. This computer has to trust the authority that signed it, and the certificate has to be in date and match the server address. A self-signed certificate may be refused even so.";

/// Error returned by the Nextcloud API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// The server rejected the credentials (HTTP 401/403).
    AuthRejected,
    /// The server answered with an unexpected HTTP status.
    Http { status: u16 },
    /// The response body was not valid XML or JSON.
    InvalidResponse,
    /// Transport-level failure (connection, DNS, TLS, timeout).
    Transport,
    /// The TLS certificate of the server did not pass validation.
    Certificate,
    /// A listing over [`MAX_LISTING_BYTES`].
    TooLarge,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AuthRejected => f.write_str("The server rejected these credentials."),
            Self::Http { status } => write!(f, "The server returned HTTP {status}."),
            Self::InvalidResponse => f.write_str("Invalid server response."),
            Self::Transport => f.write_str("Network error."),
            Self::Certificate => f.write_str(CERTIFICATE_MESSAGE),
            Self::TooLarge => write!(
                f,
                "The server listing is larger than {} MiB.",
                MAX_LISTING_BYTES >> 20
            ),
        }
    }
}

impl ApiError {
    /// The user-visible sentence, translated. `Display` stays in English for
    /// the log.
    pub fn message(&self) -> String {
        match self {
            Self::AuthRejected => t("The server rejected these credentials.").to_string(),
            Self::Certificate => t(CERTIFICATE_MESSAGE).to_string(),
            Self::Http { status } => {
                t("The server returned HTTP {status}.").replacen("{status}", &status.to_string(), 1)
            }
            Self::InvalidResponse => t("Invalid server response.").to_string(),
            Self::Transport => t("Network error.").to_string(),
            Self::TooLarge => t("The server listing is larger than {size} MiB.").replacen(
                "{size}",
                &(MAX_LISTING_BYTES >> 20).to_string(),
                1,
            ),
        }
    }
}

impl Error for ApiError {}

/// A raw HTTP response: status code plus body bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP status code, including non-2xx (4xx/5xx are not errors).
    pub status: u16,
    /// Raw response body.
    pub body: Vec<u8>,
}

/// Display name plus storage quota for the account summary card.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AccountSummary {
    /// The server-side display name, when present.
    pub display_name: Option<String>,
    /// Storage used, in bytes. `None` when the server reports no quota.
    pub used: Option<u64>,
    /// Storage total, in bytes. `None` when unlimited.
    pub total: Option<u64>,
}

impl AccountSummary {
    /// Human-readable usage, e.g. `53.2 GB used · unlimited` or
    /// `53.2 GB of 100 GB used`.
    pub fn usage_label(&self) -> String {
        match (self.used, self.total) {
            (Some(used), Some(total)) => {
                format!("{} / {}", format_bytes(used), format_bytes(total))
            }
            (Some(used), None) => format!("{} · {}", format_bytes(used), "unlimited"),
            (None, _) => String::new(),
        }
    }
}

fn quota_values(payload: &serde_json::Value) -> (Option<u64>, Option<u64>) {
    let quota = payload.get("quota");
    let used = quota
        .and_then(|quota| quota.get("used"))
        .and_then(serde_json::Value::as_f64)
        .filter(|used| *used >= 0.0)
        .map(|used| used as u64);
    let total = quota
        .and_then(|quota| quota.get("total"))
        .and_then(serde_json::Value::as_f64)
        .filter(|total| *total > 0.0)
        .map(|total| total as u64);
    (used, total)
}

/// What kind of LibreGraph drive an OpenCloud space comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OpenCloudSpaceKind {
    /// The account's own personal space.
    Personal,
    /// A project space.
    Project,
    /// A resource somebody shared with the account (`driveType` `mountpoint`).
    /// The drive name is the original resource name (issue #327).
    Share,
}

/// Index of the space a picker should select first.
///
/// `configured` wins when it matches a listed space (adding a sibling folder
/// keeps the previous choice); otherwise the account's own personal space is
/// preferred over projects and received shares.
pub fn default_opencloud_space_index(spaces: &[OpenCloudSpace], configured: Option<&str>) -> usize {
    configured
        .and_then(|id| spaces.iter().position(|space| space.id == id))
        .or_else(|| {
            spaces
                .iter()
                .position(|space| space.kind == OpenCloudSpaceKind::Personal)
        })
        .unwrap_or(0)
}

/// One OpenCloud space discovered over WebDAV.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCloudSpace {
    /// The space id (a UUID).
    pub id: String,
    /// The space display name (`<d:displayname>`), when the server sends it.
    pub display_name: Option<String>,
    /// Where the drive comes from. Received shares are sync targets too.
    pub kind: OpenCloudSpaceKind,
}

impl OpenCloudSpace {
    /// Display label for pickers: the drive name, or the id when the server
    /// sends no name at all.
    pub fn label(&self) -> String {
        self.display_name.clone().unwrap_or_else(|| self.id.clone())
    }
}

/// One server notification (shares, comments, mentions) from the OCS
/// notifications endpoint. Only the fields needed for a desktop notification
/// are parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerNotification {
    /// The numeric id used to deduplicate notifications across polls.
    pub notification_id: i64,
    /// The app that produced it (e.g. `files_sharing`, `comments`, `spreed`).
    pub app: String,
    /// The parsed subject, e.g. "Alice shared a file with you".
    pub subject: String,
    /// The parsed message (optional; many notifications only have a subject).
    pub message: Option<String>,
}

/// Format bytes with binary prefixes (KiB/MiB/GiB), one decimal.
pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNIT: f64 = 1024.0;
    let value = bytes as f64;
    if value >= UNIT * UNIT * UNIT {
        format!("{:.1} GiB", value / (UNIT * UNIT * UNIT))
    } else if value >= UNIT * UNIT {
        format!("{:.1} MiB", value / (UNIT * UNIT))
    } else if value >= UNIT {
        format!("{:.1} KiB", value / UNIT)
    } else {
        format!("{bytes} B")
    }
}

/// Minimal HTTP transport abstraction, mirror of the Python `HttpClient`.
///
/// `request` returns transport failures as `Err(ApiError::Transport)`; every
/// HTTP status — including 401/403 and 5xx — is delivered as `Ok` in
/// [`HttpResponse`] so callers can map it themselves (like the Python
/// `done(status, body, error)` callback).
pub trait HttpClient {
    /// Perform an HTTP request and return the status plus the raw body.
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, ApiError>;
}

/// One `<d:response>` of a PROPFIND multistatus, pre-normalized.
struct PropfindEntry {
    /// `urlsplit(href).path` with the trailing slash stripped.
    href_path: String,
    /// Whether the resource is a collection (`<d:collection/>`).
    is_collection: bool,
    /// `<d:getcontentlength>` of a file response, when present.
    content_length: Option<u64>,
}

/// One item in the user's server-side trashbin (issue #38).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashItem {
    /// Original name (`nc:trashbin-filename`, e.g. `a.txt`), for display.
    pub filename: String,
    /// Name of the item inside the `trash` collection, decoded from its href
    /// (e.g. `a.txt.d1678901234`). The server only finds it by this name.
    pub trash_name: String,
    /// Original path relative to the account root
    /// (`nc:trashbin-original-location`), when the server reports it.
    pub original_location: Option<String>,
    /// Deletion time as a unix timestamp in seconds
    /// (`nc:trashbin-deletion-time`).
    pub deletion_time: Option<i64>,
    /// Whether the trashed item is a folder.
    pub is_collection: bool,
}

/// Nextcloud HTTP API client (remote folder picker + setup wizard).
pub struct NextcloudApi {
    http: Box<dyn HttpClient>,
}

impl NextcloudApi {
    /// Create a client with the production HTTP backend (ureq + rustls).
    pub fn new() -> Self {
        Self::with_http(Box::new(UreqHttpClient::new()))
    }

    /// Create a client with a custom transport (tests inject a fake here).
    pub fn with_http(http: Box<dyn HttpClient>) -> Self {
        Self { http }
    }

    /// Validate credentials against the OCS user endpoint.
    ///
    /// Returns the account's `display-name`, or `Ok(None)` when the payload
    /// does not carry one. HTTP 401/403 map to [`ApiError::AuthRejected`].
    pub fn validate_credentials(
        &self,
        server: &str,
        username: &str,
        password: &str,
    ) -> Result<Option<String>, ApiError> {
        let url = format!(
            "{}/ocs/v2.php/cloud/user?format=json",
            server.trim_end_matches('/')
        );
        let authorization = basic_authorization(username, password);
        let headers = [
            ("Accept", "application/json"),
            ("OCS-APIREQUEST", "true"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self.http.request("GET", &url, &headers, None)?;
        map_status(response.status)?;
        let payload: serde_json::Value =
            serde_json::from_slice(&response.body).map_err(|_| ApiError::InvalidResponse)?;
        let display_name = payload
            .get("ocs")
            .and_then(|ocs| ocs.get("data"))
            .and_then(|data| data.get("display-name"))
            .and_then(|name| name.as_str())
            .map(str::to_owned);
        Ok(display_name)
    }

    /// "Sign in again" with `password`: [`Self::check_sign_in`] against the
    /// users the folders of `account` were synchronized with. Reads files.
    pub fn sign_in_again(&self, account: &AccountConfig, password: &str) -> Result<bool, ApiError> {
        self.check_sign_in(
            account.provider,
            &account.server_url,
            &account.login_name,
            password,
            &crate::storage::config::synced_users(account),
        )
    }

    /// Check the password typed in "Sign in again", the way each provider's
    /// setup does. `Ok(false)` means the server now gives this user name to
    /// another user than the ones its folders were synchronized with
    /// (`synced`) or it did before, so nothing must be saved.
    fn check_sign_in(
        &self,
        provider: Provider,
        server: &str,
        username: &str,
        password: &str,
        synced: &[String],
    ) -> Result<bool, ApiError> {
        let endpoint = native_engine::user_id::endpoint(provider.into());
        let url = format!("{}{endpoint}", server.trim_end_matches('/'));
        let authorization = basic_authorization(username, password);
        let headers = [
            ("Accept", "application/json"),
            ("OCS-APIREQUEST", "true"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self.http.request("GET", &url, &headers, None)?;
        map_status(response.status)?;
        serde_json::from_slice::<serde_json::Value>(&response.body)
            .map_err(|_| ApiError::InvalidResponse)?;
        Ok(native_engine::user_id::confirm(
            provider.into(),
            server,
            username,
            &response.body,
            synced,
        ))
    }

    /// Server health probe (issue #179): a short GET to the server root.
    ///
    /// Any HTTP response (2xx/3xx/4xx) means the server is up and answering;
    /// a transport failure or a 5xx (a reverse proxy whose backend is down,
    /// a dead upstream) means it is not. Used by the engine to tell "the
    /// folder broke" from "the account is unreachable".
    pub fn server_status(&self, server: &str) -> Result<(), ApiError> {
        let url = format!("{}/", server.trim_end_matches('/'));
        let response = self.http.request("GET", &url, &[], None)?;
        if (500..600).contains(&response.status) {
            return Err(ApiError::Http {
                status: response.status,
            });
        }
        Ok(())
    }

    /// Account summary from the OCS user endpoint: display name plus quota.
    ///
    /// `used`/`total` are bytes; servers with no quota report negative
    /// values (e.g. `-3`), which map to `None` (render "unlimited").
    pub fn account_summary(
        &self,
        server: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSummary, ApiError> {
        let url = format!(
            "{}/ocs/v2.php/cloud/user?format=json",
            server.trim_end_matches('/')
        );
        let authorization = basic_authorization(username, password);
        let headers = [
            ("Accept", "application/json"),
            ("OCS-APIREQUEST", "true"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self.http.request("GET", &url, &headers, None)?;
        map_status(response.status)?;
        let payload: serde_json::Value =
            serde_json::from_slice(&response.body).map_err(|_| ApiError::InvalidResponse)?;
        let data = payload
            .get("ocs")
            .and_then(|ocs| ocs.get("data"))
            .cloned()
            .unwrap_or_default();
        let display_name = data
            .get("display-name")
            .and_then(|name| name.as_str())
            .map(str::to_owned);
        let (used, total) = quota_values(&data);
        Ok(AccountSummary {
            display_name,
            used,
            total,
        })
    }

    /// Account summary through the API that belongs to each provider.
    pub fn account_summary_for_provider(
        &self,
        provider: crate::nextcloud::provider::Provider,
        server: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSummary, ApiError> {
        match provider {
            crate::nextcloud::provider::Provider::Nextcloud => {
                self.account_summary(server, username, password)
            }
            crate::nextcloud::provider::Provider::OpenCloud => {
                self.opencloud_account_summary(server, username, password)
            }
        }
    }

    /// Account-level quota from every LibreGraph drive visible to the user.
    ///
    /// OpenCloud has no account quota in the Nextcloud OCS user endpoint. The
    /// account card therefore sums `quota.used` across `/me/drives`. A total
    /// is available only when every drive reports a finite positive total.
    /// Missing or negative usage values stay unknown, matching the Nextcloud
    /// summary behavior.
    pub fn opencloud_account_summary(
        &self,
        server: &str,
        username: &str,
        token: &str,
    ) -> Result<AccountSummary, ApiError> {
        let url = format!("{}/graph/v1.0/me/drives", server.trim_end_matches('/'));
        let authorization = basic_authorization(username, token);
        let headers = [("Authorization", authorization.as_str())];
        let response = self.http.request("GET", &url, &headers, None)?;
        map_status(response.status)?;
        let payload: serde_json::Value =
            serde_json::from_slice(&response.body).map_err(|_| ApiError::InvalidResponse)?;
        let drives = payload
            .get("value")
            .and_then(serde_json::Value::as_array)
            .ok_or(ApiError::InvalidResponse)?;
        let mut used = None;
        let mut total = 0u64;
        let mut all_totals = !drives.is_empty();
        for drive in drives {
            let (drive_used, drive_total) = quota_values(drive);
            if let Some(drive_used) = drive_used {
                used = Some(
                    used.unwrap_or(0u64)
                        .checked_add(drive_used)
                        .ok_or(ApiError::InvalidResponse)?,
                );
            }
            if let Some(drive_total) = drive_total {
                total = total
                    .checked_add(drive_total)
                    .ok_or(ApiError::InvalidResponse)?;
            } else {
                all_totals = false;
            }
        }
        Ok(AccountSummary {
            display_name: None,
            used,
            total: all_totals.then_some(total),
        })
    }

    /// Create the remote folder (and any missing parents) over WebDAV MKCOL.
    ///
    /// The engine reconciles against a remote path that must already exist on
    /// the server, so the app creates the target itself before the first
    /// sync. Idempotent per segment:
    /// 201 (created) and 405 (already exists) both succeed; 401/403 map to
    /// [`ApiError::AuthRejected`]; an empty `remote_path` (the account root)
    /// is a no-op.
    pub fn ensure_remote_folder(
        &self,
        server: &str,
        username: &str,
        password: &str,
        remote_path: &str,
    ) -> Result<(), ApiError> {
        if remote_path.trim_matches('/').is_empty() {
            return Ok(());
        }
        let base = self.dav_base(server, username, password);
        self.mkcol_segments(&base, username, password, remote_path)
    }

    /// Create the remote folder inside an OpenCloud space over WebDAV MKCOL
    /// (issue #55).
    ///
    /// OpenCloud folders map a whole space; a non-empty `remote_path` is the
    /// optional `--remote-folder` subpath. `MKCOL
    /// /remote.php/dav/spaces/<id>/<path>/` answers 201 on a real deployment
    /// (verified), so the same segment-by-segment creation the Nextcloud
    /// path uses applies. The space root itself (empty `remote_path`) is
    /// managed by the server and stays a no-op.
    pub fn ensure_opencloud_folder(
        &self,
        server: &str,
        username: &str,
        token: &str,
        space_id: &str,
        remote_path: &str,
    ) -> Result<(), ApiError> {
        let space = space_id.trim_matches('/');
        if space.is_empty() || remote_path.trim_matches('/').is_empty() {
            return Ok(());
        }
        let base = format!(
            "{}/remote.php/dav/spaces/{space}",
            server.trim_end_matches('/')
        );
        self.mkcol_segments(&base, username, token, remote_path)
    }

    /// Shared MKCOL walk: create each missing path segment under `base`.
    /// Idempotent per segment (201 created and 405 exists both succeed);
    /// 401/403 map to [`ApiError::AuthRejected`].
    fn mkcol_segments(
        &self,
        base: &str,
        username: &str,
        password: &str,
        remote_path: &str,
    ) -> Result<(), ApiError> {
        let path = remote_path.trim_matches('/');
        if path.is_empty() {
            return Ok(());
        }
        let authorization = basic_authorization(username, password);
        let mut accumulated = String::new();
        for segment in path.split('/') {
            if segment.is_empty() {
                continue;
            }
            if !accumulated.is_empty() {
                accumulated.push('/');
            }
            accumulated.push_str(&percent_encode_path(segment));
            let url = format!("{base}/{accumulated}");
            let response = self.http.request(
                "MKCOL",
                &url,
                &[("Authorization", authorization.as_str())],
                None,
            )?;
            match response.status {
                201 | 405 => {}
                401 | 403 => return Err(ApiError::AuthRejected),
                status => return Err(ApiError::Http { status }),
            }
        }
        Ok(())
    }

    /// Probe whether a remote folder exists and holds at least one entry,
    /// using a shallow PROPFIND (Depth 1, no file bodies).
    ///
    /// `remote_path` uses the normalized config form (`""` for the account
    /// root, otherwise `/Documents`). A `true` result means the folder exists
    /// and has at least one child; a folder that does not exist yet has none.
    pub fn probe_remote(
        &self,
        server: &str,
        username: &str,
        password: &str,
        remote_path: &str,
    ) -> Result<bool, ApiError> {
        let base = self.dav_base(server, username, password);
        let folder = format!(
            "{base}{}/",
            percent_encode_path(remote_path.trim_end_matches('/'))
        );
        let folder_path = href_path_of(&folder).to_owned();
        let entries = match self.propfind(&folder, username, password) {
            Err(ApiError::Http { status: 404 }) if !remote_path.is_empty() => return Ok(false),
            result => result?,
        };
        let children = entries
            .iter()
            .filter(|entry| entry.href_path != folder_path)
            .count();
        Ok(children > 0)
    }

    /// Return the WebDAV ETag of a folder root, used to gate a periodic
    /// reconciliation (issue #189).
    ///
    /// A single `PROPFIND` with `Depth: 0` asking for `<getetag/>` returns the
    /// folder's own ETag cheaply (mirrors the official client's `RequestEtagJob`).
    /// The app compares this against the last value it recorded: when it is
    /// unchanged, the folder's remote tree has not changed, so the full
    /// reconciliation can be skipped. Returned `trimmed`; an
    /// absent/empty `<getetag>` yields `Ok(None)`. Transport/auth errors keep
    /// their [`ApiError`] so the caller can decide (e.g. treat an unreachable
    /// server as "changed" to avoid skipping a real change).
    pub fn root_etag(
        &self,
        server: &str,
        username: &str,
        password: &str,
        remote_path: &str,
    ) -> Result<Option<String>, ApiError> {
        let base = self.dav_base(server, username, password);
        let folder = format!(
            "{base}{}/",
            percent_encode_path(remote_path.trim_end_matches('/'))
        );
        let authorization = basic_authorization(username, password);
        let headers = [
            ("Depth", "0"),
            ("Content-Type", "application/xml; charset=utf-8"),
            ("Authorization", authorization.as_str()),
        ];
        let response =
            self.http
                .request("PROPFIND", &folder, &headers, Some(PROPFIND_ETAG_BODY))?;
        map_status(response.status)?;
        Ok(parse_root_etag(&response.body))
    }

    /// Whether one path inside a synced folder still exists on the server
    /// (issue #294).
    ///
    /// The deletion review lists local paths that the remote listing no
    /// longer has. A `Depth: 0` PROPFIND per path separates "still there"
    /// from "already gone", which is what the dialog needs before naming the
    /// outcome of each row. `404` means gone. Auth failures keep their
    /// [`ApiError`] so the caller can stop the whole check instead of
    /// painting every row as gone.
    pub fn path_exists(
        &self,
        server: &str,
        username: &str,
        password: &str,
        remote_path: &str,
        rel_path: &str,
    ) -> Result<bool, ApiError> {
        let url = join_dav_path(
            &self.dav_base(server, username, password),
            remote_path,
            rel_path,
        );
        self.dav_path_exists(&url, username, password)
    }

    /// Same probe for an OpenCloud space. `remote_path` is the optional
    /// subfolder the engine maps inside the space (as in
    /// [`Self::probe_opencloud_space`]). An empty `space_id` is rejected with
    /// a `400`-style error: there is nothing to probe.
    pub fn opencloud_path_exists(
        &self,
        server: &str,
        username: &str,
        token: &str,
        space_id: &str,
        remote_path: &str,
        rel_path: &str,
    ) -> Result<bool, ApiError> {
        if space_id.trim_matches('/').is_empty() {
            return Err(ApiError::Http { status: 400 });
        }
        let url = join_dav_path(&opencloud_dav_root(server, space_id), remote_path, rel_path);
        self.dav_path_exists(&url, username, token)
    }

    /// Shared `Depth: 0` probe behind both `*_path_exists` helpers.
    fn dav_path_exists(&self, url: &str, username: &str, secret: &str) -> Result<bool, ApiError> {
        let authorization = basic_authorization(username, secret);
        let headers = [
            ("Depth", "0"),
            ("Content-Type", "application/xml; charset=utf-8"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self
            .http
            .request("PROPFIND", url, &headers, Some(PROPFIND_ETAG_BODY))?;
        if response.status == 404 {
            return Ok(false);
        }
        map_status(response.status)?;
        Ok(true)
    }

    /// Estimate the total size in bytes of a remote folder (issue #36).
    ///
    /// A single `PROPFIND` with `Depth: infinity` asks the server to walk
    /// the whole tree, and every `<d:getcontentlength>` of a file response
    /// is summed. Servers that refuse infinite depth (a common hardening on
    /// large instances) answer 400/403/507; that maps to `Ok(None)` — the
    /// size is simply unknown and the confirmation is skipped. 401 stays
    /// [`ApiError::AuthRejected`].
    pub fn remote_size(
        &self,
        server: &str,
        username: &str,
        password: &str,
        remote_path: &str,
    ) -> Result<Option<u64>, ApiError> {
        let base = self.dav_base(server, username, password);
        let folder = format!(
            "{base}{}/",
            percent_encode_path(remote_path.trim_end_matches('/'))
        );
        let authorization = basic_authorization(username, password);
        let headers = [
            ("Depth", "infinity"),
            ("Content-Type", "application/xml; charset=utf-8"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self
            .http
            .request("PROPFIND", &folder, &headers, Some(PROPFIND_BODY))?;
        match response.status {
            207 => {}
            401 => return Err(ApiError::AuthRejected),
            // The server refuses the full-tree walk: size unknown.
            400 | 403 | 507 => return Ok(None),
            status => return Err(ApiError::Http { status }),
        }
        let entries = parse_multistatus(&response.body)?;
        let total: u64 = entries
            .iter()
            .filter(|entry| !entry.is_collection)
            .filter_map(|entry| entry.content_length)
            .fold(0, u64::saturating_add);
        Ok(Some(total))
    }

    /// Estimate the size in bytes of an OpenCloud folder (issue #36).
    ///
    /// For a whole space it is the drive's `quota.used` from the LibreGraph
    /// API; spaces without a quota report `Ok(None)`. A subfolder carries its
    /// own total in `oc:size`.
    pub fn opencloud_space_size(
        &self,
        server: &str,
        username: &str,
        token: &str,
        space_id: &str,
        remote_path: &str,
    ) -> Result<Option<u64>, ApiError> {
        let space = space_id.trim().trim_matches('/');
        if space.is_empty() {
            return Ok(None);
        }
        if !remote_path.trim_matches('/').is_empty() {
            let url = join_dav_path(&opencloud_dav_root(server, space), remote_path, "");
            return self.dav_folder_size(&url, username, token);
        }
        let url = format!("{}/graph/v1.0/drives/{space}", server.trim_end_matches('/'));
        let authorization = basic_authorization(username, token);
        let headers = [("Authorization", authorization.as_str())];
        let response = self.http.request("GET", &url, &headers, None)?;
        map_status(response.status)?;
        let payload: serde_json::Value =
            serde_json::from_slice(&response.body).map_err(|_| ApiError::InvalidResponse)?;
        Ok(quota_values(&payload).0)
    }

    /// The `oc:size` a server reports for one folder.
    fn dav_folder_size(
        &self,
        url: &str,
        username: &str,
        secret: &str,
    ) -> Result<Option<u64>, ApiError> {
        let authorization = basic_authorization(username, secret);
        let headers = [
            ("Depth", "0"),
            ("Content-Type", "application/xml; charset=utf-8"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self
            .http
            .request("PROPFIND", url, &headers, Some(PROPFIND_SIZE_BODY))?;
        map_status(response.status)?;
        let text = std::str::from_utf8(&response.body).map_err(|_| ApiError::InvalidResponse)?;
        let doc = parse_xml(text).map_err(|_| ApiError::InvalidResponse)?;
        Ok(doc
            .descendants()
            .find(|node| node.has_tag_name((OC_NS, "size")))
            .and_then(|node| node.text())
            .and_then(|text| text.trim().parse().ok()))
    }

    /// List the top-level folders that already exist for the account.
    ///
    /// Files and special collections (hidden, trash, versions) are excluded; a
    /// root without subfolders yields an empty list. Paths are normalized
    /// (`/Documents`, `/Photos`) and sorted.
    pub fn list_remote_folders(
        &self,
        server: &str,
        username: &str,
        password: &str,
    ) -> Result<Vec<String>, ApiError> {
        let base = self.dav_base(server, username, password);
        let url = format!("{base}/");
        let root_path = href_path_of(&url).to_owned();
        let entries = self.propfind(&url, username, password)?;
        folder_paths(&entries, &root_path)
    }

    /// List the top-level folders of one OpenCloud space: the account's own
    /// personal space, a project space or a received share (issue #327).
    ///
    /// Each space is its own WebDAV root (`/remote.php/dav/spaces/<id>/`), so
    /// the Nextcloud `files/<user>` tree is never used here. The
    /// [`OpenCloudSpace`] listing carries the id.
    pub fn list_opencloud_space_folders(
        &self,
        server: &str,
        username: &str,
        token: &str,
        space_id: &str,
    ) -> Result<Vec<String>, ApiError> {
        let space = space_id.trim().trim_matches('/');
        if space.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}/", opencloud_dav_root(server, space));
        let root_path = href_path_of(&url).to_owned();
        let entries = self.propfind(&url, username, token)?;
        folder_paths(&entries, &root_path)
    }

    /// Validate OpenCloud credentials (username + app token) against the
    /// LibreGraph API every OpenCloud server exposes.
    ///
    /// `GET /graph/v1.0/me` with `Basic user:app-token` returns the
    /// authenticated user (verified against a real OpenCloud deployment;
    /// the WebDAV spaces root answers 405 to PROPFIND there, so it is not a
    /// usable validation probe). Returns the account's display name, or
    /// `Ok(None)` when the payload does not carry one. 401/403 map to
    /// [`ApiError::AuthRejected`].
    pub fn validate_opencloud_credentials(
        &self,
        server: &str,
        username: &str,
        token: &str,
    ) -> Result<Option<String>, ApiError> {
        let url = format!("{}/graph/v1.0/me", server.trim_end_matches('/'));
        let authorization = basic_authorization(username, token);
        let headers = [
            ("Accept", "application/json"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self.http.request("GET", &url, &headers, None)?;
        map_status(response.status)?;
        let payload: serde_json::Value =
            serde_json::from_slice(&response.body).map_err(|_| ApiError::InvalidResponse)?;
        let display_name = payload
            .get("displayName")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        Ok(display_name)
    }

    /// List the spaces the account can synchronize (LibreGraph drives).
    ///
    /// `GET /graph/v1.0/drives` returns every drive visible to the account.
    /// The user's own personal space, project spaces and received shares
    /// (`driveType` `mountpoint`, whose name is the original resource name)
    /// are sync targets. Other users' personal spaces (visible to admins)
    /// and the virtual `shares` aggregate are excluded, so the listing also
    /// fetches `/graph/v1.0/me` to compare owners. Verified against a real
    /// OpenCloud deployment, including a share between two users (issue
    /// #327).
    pub fn list_opencloud_spaces(
        &self,
        server: &str,
        username: &str,
        token: &str,
    ) -> Result<Vec<OpenCloudSpace>, ApiError> {
        let base = server.trim_end_matches('/');
        let authorization = basic_authorization(username, token);
        let headers = [("Authorization", authorization.as_str())];

        let me_url = format!("{base}/graph/v1.0/me");
        let me = self
            .http
            .request("GET", &me_url, &headers, None)
            .and_then(|response| {
                map_status(response.status)?;
                serde_json::from_slice::<serde_json::Value>(&response.body)
                    .map_err(|_| ApiError::InvalidResponse)
            })?;
        let user_id = me.get("id").and_then(serde_json::Value::as_str);

        let drives_url = format!("{base}/graph/v1.0/drives");
        let drives = self
            .http
            .request("GET", &drives_url, &headers, None)
            .and_then(|response| {
                map_status(response.status)?;
                serde_json::from_slice::<serde_json::Value>(&response.body)
                    .map_err(|_| ApiError::InvalidResponse)
            })?;
        let items = drives
            .get("value")
            .and_then(serde_json::Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();

        let mut spaces = Vec::new();
        for item in items {
            let drive_type = item.get("driveType").and_then(serde_json::Value::as_str);
            let owner = item
                .get("owner")
                .and_then(|owner| owner.get("user"))
                .and_then(|user| user.get("id"))
                .and_then(serde_json::Value::as_str);
            let own_personal =
                drive_type == Some("personal") && Some(owner.unwrap_or("")) == user_id;
            let project = drive_type == Some("project");
            // A received share is its own drive whose id addresses the
            // resource through the share jail (`/dav/spaces/<id>/` works).
            let share = drive_type == Some("mountpoint");
            let kind = if own_personal {
                OpenCloudSpaceKind::Personal
            } else if project {
                OpenCloudSpaceKind::Project
            } else if share {
                OpenCloudSpaceKind::Share
            } else {
                continue;
            };
            let id = item
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if id.is_empty() {
                continue;
            }
            let display_name = item
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .filter(|name| !name.is_empty());
            spaces.push(OpenCloudSpace {
                id,
                display_name,
                kind,
            });
        }
        // Personal space first, then projects and shares, each by name, so
        // pickers and the wizard default to the account's own space.
        spaces.sort_by(|a, b| {
            (a.kind, a.display_name.as_deref()).cmp(&(b.kind, b.display_name.as_deref()))
        });
        Ok(spaces)
    }

    /// Probe whether an OpenCloud space, or the folder `remote_path` in it,
    /// holds at least one entry. A folder that does not exist yet has none.
    ///
    /// A Depth-1 PROPFIND on `/remote.php/dav/spaces/<id>/` (verified
    /// against a real OpenCloud deployment; only the root of the spaces
    /// tree rejects PROPFIND). Mirrors [`NextcloudApi::probe_remote`] for
    /// OpenCloud folders.
    pub fn probe_opencloud_space(
        &self,
        server: &str,
        username: &str,
        token: &str,
        space_id: &str,
        remote_path: &str,
    ) -> Result<bool, ApiError> {
        let space = space_id.trim_matches('/');
        if space.is_empty() {
            return Ok(false);
        }
        let url = join_dav_path(&opencloud_dav_root(server, space), remote_path, "");
        let folder_path = comparable_href(href_path_of(&url));
        let entries = match self.spaces_propfind(&url, username, token) {
            Err(ApiError::Http { status: 404 }) if !remote_path.is_empty() => return Ok(false),
            result => result?,
        };
        let children = entries
            .iter()
            .filter(|entry| comparable_href(&entry.href_path) != folder_path)
            .count();
        Ok(children > 0)
    }

    /// Shared Depth-1 PROPFIND used by the OpenCloud space probe.
    fn spaces_propfind(
        &self,
        url: &str,
        username: &str,
        token: &str,
    ) -> Result<Vec<PropfindEntry>, ApiError> {
        let authorization = basic_authorization(username, token);
        let headers = [
            ("Depth", "1"),
            ("Content-Type", "application/xml; charset=utf-8"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self
            .http
            .request("PROPFIND", url, &headers, Some(PROPFIND_BODY))?;
        map_status(response.status)?;
        parse_multistatus(&response.body)
    }

    /// Revoke the app password used for this session.
    ///
    /// Port of `revoke_app_password` (`api.py`): a `DELETE` against
    /// `/ocs/v2.php/core/apppassword` with the account credentials. The server
    /// invalidates the token currently in use, so a removed account can no
    /// longer authenticate. 401/403 map to [`ApiError::AuthRejected`].
    pub fn revoke_app_password(
        &self,
        server: &str,
        username: &str,
        password: &str,
    ) -> Result<(), ApiError> {
        let url = format!(
            "{}/ocs/v2.php/core/apppassword",
            server.trim_end_matches('/')
        );
        let authorization = basic_authorization(username, password);
        let headers = [
            ("Accept", "application/json"),
            ("OCS-APIREQUEST", "true"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self.http.request("DELETE", &url, &headers, None)?;
        map_status(response.status)?;
        Ok(())
    }

    /// List the account's server notifications (issue #31).
    ///
    /// `GET /ocs/v2.php/apps/notifications/api/v1/notifications?format=json`
    /// with the OCS headers. A 204 (no app uses notifications) is an empty
    /// list, not an error; `subject`/`message` are the parsed strings.
    pub fn notifications(
        &self,
        server: &str,
        username: &str,
        password: &str,
    ) -> Result<Vec<ServerNotification>, ApiError> {
        let url = format!(
            "{}/ocs/v2.php/apps/notifications/api/v1/notifications?format=json",
            server.trim_end_matches('/')
        );
        let authorization = basic_authorization(username, password);
        let headers = [
            ("Accept", "application/json"),
            ("OCS-APIREQUEST", "true"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self.http.request("GET", &url, &headers, None)?;
        if response.status == 204 {
            return Ok(Vec::new());
        }
        map_status(response.status)?;
        let payload: serde_json::Value =
            serde_json::from_slice(&response.body).map_err(|_| ApiError::InvalidResponse)?;
        let items = payload
            .get("ocs")
            .and_then(|ocs| ocs.get("data"))
            .and_then(|data| data.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut notifications = Vec::with_capacity(items.len());
        for item in items {
            let message = item
                .get("message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .filter(|message| !message.is_empty());
            notifications.push(ServerNotification {
                notification_id: item
                    .get("notification_id")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                app: item
                    .get("app")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                subject: item
                    .get("subject")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                message,
            });
        }
        Ok(notifications)
    }

    /// List the user's server-side trashbin (issue #38).
    ///
    /// `PROPFIND /remote.php/dav/trashbin/{user}/trash` with the Nextcloud
    /// trash properties (verified against the WebDAV trashbin developer
    /// documentation). OpenCloud has no documented trashbin endpoint, so
    /// this is only offered for Nextcloud accounts.
    pub fn list_trash(
        &self,
        server: &str,
        username: &str,
        password: &str,
    ) -> Result<Vec<TrashItem>, ApiError> {
        let url = format!(
            "{}/remote.php/dav/trashbin/{}/trash",
            server.trim_end_matches('/'),
            self.user_segment(server, username, password)
        );
        let authorization = basic_authorization(username, password);
        let headers = [
            ("Depth", "1"),
            ("Content-Type", "application/xml; charset=utf-8"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self
            .http
            .request("PROPFIND", &url, &headers, Some(TRASH_PROPFIND_BODY))?;
        map_status(response.status)?;
        let trash_path = comparable_href(href_path_of(&url));
        let text = std::str::from_utf8(&response.body).map_err(|_| ApiError::InvalidResponse)?;
        let doc = parse_xml(text).map_err(|_| ApiError::InvalidResponse)?;
        if !doc.root_element().has_tag_name((DAV_NS, "multistatus")) {
            return Err(ApiError::InvalidResponse);
        }
        let mut items = Vec::new();
        let mut listed_itself = false;
        for response in doc
            .descendants()
            .filter(|node| node.has_tag_name((DAV_NS, "response")))
        {
            let href = response
                .descendants()
                .find(|node| node.has_tag_name((DAV_NS, "href")))
                .and_then(|node| node.text())
                .unwrap_or("");
            if comparable_href(href_path_of(href)) == trash_path {
                listed_itself = true;
                continue;
            }
            let Some(trash_name) = trash_item_name(href, &url) else {
                eprintln!("nextsync: ignoring a server trash entry outside the trash: {href:?}");
                continue;
            };
            let prop = find_prop(response);
            let is_collection = prop
                .and_then(|prop| {
                    prop.descendants()
                        .find(|node| node.has_tag_name((DAV_NS, "resourcetype")))
                })
                .map(|resource_type| {
                    resource_type
                        .descendants()
                        .any(|node| node.has_tag_name((DAV_NS, "collection")))
                })
                .unwrap_or(false);
            let property = |name: &str| {
                prop.and_then(|prop| {
                    prop.descendants()
                        .find(|node| node.has_tag_name((NC_NS, name)))
                })
                .and_then(|node| node.text())
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned)
            };
            let filename = property("trashbin-filename").unwrap_or_else(|| trash_name.clone());
            let deletion_time =
                property("trashbin-deletion-time").and_then(|text| text.trim().parse::<i64>().ok());
            items.push(TrashItem {
                filename,
                trash_name,
                // As sent: a name may begin or end with a space.
                original_location: property("trashbin-original-location"),
                deletion_time,
                is_collection,
            });
        }
        // A Depth-1 listing holds the trash itself: without it this is not the
        // trash, and an empty list would pass for "nothing left in it".
        if !listed_itself {
            return Err(ApiError::InvalidResponse);
        }
        items.sort_by_key(|item| std::cmp::Reverse(item.deletion_time));
        Ok(items)
    }

    /// Restore one trashbin item to its original location (issue #38).
    ///
    /// A `MOVE` of `trashbin/{user}/trash/{name}` to
    /// `trashbin/{user}/restore/{name}`, as the Nextcloud web page does: the
    /// server picks the place itself, but the `restore` collection cannot be
    /// the destination. A 403 is the server refusing this restore, not
    /// rejected credentials.
    pub fn restore_trash_item(
        &self,
        server: &str,
        username: &str,
        password: &str,
        item: &TrashItem,
    ) -> Result<(), ApiError> {
        let base = server.trim_end_matches('/');
        let encoded = percent_encode_path(&item.trash_name);
        let user = self.user_segment(server, username, password);
        let url = format!("{base}/remote.php/dav/trashbin/{user}/trash/{encoded}");
        let destination = format!("{base}/remote.php/dav/trashbin/{user}/restore/{encoded}");
        let authorization = basic_authorization(username, password);
        let headers = [
            ("Destination", destination.as_str()),
            ("Authorization", authorization.as_str()),
        ];
        let response = self.http.request("MOVE", &url, &headers, None)?;
        match response.status {
            201 | 204 => Ok(()),
            401 => Err(ApiError::AuthRejected),
            status => Err(ApiError::Http { status }),
        }
    }

    /// Fetch the account's avatar image bytes (issue #50).
    ///
    /// Nextcloud serves `GET /avatar/{user}/64` (200 = image bytes; 404 or
    /// a redirect mean the account has no avatar) and OpenCloud exposes the
    /// LibreGraph user photo at `GET /graph/v1.0/me/photo/$value` (200 =
    /// image bytes, 404 = none). 401/403 map to
    /// [`ApiError::AuthRejected`]; any other status is an error. Note that
    /// the production agent follows redirects by default, so a redirecting
    /// avatar URL is judged by its final response.
    pub fn fetch_avatar(
        &self,
        provider: crate::nextcloud::provider::Provider,
        server: &str,
        username: &str,
        password: &str,
    ) -> Result<Option<Vec<u8>>, ApiError> {
        let base = server.trim_end_matches('/');
        let url = match provider {
            crate::nextcloud::provider::Provider::Nextcloud => {
                let user = self.user_segment(server, username, password);
                format!("{base}/avatar/{user}/64")
            }
            crate::nextcloud::provider::Provider::OpenCloud => {
                format!("{base}/graph/v1.0/me/photo/$value")
            }
        };
        let authorization = basic_authorization(username, password);
        let headers = [("Authorization", authorization.as_str())];
        let response = self.http.request("GET", &url, &headers, None)?;
        // Nextcloud answers 404 with the generated placeholder avatar in the
        // body when the user never uploaded one, so trust image bytes over
        // the status code (verified against a real server).
        if (response.status == 200 || response.status == 404)
            && Self::has_image_magic(&response.body)
        {
            return Ok(Some(response.body));
        }
        match response.status {
            200 | 404 | 301..=308 => Ok(None),
            401 | 403 => Err(ApiError::AuthRejected),
            status => Err(ApiError::Http { status }),
        }
    }

    /// Whether the payload starts with a known image signature (PNG, JPEG,
    /// GIF or WebP). Avatar endpoints answer errors with JSON/text bodies,
    /// which must not be painted as images.
    fn has_image_magic(body: &[u8]) -> bool {
        body.starts_with(&[0x89, b'P', b'N', b'G'])
            || body.starts_with(&[0xFF, 0xD8, 0xFF])
            || body.starts_with(b"GIF8")
            || (body.len() >= 12 && body.starts_with(b"RIFF") && &body[8..12] == b"WEBP")
    }

    /// The user as it goes in a Nextcloud path: the id the server reports for
    /// this login, encoded (issue #380).
    fn user_segment(&self, server: &str, username: &str, password: &str) -> String {
        native_engine::user_id::path_segment(server, username, || {
            let url = format!(
                "{}{}",
                server.trim_end_matches('/'),
                native_engine::user_id::ENDPOINT
            );
            let authorization = basic_authorization(username, password);
            let headers = [
                ("Accept", "application/json"),
                ("OCS-APIREQUEST", "true"),
                ("Authorization", authorization.as_str()),
            ];
            let response = self.http.request("GET", &url, &headers, None).ok()?;
            (response.status == 200).then_some(response.body)
        })
    }

    /// Base URL of the per-user WebDAV root.
    fn dav_base(&self, server: &str, username: &str, password: &str) -> String {
        format!(
            "{}/remote.php/dav/files/{}",
            server.trim_end_matches('/'),
            self.user_segment(server, username, password)
        )
    }

    /// Run a Depth-1 PROPFIND and parse the multistatus response.
    fn propfind(
        &self,
        url: &str,
        username: &str,
        password: &str,
    ) -> Result<Vec<PropfindEntry>, ApiError> {
        let authorization = basic_authorization(username, password);
        let headers = [
            ("Depth", "1"),
            ("Content-Type", "application/xml; charset=utf-8"),
            ("Authorization", authorization.as_str()),
        ];
        let response = self
            .http
            .request("PROPFIND", url, &headers, Some(PROPFIND_BODY))?;
        map_status(response.status)?;
        parse_multistatus(&response.body)
    }
}

impl Default for NextcloudApi {
    fn default() -> Self {
        Self::new()
    }
}

/// Percent-encode a path segment (unreserved characters stay literal).
fn percent_encode_path(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// Percent-decode a path segment: `%XX` escapes (and bare `+`, never used
/// for spaces in paths) back to their bytes. WebDAV hrefs arrive encoded,
/// so folder names must be decoded before display or storage (issue #88);
/// the engine re-encodes when it builds URLs, keeping a single encoding
/// end-to-end.
fn percent_decode_path(value: &str) -> String {
    native_engine::http::percent_decode(value)
}

/// An href reduced to a form that can be compared with another href.
///
/// WebDAV servers echo the href of the requested collection unescaped even
/// when the request URL escaped it: an OpenCloud space id arrives as
/// `...$...!...` while the request carried `%24`/`%21`, and a Nextcloud login
/// with `@` produces `%40` in the URL but `@` in the response. Comparing the
/// raw strings then fails, the root is taken for a child and the listing
/// reports a folder named after the space id (issue #329). Decoding both
/// sides and dropping the trailing slash compares what the server meant.
fn comparable_href(path: &str) -> String {
    percent_decode_path(path.trim_end_matches('/'))
}

/// The decoded name of the item a trash listing `href` points to, only when it
/// sits directly in the collection at `trash_url`: same host if the href names
/// one, and a single path segment that cannot climb out. It becomes the source
/// of a `MOVE`.
fn trash_item_name(href: &str, trash_url: &str) -> Option<String> {
    let authority = |value: &str| {
        let (_, rest) = value.split_once("://")?;
        let authority = rest.split('/').next()?.to_ascii_lowercase();
        Some(
            authority
                .trim_end_matches(":443")
                .trim_end_matches(":80")
                .to_owned(),
        )
    };
    if authority(href).is_some_and(|host| Some(host) != authority(trash_url)) {
        return None;
    }
    child_name(href_path_of(href), href_path_of(trash_url))
}

/// The decoded name of the item at `path`, only when it sits directly in the
/// collection at `root_path` and its name is one segment that cannot climb out.
fn child_name(path: &str, root_path: &str) -> Option<String> {
    let (parent, name) = path.rsplit_once('/')?;
    if comparable_href(parent) != comparable_href(root_path) {
        return None;
    }
    let name = percent_decode_path(name);
    (!matches!(name.as_str(), "" | "." | "..") && !name.contains('/')).then_some(name)
}

/// Top-level folder paths of a Depth-1 listing of one WebDAV root.
///
/// Files and special collections (hidden, trash, versions) are excluded; a
/// root without subfolders yields an empty list. Paths are normalized
/// (`/Documents`, `/Photos`) and sorted. A listing with entries outside the
/// root and none inside it (a proxy rewriting the `href`s, say) was not
/// understood: that is an error, not an account without folders.
fn folder_paths(entries: &[PropfindEntry], root_path: &str) -> Result<Vec<String>, ApiError> {
    let root = comparable_href(root_path);
    let mut folders = Vec::new();
    let (mut inside, mut outside) = (false, false);
    for entry in entries {
        if comparable_href(&entry.href_path) == root {
            continue;
        }
        // WebDAV hrefs arrive percent-encoded; the name comes out decoded so
        // pickers show and store the real one (issue #88).
        let Some(name) = child_name(&entry.href_path, root_path) else {
            outside = true;
            eprintln!(
                "nextsync: ignoring a listed entry outside the listed root: {:?}",
                entry.href_path
            );
            continue;
        };
        inside = true;
        if !entry.is_collection {
            continue;
        }
        // Filter only the folder name: the rest of the path includes the
        // username and the fixed dav root, whose substrings must not hide
        // every folder (issue #128).
        if name.starts_with('.')
            || name.contains("trashbin")
            || name.contains("trash")
            || name.contains("versions")
        {
            continue;
        }
        folders.push(format!("/{name}"));
    }
    if outside && !inside {
        return Err(ApiError::InvalidResponse);
    }
    folders.sort();
    Ok(folders)
}

/// Root of the WebDAV tree of one OpenCloud space.
fn opencloud_dav_root(server: &str, space_id: &str) -> String {
    format!(
        "{}/remote.php/dav/spaces/{}",
        server.trim_end_matches('/'),
        percent_encode_path(space_id.trim_matches('/'))
    )
}

/// URL of one relative path inside a synced folder: the account (or space)
/// root, the configured folder path and the relative path, each encoded once.
fn join_dav_path(root: &str, remote_path: &str, rel_path: &str) -> String {
    let folder = percent_encode_path(remote_path.trim_end_matches('/'));
    let relative = percent_encode_path(rel_path.trim_start_matches('/'));
    format!("{root}{folder}/{relative}")
}

/// `Basic base64(user:pass)` header value (same as the Python
/// `basic_authorization`).
fn basic_authorization(username: &str, password: &str) -> String {
    let encoded = BASE64.encode(format!("{username}:{password}").as_bytes());
    format!("Basic {encoded}")
}

/// Map a status code to an error, replicating the Python `done` mapping.
fn map_status(status: u16) -> Result<(), ApiError> {
    if status == 401 || status == 403 {
        return Err(ApiError::AuthRejected);
    }
    if !(200..300).contains(&status) {
        return Err(ApiError::Http { status });
    }
    Ok(())
}

/// `urlsplit(value).path` with the trailing slash stripped (Python semantics).
///
/// Drops the scheme and authority when the href is an absolute URL, keeping
/// only the path component (e.g. `/remote.php/dav/files/alice/Documents`).
fn href_path_of(value: &str) -> &str {
    let without_scheme = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .unwrap_or(value);
    let path = match without_scheme.find('/') {
        Some(index) => &without_scheme[index..],
        None => "",
    };
    path.trim_end_matches('/')
}

/// Parse the `<getetag>` of a root PROPFIND (issue #189).
///
/// Takes the first `<d:getetag>` in the response and returns its trimmed text.
/// An absent or empty value yields `None` (the folder reports no ETag).
fn parse_root_etag(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    let doc = parse_xml(text).ok()?;
    doc.descendants()
        .find(|node| node.has_tag_name((DAV_NS, "getetag")))
        .and_then(|node| node.text())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

/// Parse a PROPFIND multistatus body into normalized entries.
fn parse_multistatus(body: &[u8]) -> Result<Vec<PropfindEntry>, ApiError> {
    let text = std::str::from_utf8(body).map_err(|_| ApiError::InvalidResponse)?;
    let doc = parse_xml(text).map_err(|_| ApiError::InvalidResponse)?;
    // A captive portal or a maintenance page answers 2xx too.
    if !doc.root_element().has_tag_name((DAV_NS, "multistatus")) {
        return Err(ApiError::InvalidResponse);
    }
    let mut entries = Vec::new();
    for response in doc
        .descendants()
        .filter(|node| node.has_tag_name((DAV_NS, "response")))
    {
        let href = response
            .descendants()
            .find(|node| node.has_tag_name((DAV_NS, "href")))
            .and_then(|node| node.text())
            .unwrap_or("");
        let href_path = href_path_of(href).to_owned();
        let prop = find_prop(response);
        let is_collection = prop
            .and_then(|prop| {
                prop.descendants()
                    .find(|node| node.has_tag_name((DAV_NS, "resourcetype")))
            })
            .map(|resource_type| {
                resource_type
                    .descendants()
                    .any(|node| node.has_tag_name((DAV_NS, "collection")))
            })
            .unwrap_or(false);
        let content_length = prop
            .and_then(|prop| {
                prop.descendants()
                    .find(|node| node.has_tag_name((DAV_NS, "getcontentlength")))
            })
            .and_then(|node| node.text())
            .and_then(|text| text.trim().parse::<u64>().ok());
        entries.push(PropfindEntry {
            href_path,
            is_collection,
            content_length,
        });
    }
    Ok(entries)
}

/// Find the `<d:propstat>/<d:prop>` node of a response.
fn find_prop<'a, 'input>(response: Node<'a, 'input>) -> Option<Node<'a, 'input>> {
    response
        .descendants()
        .find(|node| node.has_tag_name((DAV_NS, "propstat")))
        .and_then(|propstat| {
            propstat
                .descendants()
                .find(|node| node.has_tag_name((DAV_NS, "prop")))
        })
}

/// Production HTTP transport backed by ureq 3.2 + rustls with system roots.
pub struct UreqHttpClient {
    agent: ureq::Agent,
}

impl Default for UreqHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl UreqHttpClient {
    /// Build the ureq agent:
    /// - status codes delivered as responses, not errors (the API maps them),
    /// - non-standard methods allowed (WebDAV PROPFIND),
    /// - 30 s global timeout (mirrors the Python),
    /// - system trust store via `rustls-native-certs` (same as the push client),
    /// - explicit `aws-lc-rs` CryptoProvider: ureq is built with
    ///   `rustls-no-provider` so its default `ring` provider never clashes with
    ///   the crate's `aws-lc-rs` (the process must expose exactly one provider).
    pub fn new() -> Self {
        let native = rustls_native_certs::load_native_certs();
        let certs: Vec<ureq::tls::Certificate<'static>> = native
            .certs
            .iter()
            .map(|cert| ureq::tls::Certificate::from_der(cert.as_ref()).to_owned())
            .collect();
        let crypto = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(crypto)
            .root_certs(ureq::tls::RootCerts::new_with_certs(&certs))
            .build();
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .allow_non_standard_methods(true)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .tls_config(tls)
            .build()
            .new_agent();
        Self { agent }
    }
}

/// A request that got no answer. A refused certificate is told apart because
/// the server is reachable and trying again cannot help (issue #404).
fn send_error(error: &ureq::Error) -> ApiError {
    let tls = match error {
        ureq::Error::Rustls(error) => Some(error),
        ureq::Error::Io(error) => error.get_ref().and_then(|inner| inner.downcast_ref()),
        _ => None,
    };
    match tls {
        Some(rustls::Error::InvalidCertificate(_)) => ApiError::Certificate,
        _ => ApiError::Transport,
    }
}

impl HttpClient for UreqHttpClient {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, ApiError> {
        let method =
            ureq::http::Method::from_bytes(method.as_bytes()).map_err(|_| ApiError::Transport)?;
        let listing = method.as_str() == "PROPFIND";
        let mut builder = ureq::http::Request::builder().method(method).uri(url);
        for (key, value) in headers {
            builder = builder.header(*key, *value);
        }
        let mut response = match body {
            Some(bytes) => {
                let request = builder
                    .body(bytes.to_vec())
                    .map_err(|_| ApiError::Transport)?;
                self.agent.run(request)
            }
            None => {
                let request = builder.body(()).map_err(|_| ApiError::Transport)?;
                self.agent.run(request)
            }
        }
        .map_err(|error| send_error(&error))?;
        let status = response.status().as_u16();
        let body = if listing {
            read_listing(response.body_mut())
                .map_err(|_| ApiError::Transport)?
                .ok_or(ApiError::TooLarge)?
        } else {
            response
                .body_mut()
                .read_to_vec()
                .map_err(|_| ApiError::Transport)?
        };
        Ok(HttpResponse { status, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    const EMPTY_PROPFIND: &[u8] = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <d:response>
    <d:href>/remote.php/dav/files/alice/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;

    const ROOT_ETAG_PROPFIND: &[u8] = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <d:response>
    <d:href>/remote.php/dav/files/alice/</d:href>
    <d:propstat>
      <d:prop><d:getetag>&quot;cafebabe-0123456789&quot;</d:getetag></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;

    const POPULATED_PROPFIND: &[u8] = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <d:response>
    <d:href>/remote.php/dav/files/alice/</d:href>
    <d:propstat><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Documents/</d:href>
    <d:propstat><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/report.pdf</d:href>
    <d:propstat><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
</d:multistatus>"#;

    const COLLECTIONS_PROPFIND: &[u8] = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <d:response>
    <d:href>/remote.php/dav/files/alice/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Documents/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Photos/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/M%C3%BAsica%20Albums/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/report.pdf</d:href>
    <d:propstat>
      <d:prop><d:resourcetype></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;

    const SPECIAL_COLLECTIONS_PROPFIND: &[u8] = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <d:response>
    <d:href>/remote.php/dav/files/alice/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/.hidden/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/files_trashbin/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Documents/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;

    const USER_JSON: &[u8] = br#"{"ocs":{"data":{"id":"alice","display-name":"Alice Example"}}}"#;

    // LibreGraph payloads mirroring a real OpenCloud deployment (generic
    // values): /me plus a /drives list with the user's own personal space,
    // another user's personal space, the virtual shares aggregate and a
    // project space.
    const OPENCLOUD_ME_JSON: &[u8] = br#"{"id":"9544a8dc-b70b-41a1-a8bc-676d972d898d","displayName":"nacho","mail":"nacho@example.com","userType":"Member"}"#;

    const OPENCLOUD_DRIVES_JSON: &[u8] = br#"{"value":[
 {"driveType":"personal","id":"7d443b01-21d3-484d-bf73-a2681d670fa1$9bc084a7-9bb4-47d5-84da-dd7857ab189c","name":"nacho","owner":{"user":{"id":"9544a8dc-b70b-41a1-a8bc-676d972d898d"}}},
 {"driveType":"personal","id":"7d443b01-21d3-484d-bf73-a2681d670fa1$72f47f61-c9f1-4114-b059-8b5f6a71757b","name":"Admin","owner":{"user":{"id":"3b9b8ce1-f1e3-4013-864c-eeb821bdd6f1"}}},
 {"driveType":"virtual","id":"a0ca6a90-a365-4782-871e-d44447bbc668$a0ca6a90-a365-4782-871e-d44447bbc668","name":"Shares"},
 {"driveType":"project","id":"bd2c9d0b-4e8f-4c3a-9f6e-2b1a5d8c7e3f$bd2c9d0b-4e8f-4c3a-9f6e-2b1a5d8c7e3f","name":"Team files"}
 ,{"driveType":"mountpoint","id":"a0ca6a90-a365-4782-871e-d44447bbc668$a0ca6a90-a365-4782-871e-d44447bbc668!7d443b01-21d3-484d-bf73-a2681d670fa1:9bc084a7-9bb4-47d5-84da-dd7857ab189c:40ded6ca-eed5-4b28-b1dc-11d05dbbec7e","name":"publico","owner":{"user":{"id":"9544a8dc-b70b-41a1-a8bc-676d972d898d"}}}
]}"#;

    const SPACE_ROOT_PROPFIND: &[u8] = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <d:response>
    <d:href>/remote.php/dav/spaces/1284d238-aa92-42ce-bdc4-426446b3c735/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/spaces/1284d238-aa92-42ce-bdc4-426446b3c735/Documents/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;

    /// A real OpenCloud 8.1 answer: the requested space id was escaped in the
    /// URL (`$` -> `%24`, `!` -> `%21`) and the server echoes the href
    /// unescaped, root included (issue #329).
    const SPACE_ROOT_UNESCAPED_HREF_PROPFIND: &[u8] = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <d:response>
    <d:href>/remote.php/dav/spaces/7d443b01-21d3-484d-bf73-a2681d670fa1$4767cb24-fd94-4a84-b005-269bf1f7887f/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/spaces/7d443b01-21d3-484d-bf73-a2681d670fa1$4767cb24-fd94-4a84-b005-269bf1f7887f/Documentos/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;

    const SPACE_EMPTY_PROPFIND: &[u8] = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <d:response>
    <d:href>/remote.php/dav/spaces/1284d238-aa92-42ce-bdc4-426446b3c735/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;

    /// Deterministic fake transport, mirroring the Python `_FakeHttp`.
    #[derive(Default)]
    struct FakeHttp {
        status: u16,
        body: Vec<u8>,
        requests: Rc<RefCell<Vec<RecordedRequest>>>,
    }

    impl FakeHttp {
        fn new(status: u16, body: &[u8]) -> Self {
            Self {
                status,
                body: body.to_vec(),
                requests: Rc::new(RefCell::new(Vec::new())),
            }
        }
    }

    #[derive(Debug)]
    struct RecordedRequest {
        method: String,
        url: String,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
    }

    impl HttpClient for FakeHttp {
        fn request(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<&[u8]>,
        ) -> Result<HttpResponse, ApiError> {
            self.requests.borrow_mut().push(RecordedRequest {
                method: method.to_owned(),
                url: url.to_owned(),
                headers: headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                body: body.map(<[u8]>::to_vec),
            });
            Ok(HttpResponse {
                status: self.status,
                body: self.body.clone(),
            })
        }
    }

    fn header_value<'a>(request: &'a RecordedRequest, name: &str) -> Option<&'a str> {
        request
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Have the user id of `alice` on `server` already answered, for tests that
    /// look at the requests that come after it.
    fn know_alice(server: &str) {
        native_engine::user_id::path_segment(server, "alice", || Some(USER_JSON.to_vec()));
    }

    // ---- user id in the paths (issue #380) ---------------------------------

    /// Answers the user endpoint with `user` and anything else with `fallback`.
    fn listed(server: &str, status: u16, body: &str) -> [Result<Vec<String>, ApiError>; 2] {
        let api = || NextcloudApi::with_http(Box::new(FakeHttp::new(status, body.as_bytes())));
        [
            api().list_remote_folders(server, "alice", "pw"),
            api().list_opencloud_space_folders(server, "alice", "pw", "one"),
        ]
    }

    #[test]
    fn a_page_answered_with_200_is_not_an_empty_listing() {
        for body in [
            "<html><body>login</body></html>",
            "<!DOCTYPE html><html><body>maintenance</body></html>",
        ] {
            for result in listed("https://portal.example.com", 200, body) {
                assert!(
                    matches!(result, Err(ApiError::InvalidResponse)),
                    "{result:?}"
                );
            }
        }
    }

    #[test]
    fn listing_offers_only_direct_children_of_the_root() {
        let server = "https://hrefs.example.com";
        for (root, result_index) in [
            ("/remote.php/dav/files/alice", 0),
            ("/remote.php/dav/spaces/one", 1),
        ] {
            let responses: String = [
                format!("{root}/"),
                format!("{root}/Docs/"),
                format!("{root}/a/deep/"),
                format!("{root}/%2E%2E/"),
                format!("{root}/a%2Fb/"),
                "/remote.php/dav/files/bob/Secret/".to_string(),
                "/elsewhere/X/".to_string(),
            ]
            .iter()
            .map(|href| {
                format!(
                    "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:resourcetype>\
                     <d:collection/></d:resourcetype></d:prop></d:propstat></d:response>"
                )
            })
            .collect();
            let body = format!("<d:multistatus xmlns:d=\"DAV:\">{responses}</d:multistatus>");
            let [nextcloud, opencloud] = listed(server, 207, &body);
            let result = [nextcloud, opencloud]
                .into_iter()
                .nth(result_index)
                .unwrap();
            assert_eq!(result.unwrap(), ["/Docs"], "{root}");
        }
    }

    struct UserHttp {
        user: HttpResponse,
        fallback: HttpResponse,
        requests: Rc<RefCell<Vec<String>>>,
    }

    impl HttpClient for UserHttp {
        fn request(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            _body: Option<&[u8]>,
        ) -> Result<HttpResponse, ApiError> {
            let mut line = format!("{method} {url}");
            for (_, value) in headers.iter().filter(|(name, _)| *name == "Destination") {
                line.push_str(&format!(" -> {value}"));
            }
            self.requests.borrow_mut().push(line);
            let user = url.contains("/cloud/user");
            Ok(if user { &self.user } else { &self.fallback }.clone())
        }
    }

    /// Every request of the calls that put the user in a path, for a login
    /// whose user endpoint answers `user`.
    fn user_paths(server: &str, login: &str, user: HttpResponse) -> Vec<String> {
        let requests = Rc::new(RefCell::new(Vec::new()));
        let api = NextcloudApi::with_http(Box::new(UserHttp {
            user,
            fallback: HttpResponse {
                status: 404,
                body: Vec::new(),
            },
            requests: requests.clone(),
        }));
        let provider = crate::nextcloud::provider::Provider::Nextcloud;
        let _ = api.list_remote_folders(server, login, "pw");
        let _ = api.probe_remote(server, login, "pw", "/a b");
        let _ = api.root_etag(server, login, "pw", "");
        let _ = api.path_exists(server, login, "pw", "", "f");
        let _ = api.remote_size(server, login, "pw", "");
        let _ = api.ensure_remote_folder(server, login, "pw", "/new");
        let _ = api.list_trash(server, login, "pw");
        let _ = api.restore_trash_item(server, login, "pw", &trash_item("f.d1"));
        let _ = api.fetch_avatar(provider, server, login, "pw");
        let base = format!("{server}/");
        requests
            .take()
            .iter()
            .map(|r| r.replace(&base, ""))
            .collect()
    }

    fn expected_user_paths(user: &str) -> Vec<String> {
        let dav = "remote.php/dav";
        vec![
            format!("PROPFIND {dav}/files/{user}/"),
            format!("PROPFIND {dav}/files/{user}/a%20b/"),
            format!("PROPFIND {dav}/files/{user}/"),
            format!("PROPFIND {dav}/files/{user}/f"),
            format!("PROPFIND {dav}/files/{user}/"),
            format!("MKCOL {dav}/files/{user}/new"),
            format!("PROPFIND {dav}/trashbin/{user}/trash"),
            format!("MOVE {dav}/trashbin/{user}/trash/f.d1 -> {dav}/trashbin/{user}/restore/f.d1"),
            format!("GET avatar/{user}/64"),
        ]
    }

    #[test]
    fn paths_use_the_user_id_of_someone_signed_in_by_email() {
        for (id, encoded) in [
            ("alice", "alice"),
            ("ana lopez", "ana%20lopez"),
            ("a@b+c", "a%40b%2Bc"),
            ("50%41", "50%2541"),
            ("josé", "jos%C3%A9"),
        ] {
            let login = format!("{id}@mail.example.com");
            let user = HttpResponse {
                status: 200,
                body: format!(r#"{{"ocs":{{"data":{{"id":"{id}"}}}}}}"#).into_bytes(),
            };
            let mut requests = user_paths("https://id.example.com", &login, user);
            assert_eq!(
                requests.remove(0),
                "GET ocs/v2.php/cloud/user?format=json",
                "asked for once"
            );
            assert_eq!(requests, expected_user_paths(encoded));
        }
    }

    #[test]
    fn paths_fall_back_to_the_encoded_login_name() {
        let rejected = HttpResponse {
            status: 401,
            body: Vec::new(),
        };
        let mut requests = user_paths("https://id.example.com", "no body/x", rejected);
        requests.retain(|request| !request.contains("/cloud/user"));
        assert_eq!(requests, expected_user_paths("no%20body%2Fx"));
    }

    /// Nextcloud refuses an OCS request without the header.
    #[test]
    fn the_user_id_lookup_is_an_ocs_request() {
        let http = FakeHttp::new(200, USER_JSON);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));

        api.user_segment(
            "https://cloud.example.com/ocs-header",
            "a@example.com",
            "pw",
        );

        let requests = requests.borrow();
        assert!(requests[0].url.ends_with(native_engine::user_id::ENDPOINT));
        assert_eq!(header_value(&requests[0], "OCS-APIREQUEST"), Some("true"));
    }

    #[test]
    fn opencloud_requests_never_ask_for_the_user_id() {
        let http = FakeHttp::new(207, SPACE_ROOT_PROPFIND);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        let server = "https://spaces.example.com";
        let _ = api.probe_opencloud_space(server, "a@b", "pw", "s1", "");
        let _ = api.opencloud_path_exists(server, "a@b", "pw", "s1", "", "f");
        let _ = api.ensure_opencloud_folder(server, "a@b", "pw", "s1", "/new");
        let provider = crate::nextcloud::provider::Provider::OpenCloud;
        let _ = api.fetch_avatar(provider, server, "a@b", "pw");
        assert_eq!(requests.borrow().len(), 4);
        for request in requests.borrow().iter() {
            assert!(!request.url.contains("/cloud/user"), "{}", request.url);
            assert!(!request.url.contains("a%40b"), "{}", request.url);
        }
    }

    // ---- probe_remote -------------------------------------------------------

    /// Fake returning a scripted status per request (MKCOL sequences).
    struct ScriptedHttp {
        statuses: Rc<RefCell<std::collections::VecDeque<u16>>>,
        requests: Rc<RefCell<Vec<RecordedRequest>>>,
    }

    impl ScriptedHttp {
        fn new(statuses: &[u16]) -> Self {
            Self {
                statuses: Rc::new(RefCell::new(statuses.iter().copied().collect())),
                requests: Rc::new(RefCell::new(Vec::new())),
            }
        }
    }

    impl HttpClient for ScriptedHttp {
        fn request(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<&[u8]>,
        ) -> Result<HttpResponse, ApiError> {
            self.requests.borrow_mut().push(RecordedRequest {
                method: method.to_owned(),
                url: url.to_owned(),
                headers: headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                body: body.map(<[u8]>::to_vec),
            });
            let status = self.statuses.borrow_mut().pop_front().unwrap_or(500);
            Ok(HttpResponse {
                status,
                body: Vec::new(),
            })
        }
    }

    #[test]
    fn ensure_remote_folder_noops_on_account_root() {
        let http = ScriptedHttp::new(&[]);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        api.ensure_remote_folder("https://cloud.example.com", "alice", "pw", "")
            .unwrap();
        assert!(requests.borrow().is_empty());
    }

    #[test]
    fn ensure_opencloud_folder_creates_segments_under_the_space() {
        let http = ScriptedHttp::new(&[201, 201]);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        api.ensure_opencloud_folder(
            "https://cloud.example.com",
            "alice",
            "token",
            "7d443b01$9bc084a7",
            "/cloud/sub",
        )
        .unwrap();
        let urls: Vec<String> = requests
            .borrow()
            .iter()
            .map(|request| request.url.clone())
            .collect();
        let base = "https://cloud.example.com/remote.php/dav/spaces/7d443b01$9bc084a7";
        assert_eq!(
            urls,
            vec![format!("{base}/cloud"), format!("{base}/cloud/sub")]
        );
        assert!(requests.borrow().iter().all(|r| r.method == "MKCOL"));
    }

    #[test]
    fn ensure_opencloud_folder_noops_on_space_root_or_missing_space() {
        let http = ScriptedHttp::new(&[]);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        api.ensure_opencloud_folder(
            "https://cloud.example.com",
            "alice",
            "token",
            "7d443b01$9bc084a7",
            "/",
        )
        .unwrap();
        api.ensure_opencloud_folder("https://cloud.example.com", "alice", "token", "", "/cloud")
            .unwrap();
        assert!(requests.borrow().is_empty());
    }

    #[test]
    fn ensure_opencloud_folder_maps_401_to_auth_rejected() {
        let http = ScriptedHttp::new(&[401]);
        let api = NextcloudApi::with_http(Box::new(http));
        assert!(matches!(
            api.ensure_opencloud_folder(
                "https://cloud.example.com",
                "alice",
                "token",
                "7d443b01$9bc084a7",
                "/cloud"
            ),
            Err(ApiError::AuthRejected)
        ));
    }

    #[test]
    fn ensure_remote_folder_creates_each_segment() {
        know_alice("https://cloud.example.com");
        let http = ScriptedHttp::new(&[201, 201]);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        api.ensure_remote_folder("https://cloud.example.com", "alice", "pw", "/a/b")
            .unwrap();
        let urls: Vec<String> = requests
            .borrow()
            .iter()
            .map(|request| request.url.clone())
            .collect();
        let base = "https://cloud.example.com/remote.php/dav/files/alice";
        assert_eq!(urls, vec![format!("{base}/a"), format!("{base}/a/b")]);
        assert!(requests.borrow().iter().all(|r| r.method == "MKCOL"));
    }

    #[test]
    fn ensure_remote_folder_treats_405_as_existing() {
        know_alice("https://cloud.example.com");
        let http = ScriptedHttp::new(&[405]);
        let api = NextcloudApi::with_http(Box::new(http));
        api.ensure_remote_folder("https://cloud.example.com", "alice", "pw", "/docs")
            .unwrap();
    }

    #[test]
    fn ensure_remote_folder_maps_401_to_auth_rejected() {
        know_alice("https://cloud.example.com");
        let http = ScriptedHttp::new(&[401]);
        let api = NextcloudApi::with_http(Box::new(http));
        assert!(matches!(
            api.ensure_remote_folder("https://cloud.example.com", "alice", "pw", "/docs"),
            Err(ApiError::AuthRejected)
        ));
    }

    #[test]
    fn ensure_remote_folder_surfaces_unexpected_status() {
        let http = ScriptedHttp::new(&[500]);
        let api = NextcloudApi::with_http(Box::new(http));
        assert!(matches!(
            api.ensure_remote_folder("https://cloud.example.com", "alice", "pw", "/docs"),
            Err(ApiError::Http { status: 500 })
        ));
    }

    #[test]
    fn probe_empty_folder_returns_false() {
        let http = FakeHttp::new(207, EMPTY_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(http));
        assert!(!api
            .probe_remote("https://cloud.example.com", "alice", "secret", "")
            .unwrap());
    }

    #[test]
    fn probe_populated_folder_returns_true() {
        let http = FakeHttp::new(207, POPULATED_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(http));
        assert!(api
            .probe_remote("https://cloud.example.com", "alice", "secret", "")
            .unwrap());
    }

    #[test]
    fn probe_uses_depth_one_with_auth_header() {
        know_alice("https://cloud.example.com");
        let http = FakeHttp::new(207, EMPTY_PROPFIND);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        api.probe_remote("https://cloud.example.com", "alice", "secret", "")
            .unwrap();
        let request = &requests.borrow()[0];
        assert_eq!(request.method, "PROPFIND");
        assert_eq!(header_value(request, "Depth"), Some("1"));
        assert!(header_value(request, "Authorization")
            .unwrap()
            .starts_with("Basic "));
        assert!(request.url.ends_with("/remote.php/dav/files/alice/"));
        assert!(request.body.is_some());
    }

    #[test]
    fn probe_appends_remote_path_to_the_folder() {
        know_alice("https://cloud.example.com");
        let http = FakeHttp::new(207, EMPTY_PROPFIND);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        api.probe_remote("https://cloud.example.com", "alice", "secret", "/Documents")
            .unwrap();
        let request = &requests.borrow()[0];
        assert!(request.url.ends_with("/Documents/"));
    }

    #[test]
    fn root_etag_reads_the_etag_with_depth_zero() {
        know_alice("https://cloud.example.com");
        let http = FakeHttp::new(207, ROOT_ETAG_PROPFIND);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        let etag = api
            .root_etag("https://cloud.example.com", "alice", "secret", "/")
            .unwrap();
        assert_eq!(etag.as_deref(), Some("\"cafebabe-0123456789\""));
        let request = &requests.borrow()[0];
        assert_eq!(request.method, "PROPFIND");
        assert_eq!(header_value(request, "Depth"), Some("0"));
        assert!(request.body.is_some());
    }

    #[test]
    fn root_etag_absent_body_yields_none() {
        let http = FakeHttp::new(207, EMPTY_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.root_etag("https://cloud.example.com", "alice", "secret", "/")
                .unwrap(),
            None
        );
    }

    // ---- path_exists (issue #294) -------------------------------------------

    #[test]
    fn path_exists_true_on_multistatus() {
        know_alice("https://cloud.example.com");
        let http = FakeHttp::new(207, ROOT_ETAG_PROPFIND);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        let exists = api
            .path_exists(
                "https://cloud.example.com",
                "alice",
                "secret",
                "/Documents",
                "SDK/bin tool",
            )
            .unwrap();
        assert!(exists);
        let request = &requests.borrow()[0];
        assert_eq!(request.method, "PROPFIND");
        assert_eq!(
            request.url,
            "https://cloud.example.com/remote.php/dav/files/alice/Documents/SDK/bin%20tool"
        );
        assert_eq!(header_value(request, "Depth"), Some("0"));
    }

    #[test]
    fn path_exists_false_on_404() {
        let http = FakeHttp::new(404, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert!(!api
            .path_exists(
                "https://cloud.example.com",
                "alice",
                "secret",
                "",
                "gone.txt"
            )
            .unwrap());
    }

    #[test]
    fn path_exists_maps_auth_rejection() {
        let http = FakeHttp::new(401, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.path_exists(
                "https://cloud.example.com",
                "alice",
                "secret",
                "/Documents",
                "a.txt"
            ),
            Err(ApiError::AuthRejected)
        );
    }

    #[test]
    fn path_exists_keeps_other_http_errors() {
        let http = FakeHttp::new(500, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.path_exists("https://cloud.example.com", "alice", "secret", "", "a.txt"),
            Err(ApiError::Http { status: 500 })
        );
    }

    #[test]
    fn opencloud_path_exists_uses_the_space_root() {
        let http = FakeHttp::new(207, ROOT_ETAG_PROPFIND);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        assert!(api
            .opencloud_path_exists(
                "https://cloud.example.com/",
                "alice",
                "token",
                "1284d238-aa92-42ce-bdc4-426446b3c735",
                "/Projects",
                "notes.txt",
            )
            .unwrap());
        let request = &requests.borrow()[0];
        assert_eq!(
            request.url,
            "https://cloud.example.com/remote.php/dav/spaces/1284d238-aa92-42ce-bdc4-426446b3c735/Projects/notes.txt"
        );
        assert_eq!(header_value(request, "Depth"), Some("0"));
    }

    #[test]
    fn opencloud_path_exists_rejects_empty_space() {
        let http = FakeHttp::new(207, ROOT_ETAG_PROPFIND);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.opencloud_path_exists("https://cloud.example.com", "alice", "token", "/", "", "a"),
            Err(ApiError::Http { status: 400 })
        );
        assert!(requests.borrow().is_empty());
    }

    #[test]
    fn parse_root_etag_returns_trimmed_text() {
        let body = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:">
  <d:response><d:propstat><d:prop><d:getetag>  &quot;abc&quot;  </d:getetag></d:prop></d:propstat></d:response>
</d:multistatus>"#;
        assert_eq!(parse_root_etag(body).as_deref(), Some("\"abc\""));
        assert_eq!(parse_root_etag(br#"<xx/>"#), None);
    }

    #[test]
    fn probe_http_error_surfaces() {
        let http = FakeHttp::new(500, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.probe_remote("https://cloud.example.com", "alice", "secret", ""),
            Err(ApiError::Http { status: 500 })
        );
    }

    #[test]
    fn probe_auth_rejection_surfaces() {
        let http = FakeHttp::new(401, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.probe_remote("https://cloud.example.com", "alice", "secret", ""),
            Err(ApiError::AuthRejected)
        );
    }

    // ---- remote_size / opencloud_space_size (issue #36) ----------------------

    /// A full-tree multistatus: files carry `getcontentlength`, folders and
    /// entries without a length are skipped by the sum.
    const SIZES_PROPFIND: &[u8] = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:nc="http://nextcloud.org/ns">
  <d:response>
    <d:href>/remote.php/dav/files/alice/Docs/</d:href>
    <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Docs/a.bin</d:href>
    <d:propstat><d:prop><d:resourcetype/><d:getcontentlength>1000</d:getcontentlength></d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Docs/sub/</d:href>
    <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Docs/sub/b.bin</d:href>
    <d:propstat><d:prop><d:resourcetype/><d:getcontentlength>2000</d:getcontentlength></d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/files/alice/Docs/sizeless.bin</d:href>
    <d:propstat><d:prop><d:resourcetype/></d:prop></d:propstat>
  </d:response>
</d:multistatus>"#;

    #[test]
    fn remote_size_sums_file_lengths_with_depth_infinity() {
        know_alice("https://cloud.example.com");
        let http = FakeHttp::new(207, SIZES_PROPFIND);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.remote_size("https://cloud.example.com", "alice", "secret", "/Docs")
                .unwrap(),
            Some(3000)
        );
        let request = &requests.borrow()[0];
        assert_eq!(request.method, "PROPFIND");
        assert_eq!(header_value(request, "Depth"), Some("infinity"));
        let body = request.body.as_deref().unwrap_or_default();
        let body = String::from_utf8_lossy(body);
        assert!(body.contains("getcontentlength"));
    }

    #[test]
    fn remote_size_depth_refusal_means_unknown() {
        for status in [400u16, 403, 507] {
            let http = FakeHttp::new(status, b"");
            let api = NextcloudApi::with_http(Box::new(http));
            assert_eq!(
                api.remote_size("https://cloud.example.com", "alice", "secret", "/Docs"),
                Ok(None),
                "status {status} should mean unknown size"
            );
        }
    }

    #[test]
    fn remote_size_keeps_auth_rejection() {
        let http = FakeHttp::new(401, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.remote_size("https://cloud.example.com", "alice", "secret", "/Docs"),
            Err(ApiError::AuthRejected)
        );
    }

    #[test]
    fn opencloud_space_size_reads_the_drive_quota() {
        let body = br#"{"id":"space$root","driveType":"personal","quota":{"used":123456789,"total":1000000000}}"#;
        let http = FakeHttp::new(200, body);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.opencloud_space_size(
                "https://cloud.example.com",
                "alice",
                "token",
                "space$root",
                ""
            )
            .unwrap(),
            Some(123456789)
        );
        assert!(requests.borrow()[0]
            .url
            .ends_with("/graph/v1.0/drives/space$root"));
    }

    #[test]
    fn opencloud_subfolder_size_is_its_own() {
        let body = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:response>
<d:href>/remote.php/dav/spaces/space$root/My%20docs/</d:href>
<d:propstat><d:prop><oc:size>4096</oc:size></d:prop></d:propstat>
</d:response></d:multistatus>"#;
        let http = FakeHttp::new(207, body);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        let server = "https://cloud.example.com";
        assert_eq!(
            api.opencloud_space_size(server, "alice", "token", "space$root", "/My docs"),
            Ok(Some(4096))
        );
        // The server echoes the folder itself: that is not a child.
        assert_eq!(
            api.probe_opencloud_space(server, "alice", "token", "space$root", "/My docs"),
            Ok(false)
        );
        for request in requests.borrow().iter() {
            assert!(request
                .url
                .ends_with("/remote.php/dav/spaces/space%24root/My%20docs/"));
        }
    }

    #[test]
    fn opencloud_space_size_without_quota_is_unknown() {
        let http = FakeHttp::new(200, br#"{"id":"space$root"}"#);
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.opencloud_space_size(
                "https://cloud.example.com",
                "alice",
                "token",
                "space$root",
                ""
            ),
            Ok(None)
        );
    }

    // ---- server trash (issue #38) --------------------------------------------

    /// A trashbin that answers like the Nextcloud server: hrefs carry the
    /// trash name (`.d<timestamp>` suffix) while `trashbin-filename` is the
    /// original name, a `MOVE` needs an existing trash name as source, and the
    /// `restore` collection itself cannot be replaced as a destination.
    struct TrashServer {
        /// (trash name as in the href, original name).
        items: Rc<RefCell<Vec<(String, String)>>>,
    }

    impl HttpClient for TrashServer {
        fn request(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            _body: Option<&[u8]>,
        ) -> Result<HttpResponse, ApiError> {
            let root = "https://trash.example.com/remote.php/dav/trashbin/alice";
            let answer = |status, body: String| {
                Ok(HttpResponse {
                    status,
                    body: body.into_bytes(),
                })
            };
            if url.contains("/cloud/user") {
                return answer(200, r#"{"ocs":{"data":{"id":"alice"}}}"#.to_string());
            }
            if method == "PROPFIND" {
                let mut body = String::from(
                    r#"<d:multistatus xmlns:d="DAV:" xmlns:nc="http://nextcloud.org/ns"><d:response><d:href>/remote.php/dav/trashbin/alice/trash/</d:href></d:response>"#,
                );
                for (href_name, original) in self.items.borrow().iter() {
                    body.push_str(&format!(
                        "<d:response><d:href>/remote.php/dav/trashbin/alice/trash/{href_name}</d:href><d:propstat><d:prop><nc:trashbin-filename>{original}</nc:trashbin-filename></d:prop></d:propstat></d:response>"
                    ));
                }
                body.push_str("</d:multistatus>");
                return answer(207, body);
            }
            assert_eq!(method, "MOVE");
            let destination = headers
                .iter()
                .find(|(name, _)| *name == "Destination")
                .map(|(_, value)| *value)
                .unwrap_or_default();
            if destination.trim_end_matches('/') == format!("{root}/restore") {
                return answer(403, String::new());
            }
            let Some(target) = destination.strip_prefix(&format!("{root}/restore/")) else {
                return answer(409, String::new());
            };
            let source = url
                .strip_prefix(&format!("{root}/trash/"))
                .map(percent_decode_path);
            let mut items = self.items.borrow_mut();
            let Some(index) = items
                .iter()
                .position(|(name, _)| Some(percent_decode_path(name)) == source)
            else {
                return answer(404, String::new());
            };
            if source != Some(percent_decode_path(target)) {
                return answer(409, String::new());
            }
            items.remove(index);
            answer(201, String::new())
        }
    }

    fn trash_item(trash_name: &str) -> TrashItem {
        TrashItem {
            filename: trash_name.to_string(),
            trash_name: trash_name.to_string(),
            original_location: None,
            deletion_time: None,
            is_collection: false,
        }
    }

    #[test]
    fn restore_trash_item_restores_what_the_listing_returned() {
        // Hrefs as sabre/dav writes them: `()` and `@` stay literal.
        let items = Rc::new(RefCell::new(
            [
                ("report.pdf.d1700000000", "report.pdf"),
                (
                    "a%20b%20%23%201%25%20%3F%20(x)%40%2B.txt.d1700000001",
                    "a b # 1% ? (x)@+.txt",
                ),
                ("jos%C3%A9.d1700000002", "josé"),
            ]
            .map(|(href, name)| (href.to_string(), name.to_string()))
            .to_vec(),
        ));
        let api = NextcloudApi::with_http(Box::new(TrashServer {
            items: items.clone(),
        }));
        let server = "https://trash.example.com";
        let listed = api.list_trash(server, "alice", "pw").unwrap();
        assert_eq!(listed.len(), 3);
        for item in &listed {
            assert_eq!(
                api.restore_trash_item(server, "alice", "pw", item),
                Ok(()),
                "{}",
                item.filename
            );
        }
        assert!(items.borrow().is_empty());
    }

    const TRASH_PROPFIND: &[u8] = br#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:nc="http://nextcloud.org/ns">
  <d:response>
    <d:href>/remote.php/dav/trashbin/alice/trash/</d:href>
    <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/trashbin/alice/trash/report.pdf.d1699999999</d:href>
    <d:propstat><d:prop>
      <d:resourcetype/>
      <nc:trashbin-filename>report.pdf</nc:trashbin-filename>
      <nc:trashbin-original-location>Documents/report.pdf</nc:trashbin-original-location>
      <nc:trashbin-deletion-time>1712345678</nc:trashbin-deletion-time>
    </d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/trashbin/alice/trash/photos.d1699990000</d:href>
    <d:propstat><d:prop>
      <d:resourcetype><d:collection/></d:resourcetype>
      <nc:trashbin-filename>photos</nc:trashbin-filename>
      <nc:trashbin-original-location>Photos</nc:trashbin-original-location>
      <nc:trashbin-deletion-time>1712000000</nc:trashbin-deletion-time>
    </d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/remote.php/dav/trashbin/alice/trash/legacy.d1</d:href>
    <d:propstat><d:prop><d:resourcetype/></d:prop></d:propstat>
  </d:response>
</d:multistatus>"#;

    #[test]
    fn list_trash_parses_names_locations_and_dates() {
        know_alice("https://cloud.example.com");
        let http = FakeHttp::new(207, TRASH_PROPFIND);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        let items = api
            .list_trash("https://cloud.example.com", "alice", "secret")
            .unwrap();
        // Newest first; the trash root itself is skipped.
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].filename, "report.pdf");
        assert_eq!(items[0].trash_name, "report.pdf.d1699999999");
        assert_eq!(
            items[0].original_location.as_deref(),
            Some("Documents/report.pdf")
        );
        assert_eq!(items[0].deletion_time, Some(1712345678));
        assert!(!items[0].is_collection);
        assert!(items[1].is_collection);
        // An entry without the Nextcloud properties falls back to the href
        // name and unknown metadata.
        assert_eq!(items[2].filename, "legacy.d1");
        assert_eq!(items[2].original_location, None);
        assert_eq!(items[2].deletion_time, None);
        let request = &requests.borrow()[0];
        assert!(request
            .url
            .ends_with("/remote.php/dav/trashbin/alice/trash"));
        assert!(
            String::from_utf8_lossy(&request.body.clone().unwrap_or_default())
                .contains("trashbin-filename")
        );
    }

    #[test]
    fn list_trash_surfaces_auth_and_http_errors() {
        let http = FakeHttp::new(401, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.list_trash("https://cloud.example.com", "alice", "secret"),
            Err(ApiError::AuthRejected)
        );
        let http = FakeHttp::new(500, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.list_trash("https://cloud.example.com", "alice", "secret"),
            Err(ApiError::Http { status: 500 })
        );
    }

    #[test]
    fn list_trash_skips_its_root_whatever_the_server_escapes() {
        let server = "https://at.example.com";
        native_engine::user_id::path_segment(server, "a@b", || {
            Some(br#"{"ocs":{"data":{"id":"a@b"}}}"#.to_vec())
        });
        let http = FakeHttp::new(
            207,
            br#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>/remote.php/dav/trashbin/a@b/trash/</d:href></d:response></d:multistatus>"#,
        );
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(api.list_trash(server, "a@b", "pw"), Ok(Vec::new()));
    }

    /// The names listed from a trash whose entries have these hrefs.
    fn listed_trash_names(server: &str, hrefs: &[&str]) -> Vec<String> {
        native_engine::user_id::path_segment(server, "alice", || Some(USER_JSON.to_vec()));
        let root = format!(
            "{}/remote.php/dav/trashbin/alice/trash/",
            href_path_of(server.trim_end_matches('/'))
        );
        let responses: String = std::iter::once(root.as_str())
            .chain(hrefs.iter().copied())
            .map(|href| format!("<d:response><d:href>{href}</d:href></d:response>"))
            .collect();
        let body = format!(r#"<d:multistatus xmlns:d="DAV:">{responses}</d:multistatus>"#);
        let api = NextcloudApi::with_http(Box::new(FakeHttp::new(207, body.as_bytes())));
        let items = api.list_trash(server, "alice", "pw").unwrap();
        items.into_iter().map(|item| item.trash_name).collect()
    }

    #[test]
    fn list_trash_drops_entries_outside_this_users_trash() {
        let trash = "/remote.php/dav/trashbin/alice/trash";
        let hostile = [
            format!("{trash}/..%2F..%2Ffiles%2Falice%2Fdocs"),
            format!("{trash}/%2e%2e"),
            format!("{trash}/%2E"),
            format!("{trash}/.."),
            format!("{trash}/%2e%2e/x.d1"),
            format!("{trash}/folder.d1/x"),
            "/remote.php/dav/trashbin/bob/trash/x.d1".to_string(),
            "/remote.php/dav/files/alice/x.d1".to_string(),
            format!("https://other.example.com{trash}/x.d1"),
            format!("//other.example.com{trash}/x.d1"),
            String::new(),
        ];
        let hostile: Vec<&str> = hostile.iter().map(String::as_str).collect();
        assert_eq!(
            listed_trash_names("https://hrefs.example.com", &hostile),
            Vec::<String>::new()
        );
    }

    #[test]
    fn list_trash_keeps_absolute_hrefs_and_subdirectory_servers() {
        let trash = "/nextcloud/remote.php/dav/trashbin/alice/trash";
        let hrefs = [
            format!("https://Sub.example.com:443{trash}/a.d1"),
            format!("{trash}/b%20c.d2/"),
            // A deleted item that is itself called like the collection.
            format!("{trash}/trash"),
        ];
        let hrefs: Vec<&str> = hrefs.iter().map(String::as_str).collect();
        assert_eq!(
            listed_trash_names("https://sub.example.com/nextcloud/", &hrefs),
            ["a.d1", "b c.d2", "trash"]
        );
    }

    #[test]
    fn restore_trash_item_moves_into_the_restore_folder() {
        know_alice("https://cloud.example.com");
        let http = FakeHttp::new(201, b"");
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        api.restore_trash_item(
            "https://cloud.example.com",
            "alice",
            "secret",
            &trash_item("my file.d1"),
        )
        .unwrap();
        let request = &requests.borrow()[0];
        assert_eq!(request.method, "MOVE");
        assert!(request.url.ends_with("/trashbin/alice/trash/my%20file.d1"));
        assert_eq!(
            header_value(request, "Destination").unwrap(),
            "https://cloud.example.com/remote.php/dav/trashbin/alice/restore/my%20file.d1"
        );
    }

    #[test]
    fn restore_trash_item_maps_failures() {
        let http = FakeHttp::new(404, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.restore_trash_item(
                "https://cloud.example.com",
                "alice",
                "secret",
                &trash_item("gone.d1")
            ),
            Err(ApiError::Http { status: 404 })
        );
        let http = FakeHttp::new(401, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.restore_trash_item(
                "https://cloud.example.com",
                "alice",
                "secret",
                &trash_item("x.d1")
            ),
            Err(ApiError::AuthRejected)
        );
        let http = FakeHttp::new(403, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.restore_trash_item(
                "https://cloud.example.com",
                "alice",
                "secret",
                &trash_item("x.d1")
            ),
            Err(ApiError::Http { status: 403 })
        );
    }

    #[test]
    fn opencloud_space_size_without_space_makes_no_request() {
        let http = FakeHttp::new(200, br#"{}"#);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.opencloud_space_size("https://cloud.example.com", "alice", "token", "  ", ""),
            Ok(None)
        );
        assert!(requests.borrow().is_empty());
    }

    #[test]
    fn probe_malformed_xml_surfaces() {
        let http = FakeHttp::new(207, b"not xml");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.probe_remote("https://cloud.example.com", "alice", "secret", ""),
            Err(ApiError::InvalidResponse)
        );
    }

    // ---- list_remote_folders ----------------------------------------------

    #[test]
    fn list_returns_existing_top_level_folders_only() {
        let http = FakeHttp::new(207, COLLECTIONS_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(http));
        let folders = api
            .list_remote_folders("https://cloud.example.com", "alice", "secret")
            .unwrap();
        assert_eq!(folders, ["/Documents", "/Música Albums", "/Photos"]);
    }

    #[test]
    fn broken_server_listings_are_errors_and_not_crashes() {
        let nested = format!("{}{}", "<a>".repeat(50_000), "</a>".repeat(50_000));
        assert!(matches!(
            parse_multistatus(nested.as_bytes()),
            Err(ApiError::InvalidResponse)
        ));
        assert_eq!(parse_root_etag(nested.as_bytes()), None);
        assert_eq!(percent_decode_path("/x/%a\u{e9}"), "/x/%a\u{e9}");
    }

    #[test]
    fn absurd_file_sizes_do_not_overflow_the_total() {
        let file = "<d:response><d:href>/f</d:href><d:propstat><d:prop><d:getcontentlength>18446744073709551615</d:getcontentlength></d:prop></d:propstat></d:response>";
        let body = format!("<d:multistatus xmlns:d=\"DAV:\">{file}{file}</d:multistatus>");
        let api = NextcloudApi::with_http(Box::new(FakeHttp::new(207, body.as_bytes())));
        let size = api.remote_size("https://cloud.example.com", "alice", "secret", "");
        assert_eq!(size, Ok(Some(u64::MAX)));
    }

    #[test]
    fn list_ignores_hidden_and_trash_collections() {
        let http = FakeHttp::new(207, SPECIAL_COLLECTIONS_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(http));
        let folders = api
            .list_remote_folders("https://cloud.example.com", "alice", "secret")
            .unwrap();
        assert_eq!(folders, ["/Documents"]);
    }

    #[test]
    fn list_empty_root_returns_no_folders() {
        let http = FakeHttp::new(207, EMPTY_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(http));
        let folders = api
            .list_remote_folders("https://cloud.example.com", "alice", "secret")
            .unwrap();
        assert!(folders.is_empty());
    }

    /// The multistatus of collections at these hrefs.
    fn collections(hrefs: &[&str]) -> Vec<u8> {
        let entries: String = hrefs
            .iter()
            .map(|href| {
                format!(
                    "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:resourcetype>\
                     <d:collection/></d:resourcetype></d:prop></d:propstat></d:response>"
                )
            })
            .collect();
        format!("<d:multistatus xmlns:d=\"DAV:\">{entries}</d:multistatus>").into_bytes()
    }

    fn folders_listed(hrefs: &[&str]) -> Result<Vec<String>, ApiError> {
        let api = NextcloudApi::with_http(Box::new(FakeHttp::new(207, &collections(hrefs))));
        api.list_remote_folders("https://cloud.example.com", "alice", "secret")
    }

    #[test]
    fn a_listing_with_every_href_outside_the_root_is_an_error() {
        let root = "/remote.php/dav/files/alice/";
        // A proxy that strips or adds a path: the root does not match either.
        for hrefs in [
            &["/dav/files/alice/", "/dav/files/alice/Docs/"][..],
            &["/dav/files/alice/"],
            &[root, "/remote.php/dav/files/Alice/Docs/"],
        ] {
            assert_eq!(
                folders_listed(hrefs),
                Err(ApiError::InvalidResponse),
                "{hrefs:?}"
            );
        }
        // One stray entry among good ones is skipped.
        assert_eq!(
            folders_listed(&[root, "/remote.php/dav/files/alice/Docs/", "/elsewhere/x/"]),
            Ok(vec!["/Docs".to_string()])
        );
    }

    /// A user id with `@`, sent as `%40` and echoed literally by the server.
    #[test]
    fn a_literal_at_in_listing_hrefs_is_accepted() {
        let server = "https://literal-at.example.com";
        native_engine::user_id::path_segment(server, "a@b", || {
            Some(br#"{"ocs":{"data":{"id":"a@b"}}}"#.to_vec())
        });
        let api = NextcloudApi::with_http(Box::new(FakeHttp::new(
            207,
            &collections(&[
                "/remote.php/dav/files/a@b/",
                "/remote.php/dav/files/a@b/Docs/",
            ]),
        )));
        assert_eq!(
            api.list_remote_folders(server, "a@b", "pw"),
            Ok(vec!["/Docs".to_string()])
        );
        let api = NextcloudApi::with_http(Box::new(FakeHttp::new(
            207,
            &collections(&[
                "/remote.php/dav/trashbin/a@b/trash/",
                "/remote.php/dav/trashbin/a@b/trash/Docs.d1/",
            ]),
        )));
        let names: Vec<String> = api
            .list_trash(server, "a@b", "pw")
            .unwrap()
            .into_iter()
            .map(|item| item.trash_name)
            .collect();
        assert_eq!(names, ["Docs.d1"]);
    }

    #[test]
    fn list_auth_rejection_surfaces() {
        let http = FakeHttp::new(403, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.list_remote_folders("https://cloud.example.com", "alice", "secret"),
            Err(ApiError::AuthRejected)
        );
    }

    #[test]
    fn list_malformed_xml_surfaces() {
        let http = FakeHttp::new(207, b"not xml");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.list_remote_folders("https://cloud.example.com", "alice", "secret"),
            Err(ApiError::InvalidResponse)
        );
    }

    // ---- OpenCloud credentials / spaces -----------------------------------

    #[test]
    fn validate_opencloud_hits_the_graph_me_endpoint() {
        let http = FakeHttp::new(200, OPENCLOUD_ME_JSON);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.validate_opencloud_credentials("https://cloud.example.com", "alice", "token"),
            Ok(Some("nacho".to_owned()))
        );
        let request = &requests.borrow()[0];
        assert_eq!(request.method, "GET");
        assert!(request.url.ends_with("/graph/v1.0/me"));
        assert!(header_value(request, "Authorization")
            .unwrap()
            .starts_with("Basic "));
    }

    #[test]
    fn validate_opencloud_rejects_a_bad_token() {
        let http = FakeHttp::new(401, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.validate_opencloud_credentials("https://cloud.example.com", "alice", "token"),
            Err(ApiError::AuthRejected)
        );
    }

    #[test]
    fn validate_opencloud_http_error_surfaces() {
        let http = FakeHttp::new(500, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.validate_opencloud_credentials("https://cloud.example.com", "alice", "token"),
            Err(ApiError::Http { status: 500 })
        );
    }

    #[test]
    fn validate_opencloud_malformed_json_surfaces() {
        let http = FakeHttp::new(200, b"not json");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.validate_opencloud_credentials("https://cloud.example.com", "alice", "token"),
            Err(ApiError::InvalidResponse)
        );
    }

    /// Fake answering the two LibreGraph endpoints with distinct payloads.
    struct GraphHttp {
        me_body: Vec<u8>,
        drives_body: Vec<u8>,
        requests: Rc<RefCell<Vec<RecordedRequest>>>,
    }

    impl GraphHttp {
        fn new(me: &[u8], drives: &[u8]) -> Self {
            Self {
                me_body: me.to_vec(),
                drives_body: drives.to_vec(),
                requests: Rc::new(RefCell::new(Vec::new())),
            }
        }
    }

    impl HttpClient for GraphHttp {
        fn request(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<&[u8]>,
        ) -> Result<HttpResponse, ApiError> {
            self.requests.borrow_mut().push(RecordedRequest {
                method: method.to_owned(),
                url: url.to_owned(),
                headers: headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                body: body.map(<[u8]>::to_vec),
            });
            let body = if url.contains("/graph/v1.0/drives") {
                self.drives_body.clone()
            } else {
                self.me_body.clone()
            };
            Ok(HttpResponse { status: 200, body })
        }
    }

    #[test]
    fn list_opencloud_spaces_keeps_own_personal_project_and_received_shares() {
        let http = GraphHttp::new(OPENCLOUD_ME_JSON, OPENCLOUD_DRIVES_JSON);
        let api = NextcloudApi::with_http(Box::new(http));
        let spaces = api
            .list_opencloud_spaces("https://cloud.example.com", "alice", "token")
            .unwrap();
        // Personal first, then projects, then received shares, each by name.
        assert_eq!(
            spaces,
            [
                OpenCloudSpace {
                    id: "7d443b01-21d3-484d-bf73-a2681d670fa1$9bc084a7-9bb4-47d5-84da-dd7857ab189c"
                        .to_owned(),
                    display_name: Some("nacho".to_owned()),
                    kind: OpenCloudSpaceKind::Personal,
                },
                OpenCloudSpace {
                    id: "bd2c9d0b-4e8f-4c3a-9f6e-2b1a5d8c7e3f$bd2c9d0b-4e8f-4c3a-9f6e-2b1a5d8c7e3f"
                        .to_owned(),
                    display_name: Some("Team files".to_owned()),
                    kind: OpenCloudSpaceKind::Project,
                },
                OpenCloudSpace {
                    id: "a0ca6a90-a365-4782-871e-d44447bbc668$a0ca6a90-a365-4782-871e-d44447bbc668!7d443b01-21d3-484d-bf73-a2681d670fa1:9bc084a7-9bb4-47d5-84da-dd7857ab189c:40ded6ca-eed5-4b28-b1dc-11d05dbbec7e"
                        .to_owned(),
                    display_name: Some("publico".to_owned()),
                    kind: OpenCloudSpaceKind::Share,
                },
            ]
        );
    }

    #[test]
    fn default_opencloud_space_prefers_the_configured_space() {
        let spaces = [
            OpenCloudSpace {
                id: "share-1".to_owned(),
                display_name: Some("publico".to_owned()),
                kind: OpenCloudSpaceKind::Share,
            },
            OpenCloudSpace {
                id: "personal-1".to_owned(),
                display_name: Some("alice".to_owned()),
                kind: OpenCloudSpaceKind::Personal,
            },
        ];
        assert_eq!(
            default_opencloud_space_index(&spaces, Some("share-1")),
            0,
            "a configured space wins so siblings keep the same target"
        );
        assert_eq!(default_opencloud_space_index(&spaces, Some("gone")), 1);
        assert_eq!(default_opencloud_space_index(&spaces, None), 1);
        assert_eq!(default_opencloud_space_index(&[], None), 0);
        let shares_only = [OpenCloudSpace {
            id: "share-1".to_owned(),
            display_name: Some("publico".to_owned()),
            kind: OpenCloudSpaceKind::Share,
        }];
        assert_eq!(default_opencloud_space_index(&shares_only, None), 0);
    }

    #[test]
    fn list_opencloud_spaces_malformed_json_surfaces() {
        let http = GraphHttp::new(OPENCLOUD_ME_JSON, b"not json");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.list_opencloud_spaces("https://cloud.example.com", "alice", "token"),
            Err(ApiError::InvalidResponse)
        );
    }

    #[test]
    fn list_opencloud_space_folders_reads_the_space_root() {
        let http = FakeHttp::new(207, SPACE_ROOT_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.list_opencloud_space_folders(
                "https://cloud.example.com",
                "alice",
                "token",
                "1284d238-aa92-42ce-bdc4-426446b3c735"
            )
            .unwrap(),
            ["/Documents"]
        );
    }

    #[test]
    fn space_folders_skip_the_root_although_the_server_unescapes_the_href() {
        let http = FakeHttp::new(207, SPACE_ROOT_UNESCAPED_HREF_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(http));
        let space = "7d443b01-21d3-484d-bf73-a2681d670fa1$4767cb24-fd94-4a84-b005-269bf1f7887f";
        assert_eq!(
            api.list_opencloud_space_folders("https://cloud.example.com", "anaxu", "token", space)
                .unwrap(),
            ["/Documentos"],
            "the space root must never be listed as a folder named after the id"
        );
    }

    #[test]
    fn list_opencloud_space_folders_without_a_space_is_empty() {
        let http = FakeHttp::new(207, SPACE_ROOT_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(http));
        assert!(api
            .list_opencloud_space_folders("https://cloud.example.com", "alice", "token", " / ")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn probe_opencloud_space_counts_children() {
        let http = FakeHttp::new(207, SPACE_ROOT_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(http));
        assert!(api
            .probe_opencloud_space(
                "https://cloud.example.com",
                "alice",
                "token",
                "1284d238-aa92-42ce-bdc4-426446b3c735",
                ""
            )
            .unwrap());
    }

    #[test]
    fn probe_opencloud_empty_space_returns_false() {
        let http = FakeHttp::new(207, SPACE_EMPTY_PROPFIND);
        let api = NextcloudApi::with_http(Box::new(http));
        assert!(!api
            .probe_opencloud_space(
                "https://cloud.example.com",
                "alice",
                "token",
                "1284d238-aa92-42ce-bdc4-426446b3c735",
                ""
            )
            .unwrap());
    }

    #[test]
    fn probe_opencloud_space_without_id_is_false() {
        let http = FakeHttp::new(207, SPACE_EMPTY_PROPFIND);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.probe_opencloud_space("https://cloud.example.com", "alice", "token", "", ""),
            Ok(false)
        );
        assert!(requests.borrow().is_empty());
    }

    #[test]
    fn list_probes_the_account_root_with_depth_one() {
        know_alice("https://cloud.example.com");
        let http = FakeHttp::new(207, COLLECTIONS_PROPFIND);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        api.list_remote_folders("https://cloud.example.com", "alice", "secret")
            .unwrap();
        let request = &requests.borrow()[0];
        assert_eq!(request.method, "PROPFIND");
        assert_eq!(header_value(request, "Depth"), Some("1"));
        assert!(request.url.ends_with("/remote.php/dav/files/alice/"));
    }

    // ---- validate_credentials ----------------------------------------------

    #[test]
    fn validate_returns_display_name() {
        let http = FakeHttp::new(200, USER_JSON);
        let api = NextcloudApi::with_http(Box::new(http));
        let display = api
            .validate_credentials("https://cloud.example.com", "alice", "secret")
            .unwrap();
        assert_eq!(display.as_deref(), Some("Alice Example"));
    }

    #[test]
    fn validate_missing_display_name_returns_none() {
        let http = FakeHttp::new(200, br#"{"ocs":{"data":{"id":"alice"}}}"#);
        let api = NextcloudApi::with_http(Box::new(http));
        let display = api
            .validate_credentials("https://cloud.example.com", "alice", "secret")
            .unwrap();
        assert_eq!(display, None);
    }

    #[test]
    fn validate_sends_ocs_headers() {
        let http = FakeHttp::new(200, USER_JSON);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        api.validate_credentials("https://cloud.example.com", "alice", "secret")
            .unwrap();
        let request = &requests.borrow()[0];
        assert_eq!(request.method, "GET");
        assert_eq!(header_value(request, "Accept"), Some("application/json"));
        assert_eq!(header_value(request, "OCS-APIREQUEST"), Some("true"));
        assert!(header_value(request, "Authorization")
            .unwrap()
            .starts_with("Basic "));
        assert!(request.url.ends_with("/ocs/v2.php/cloud/user?format=json"));
    }

    #[test]
    fn validate_auth_rejection_surfaces() {
        for status in [401, 403] {
            let http = FakeHttp::new(status, b"");
            let api = NextcloudApi::with_http(Box::new(http));
            assert_eq!(
                api.validate_credentials("https://cloud.example.com", "alice", "secret"),
                Err(ApiError::AuthRejected)
            );
        }
    }

    #[test]
    fn validate_http_error_surfaces() {
        let http = FakeHttp::new(503, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.validate_credentials("https://cloud.example.com", "alice", "secret"),
            Err(ApiError::Http { status: 503 })
        );
    }

    #[test]
    fn validate_invalid_json_surfaces() {
        let http = FakeHttp::new(200, b"not json");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.validate_credentials("https://cloud.example.com", "alice", "secret"),
            Err(ApiError::InvalidResponse)
        );
    }

    #[test]
    fn transport_error_surfaces() {
        struct Failing;
        impl HttpClient for Failing {
            fn request(
                &self,
                _method: &str,
                _url: &str,
                _headers: &[(&str, &str)],
                _body: Option<&[u8]>,
            ) -> Result<HttpResponse, ApiError> {
                Err(ApiError::Transport)
            }
        }
        let api = NextcloudApi::with_http(Box::new(Failing));
        assert_eq!(
            api.validate_credentials("https://cloud.example.com", "alice", "secret"),
            Err(ApiError::Transport)
        );
    }

    // ---- revoke_app_password ----------------------------------------------

    #[test]
    fn revoke_issues_a_delete_against_core_apppassword() {
        let http = FakeHttp::new(200, b"");
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        api.revoke_app_password("https://cloud.example.com", "alice", "secret")
            .unwrap();
        let request = &requests.borrow()[0];
        assert_eq!(request.method, "DELETE");
        assert_eq!(header_value(request, "OCS-APIREQUEST"), Some("true"));
        assert!(header_value(request, "Authorization")
            .unwrap()
            .starts_with("Basic "));
        assert!(request.url.ends_with("/ocs/v2.php/core/apppassword"));
    }

    #[test]
    fn revoke_success_is_ok() {
        for status in [200, 204] {
            let http = FakeHttp::new(status, b"");
            let api = NextcloudApi::with_http(Box::new(http));
            api.revoke_app_password("https://cloud.example.com", "alice", "secret")
                .unwrap();
        }
    }

    #[test]
    fn revoke_auth_rejection_surfaces() {
        for status in [401, 403] {
            let http = FakeHttp::new(status, b"");
            let api = NextcloudApi::with_http(Box::new(http));
            assert_eq!(
                api.revoke_app_password("https://cloud.example.com", "alice", "secret"),
                Err(ApiError::AuthRejected)
            );
        }
    }

    #[test]
    fn revoke_http_error_surfaces() {
        let http = FakeHttp::new(500, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.revoke_app_password("https://cloud.example.com", "alice", "secret"),
            Err(ApiError::Http { status: 500 })
        );
    }

    #[test]
    fn revoke_transport_error_surfaces() {
        struct Failing;
        impl HttpClient for Failing {
            fn request(
                &self,
                _method: &str,
                _url: &str,
                _headers: &[(&str, &str)],
                _body: Option<&[u8]>,
            ) -> Result<HttpResponse, ApiError> {
                Err(ApiError::Transport)
            }
        }
        let api = NextcloudApi::with_http(Box::new(Failing));
        assert_eq!(
            api.revoke_app_password("https://cloud.example.com", "alice", "secret"),
            Err(ApiError::Transport)
        );
    }

    // ---- notifications -----------------------------------------------------

    const NOTIFICATIONS_JSON: &[u8] = br#"{"ocs":{"data":[
      {"notification_id":42,"app":"files_sharing","subject":"Alice shared a file with you","message":"Documents/report.pdf"},
      {"notification_id":43,"app":"comments","subject":"Bob commented on your post","message":""},
      {"notification_id":44,"app":"spreed","subject":"Call with Carol"}
    ]}}"#;

    #[test]
    fn notifications_parses_id_app_subject_and_message() {
        let http = FakeHttp::new(200, NOTIFICATIONS_JSON);
        let api = NextcloudApi::with_http(Box::new(http));
        let notifications = api
            .notifications("https://cloud.example.com", "alice", "secret")
            .unwrap();
        assert_eq!(notifications.len(), 3);
        assert_eq!(notifications[0].notification_id, 42);
        assert_eq!(notifications[0].app, "files_sharing");
        assert_eq!(notifications[0].subject, "Alice shared a file with you");
        assert_eq!(
            notifications[0].message.as_deref(),
            Some("Documents/report.pdf")
        );
        assert_eq!(notifications[1].notification_id, 43);
        assert_eq!(notifications[1].message, None, "empty message becomes None");
        assert_eq!(
            notifications[2].message, None,
            "missing message becomes None"
        );
    }

    #[test]
    fn notifications_sends_get_with_ocs_headers() {
        let http = FakeHttp::new(200, NOTIFICATIONS_JSON);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        api.notifications("https://cloud.example.com", "alice", "secret")
            .unwrap();
        let request = &requests.borrow()[0];
        assert_eq!(request.method, "GET");
        assert_eq!(header_value(request, "Accept"), Some("application/json"));
        assert_eq!(header_value(request, "OCS-APIREQUEST"), Some("true"));
        assert!(header_value(request, "Authorization")
            .unwrap()
            .starts_with("Basic "));
        assert!(request
            .url
            .ends_with("/ocs/v2.php/apps/notifications/api/v1/notifications?format=json"));
    }

    #[test]
    fn notifications_204_without_notifiers_is_empty() {
        let http = FakeHttp::new(204, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        let notifications = api
            .notifications("https://cloud.example.com", "alice", "secret")
            .unwrap();
        assert!(notifications.is_empty());
    }

    #[test]
    fn notifications_empty_payload_is_empty() {
        let http = FakeHttp::new(200, br#"{"ocs":{"data":[]}}"#);
        let api = NextcloudApi::with_http(Box::new(http));
        assert!(api
            .notifications("https://cloud.example.com", "alice", "secret")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn notifications_auth_rejection_surfaces() {
        let http = FakeHttp::new(403, b"");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.notifications("https://cloud.example.com", "alice", "secret"),
            Err(ApiError::AuthRejected)
        );
    }

    #[test]
    fn notifications_invalid_json_surfaces() {
        let http = FakeHttp::new(200, b"not json");
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.notifications("https://cloud.example.com", "alice", "secret"),
            Err(ApiError::InvalidResponse)
        );
    }

    // ---- integration with a real local server ------------------------------

    /// Runs a one-shot tiny_http server that answers a PROPFIND with a fixture,
    /// exercising the real ureq transport end to end (localhost only, no net).
    #[test]
    fn integration_list_against_local_server() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let base = format!("http://{addr}");
        know_alice(&base);
        let handle = std::thread::spawn(move || {
            let request = server.recv().unwrap();
            assert_eq!(request.method().as_str(), "PROPFIND");
            request
                .respond(
                    tiny_http::Response::from_string(
                        String::from_utf8_lossy(COLLECTIONS_PROPFIND).into_owned(),
                    )
                    .with_status_code(207),
                )
                .unwrap();
        });

        let api = NextcloudApi::new();
        let folders = api.list_remote_folders(&base, "alice", "secret").unwrap();
        // Percent-encoded hrefs decode to the real names (issue #88).
        assert_eq!(folders, ["/Documents", "/Música Albums", "/Photos"]);
        handle.join().unwrap();
    }

    #[test]
    fn percent_decode_round_trips_spaces_and_accents() {
        // The inverse of the encoder used when building URLs: decoding what
        // the encoder produced must return the original, so the engine's
        // single re-encoding yields exactly one %XX per special byte. The
        // picker works with single-segment names (the folder name).
        for name in ["Música Albums", "a b&c", "plain", "100% seguro", "üñïçø∂é"] {
            let encoded = percent_encode_path(name);
            assert_eq!(percent_decode_path(&encoded), name, "name: {name}");
        }
        // Malformed escapes and bare percents stay literal.
        assert_eq!(percent_decode_path("100%"), "100%");
        assert_eq!(percent_decode_path("%zz"), "%zz");
    }

    /// The real transport maps a local 401 to `AuthRejected`.
    #[test]
    fn integration_auth_rejection_against_local_server() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let base = format!("http://{addr}");
        know_alice(&base);
        let handle = std::thread::spawn(move || {
            let request = server.recv().unwrap();
            request
                .respond(tiny_http::Response::from_string("denied").with_status_code(401))
                .unwrap();
        });

        let api = NextcloudApi::new();
        let result = api.list_remote_folders(&base, "alice", "secret");
        assert_eq!(result, Err(ApiError::AuthRejected));
        handle.join().unwrap();
    }
    #[test]
    fn account_summary_parses_quota_and_handles_unlimited() {
        let body = br#"{"ocs":{"meta":{"status":"ok"},"data":{"display-name":"Alice","quota":{"used":57077043830,"total":-3,"free":-3}}}}"#;
        let http = FakeHttp::new(200, body);
        let api = NextcloudApi::with_http(Box::new(http));
        let summary = api
            .account_summary("https://cloud.example.com", "alice", "pw")
            .unwrap();
        assert_eq!(summary.display_name.as_deref(), Some("Alice"));
        assert_eq!(summary.used, Some(57077043830));
        assert_eq!(summary.total, None, "negative total means unlimited");
        assert!(summary.usage_label().ends_with("· unlimited"));
        assert!(summary.usage_label().starts_with("53.2 GiB"));
    }

    #[test]
    fn opencloud_account_summary_aggregates_drive_quota() {
        let body = br#"{"value":[
            {"driveType":"personal","quota":{"used":100,"total":1000}},
            {"driveType":"project","quota":{"used":200,"total":2000}}
        ]}"#;
        let http = FakeHttp::new(200, body);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        let summary = api
            .opencloud_account_summary("https://cloud.example.com/", "alice", "token")
            .unwrap();
        assert_eq!(summary.used, Some(300));
        assert_eq!(summary.total, Some(3000));
        assert_eq!(summary.display_name, None);
        let requests = requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(
            requests[0].url,
            "https://cloud.example.com/graph/v1.0/me/drives"
        );
        assert!(header_value(&requests[0], "Authorization")
            .unwrap()
            .starts_with("Basic "));
    }

    #[test]
    fn opencloud_account_summary_handles_unlimited_and_partial_quota() {
        let body = br#"{"value":[
            {"driveType":"personal","quota":{"used":150,"total":-3}},
            {"driveType":"project"},
            {"driveType":"virtual","quota":{"used":-1,"total":0}}
        ]}"#;
        let http = FakeHttp::new(200, body);
        let api = NextcloudApi::with_http(Box::new(http));
        let summary = api
            .opencloud_account_summary("https://cloud.example.com", "alice", "token")
            .unwrap();
        assert_eq!(summary.used, Some(150));
        assert_eq!(summary.total, None);
    }

    #[test]
    fn opencloud_account_summary_without_quota_is_empty() {
        let http = FakeHttp::new(200, br#"{"value":[{"driveType":"personal"}]}"#);
        let api = NextcloudApi::with_http(Box::new(http));
        assert_eq!(
            api.opencloud_account_summary("https://cloud.example.com", "alice", "token"),
            Ok(AccountSummary::default())
        );
    }

    #[test]
    fn account_summary_for_provider_uses_the_matching_endpoint() {
        let nextcloud_http =
            FakeHttp::new(200, br#"{"ocs":{"data":{"quota":{"used":10,"total":20}}}}"#);
        let nextcloud_requests = nextcloud_http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(nextcloud_http));
        api.account_summary_for_provider(
            crate::nextcloud::provider::Provider::Nextcloud,
            "https://cloud.example.com",
            "alice",
            "secret",
        )
        .unwrap();
        assert!(nextcloud_requests.borrow()[0]
            .url
            .ends_with("/ocs/v2.php/cloud/user?format=json"));

        let opencloud_http = FakeHttp::new(200, br#"{"value":[]}"#);
        let opencloud_requests = opencloud_http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(opencloud_http));
        api.account_summary_for_provider(
            crate::nextcloud::provider::Provider::OpenCloud,
            "https://cloud.example.com",
            "alice",
            "token",
        )
        .unwrap();
        assert!(opencloud_requests.borrow()[0]
            .url
            .ends_with("/graph/v1.0/me/drives"));
    }

    #[test]
    fn usage_label_joins_used_and_total() {
        let summary = AccountSummary {
            display_name: None,
            used: Some(1024 * 1024 * 1024),
            total: Some(2 * 1024 * 1024 * 1024),
        };
        assert_eq!(summary.usage_label(), "1.0 GiB / 2.0 GiB");
    }

    #[test]
    fn usage_label_empty_without_quota() {
        let summary = AccountSummary::default();
        assert_eq!(summary.usage_label(), "");
    }

    #[test]
    fn format_bytes_uses_binary_prefixes() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(1024 * 1024 * 5), "5.0 MiB");
    }

    // ---- fetch_avatar (issue #50) -------------------------------------------

    const AVATAR_PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake-avatar-bytes";

    #[test]
    fn nextcloud_avatar_is_returned_on_200() {
        know_alice("https://cloud.example.com");
        let http = FakeHttp::new(200, AVATAR_PNG);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        let avatar = api
            .fetch_avatar(
                crate::nextcloud::provider::Provider::Nextcloud,
                "https://cloud.example.com",
                "alice",
                "secret",
            )
            .unwrap();
        assert_eq!(avatar.as_deref(), Some(AVATAR_PNG));
        let requests = requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].url, "https://cloud.example.com/avatar/alice/64");
        assert!(header_value(&requests[0], "Authorization").is_some());
    }

    #[test]
    fn opencloud_avatar_uses_the_graph_photo_endpoint() {
        let http = FakeHttp::new(200, AVATAR_PNG);
        let requests = http.requests.clone();
        let api = NextcloudApi::with_http(Box::new(http));
        let avatar = api
            .fetch_avatar(
                crate::nextcloud::provider::Provider::OpenCloud,
                "https://cloud.example.com",
                "alice",
                "token",
            )
            .unwrap();
        assert_eq!(avatar.as_deref(), Some(AVATAR_PNG));
        let requests = requests.borrow();
        assert_eq!(
            requests[0].url,
            "https://cloud.example.com/graph/v1.0/me/photo/$value"
        );
    }

    #[test]
    fn avatar_is_none_on_redirect_or_empty_body() {
        for status in [301u16, 302, 200] {
            let body = if status == 200 { b"" } else { AVATAR_PNG };
            let api = NextcloudApi::with_http(Box::new(FakeHttp::new(status, body)));
            let avatar = api
                .fetch_avatar(
                    crate::nextcloud::provider::Provider::Nextcloud,
                    "https://cloud.example.com",
                    "alice",
                    "secret",
                )
                .unwrap();
            assert_eq!(avatar, None, "status {status}");
        }
    }

    #[test]
    fn avatar_uses_image_body_even_on_404() {
        // Nextcloud ships the generated placeholder avatar with a 404 status
        // when the user has no custom one; a JSON error body stays None.
        let api = NextcloudApi::with_http(Box::new(FakeHttp::new(404, AVATAR_PNG)));
        let avatar = api
            .fetch_avatar(
                crate::nextcloud::provider::Provider::Nextcloud,
                "https://cloud.example.com",
                "alice",
                "secret",
            )
            .unwrap();
        assert_eq!(avatar.as_deref(), Some(AVATAR_PNG));

        let api = NextcloudApi::with_http(Box::new(FakeHttp::new(404, b"[]")));
        let avatar = api
            .fetch_avatar(
                crate::nextcloud::provider::Provider::Nextcloud,
                "https://cloud.example.com",
                "alice",
                "secret",
            )
            .unwrap();
        assert_eq!(avatar, None);
    }

    #[test]
    fn avatar_maps_auth_and_http_failures() {
        let api = NextcloudApi::with_http(Box::new(FakeHttp::new(401, b"")));
        assert_eq!(
            api.fetch_avatar(
                crate::nextcloud::provider::Provider::Nextcloud,
                "https://cloud.example.com",
                "alice",
                "wrong",
            )
            .unwrap_err(),
            ApiError::AuthRejected
        );
        let api = NextcloudApi::with_http(Box::new(FakeHttp::new(500, b"")));
        assert_eq!(
            api.fetch_avatar(
                crate::nextcloud::provider::Provider::OpenCloud,
                "https://cloud.example.com",
                "alice",
                "token",
            )
            .unwrap_err(),
            ApiError::Http { status: 500 }
        );
    }

    /// A server that answers as OpenCloud: LibreGraph is there, the OCS user
    /// endpoint is not.
    struct OpenCloudHttp(u16);

    impl HttpClient for OpenCloudHttp {
        fn request(
            &self,
            _method: &str,
            url: &str,
            _headers: &[(&str, &str)],
            _body: Option<&[u8]>,
        ) -> Result<HttpResponse, ApiError> {
            let graph = url.ends_with("/graph/v1.0/me");
            Ok(HttpResponse {
                status: if graph { self.0 } else { 404 },
                body: if graph {
                    OPENCLOUD_ME_JSON.to_vec()
                } else {
                    Vec::new()
                },
            })
        }
    }

    #[test]
    fn sign_in_again_works_against_opencloud() {
        let check = |status| {
            NextcloudApi::with_http(Box::new(OpenCloudHttp(status))).check_sign_in(
                Provider::OpenCloud,
                "https://sign-in-opencloud.example.com",
                "alice",
                "token",
                &[],
            )
        };
        assert_eq!(check(200), Ok(true));
        assert_eq!(check(401), Err(ApiError::AuthRejected));
    }

    /// Issue #396: the same user name, now answered for another user.
    #[test]
    fn sign_in_again_refuses_another_user() {
        // The ids already seen last for the process: a server of its own.
        let check = |id: &str, synced: &[String]| {
            let body = format!(r#"{{"ocs":{{"data":{{"id":"{id}"}}}}}}"#);
            NextcloudApi::with_http(Box::new(FakeHttp::new(200, body.as_bytes()))).check_sign_in(
                Provider::Nextcloud,
                "https://sign-in-identity.example.com",
                "ana@example.com",
                "secret",
                synced,
            )
        };
        assert_eq!(check("ana", &[]), Ok(true));
        assert_eq!(check("eve", &[]), Ok(false));
        // The refused user is not remembered in place of the first.
        assert_eq!(check("ana", &[]), Ok(true));
        // What the folders were synchronized with counts more.
        let bob = ["Bob".to_string()];
        assert_eq!(check("ana", &bob), Ok(false));
        assert_eq!(check("bob", &bob), Ok(true));
        assert_eq!(check("bob", &[]), Ok(true), "remembered");
    }

    /// Issue #396: right after the start only the journals know the user.
    #[test]
    fn sign_in_again_asks_the_journals_of_the_account() {
        let dir = tempfile::tempdir().unwrap();
        let account: AccountConfig = serde_json::from_value(serde_json::json!({
            "id": "journals",
            "server_url": "https://sign-in-journals.example.com",
            "login_name": "ana@example.com",
            "folders": [{"id": "one", "local_root": dir.path(), "remote_path": "/"}],
        }))
        .unwrap();
        let journal = native_engine::journal_path(dir.path());
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        let db = native_engine::StateDb::open(&journal).unwrap();
        db.set_meta("user_id", "ana").unwrap();
        let check = |id: &str| {
            let body = format!(r#"{{"ocs":{{"data":{{"id":"{id}"}}}}}}"#);
            NextcloudApi::with_http(Box::new(FakeHttp::new(200, body.as_bytes())))
                .sign_in_again(&account, "secret")
        };
        assert_eq!(check("eve"), Ok(false));
        assert_eq!(check("ana"), Ok(true));
    }

    /// Issue #406: what reaches the window is translated and names no server.
    #[test]
    fn error_messages_are_translated() {
        use crate::util::i18n::{reset_locale, set_locale, Locale};
        set_locale(Locale::Spanish);
        for (error, expected) in [
            (
                ApiError::AuthRejected,
                "El servidor ha rechazado estas credenciales.",
            ),
            (
                ApiError::InvalidResponse,
                "Respuesta del servidor no válida.",
            ),
            (
                ApiError::TooLarge,
                "El listado del servidor supera los 256 MiB.",
            ),
        ] {
            assert_eq!(error.message(), expected);
        }
        let http = ApiError::Http { status: 503 };
        assert!(http.message().contains("503"));
        assert_ne!(http.message(), http.to_string());
        assert!(!http.to_string().contains("Nextcloud"));
        reset_locale();
    }
}
