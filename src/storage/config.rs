//! Configuration storage: schema v7 model, validation and atomic file IO.
//!
//! The on-disk format is byte-compatible with the Python `nextsync` v0.2.x
//! (`~/.config/nextsync/settings.json`, `schema_version: 6`), plus the v7
//! additions (account `provider`, folder `space_id`). Reading tolerates legacy
//! v1-v6 files (migrating them in order) and missing keys (merging with
//! defaults); writing always emits a clean v7 payload.
//!
//! Reference implementation: `src/nextsync/storage/config.py` (v0.2.5).

use std::collections::HashSet;
use std::env;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::core::sync_permit::{canonical_sync_root, paths_overlap};
use crate::nextcloud::provider::Provider;
use crate::util::i18n::t;

/// Current configuration schema version.
pub const SCHEMA_VERSION: u32 = 7;

/// Default exclusion patterns, mirroring `nextsync.core.exclusions`.
pub const DEFAULT_PATTERNS: [&str; 10] = [
    ".DS_Store",
    "Thumbs.db",
    "ehthumbs.db",
    "Desktop.ini",
    "desktop.ini",
    "~$*",
    "*.swp",
    "*.swo",
    "*~",
    ".nextcloudsync.log",
];

/// Fields of the v3/v4 safety subsystem removed by the v5 migration.
const DROP_SAFETY_KEYS: [&str; 5] = [
    "bootstrap_complete",
    "bootstrap_completed_at",
    "guard_enabled",
    "deletion_count_threshold",
    "deletion_percent_threshold",
];

/// An error raised while validating or persisting configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    /// The English text, and the key into the catalogs. It may have
    /// placeholders, which `values` fill in.
    pub message: String,
    values: Vec<(&'static str, String)>,
}

impl ConfigError {
    /// Build an error with a human-readable message (public for the UI layer,
    /// which constructs validation errors such as "Account not found.").
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            values: Vec::new(),
        }
    }

    /// Same, for a message with placeholders.
    fn with_values(message: &str, values: Vec<(&'static str, String)>) -> Self {
        Self {
            message: message.to_string(),
            values,
        }
    }

    /// The message in the user's language.
    pub fn localized(&self) -> String {
        self.fill(t(&self.message))
    }

    fn fill(&self, template: &str) -> String {
        self.values
            .iter()
            .fold(template.to_string(), |text, (placeholder, value)| {
                text.replacen(placeholder, value, 1)
            })
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.fill(&self.message))
    }
}

impl std::error::Error for ConfigError {}

/// Top-level configuration document (schema v6).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub schema_version: u32,
    pub accounts: Vec<AccountConfig>,
    pub general: GeneralConfig,
    pub logging: LoggingConfig,
    pub network: NetworkConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            accounts: Vec::new(),
            general: GeneralConfig::default(),
            logging: LoggingConfig::default(),
            network: NetworkConfig::default(),
        }
    }
}

/// One configured account.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AccountConfig {
    pub id: String,
    pub server_url: String,
    pub login_name: String,
    pub authentication_type: String,
    /// The server provider this account talks to (defaults to Nextcloud).
    pub provider: Provider,
    pub folders: Vec<FolderConfig>,
    pub sync: SyncConfig,
    pub delete_guard: DeleteGuardConfig,
    pub runtime: RuntimeConfig,
    /// Per-account HTTP proxy override (issue #56); falls back to the
    /// global `network.custom_proxy` when unset.
    #[serde(default)]
    pub custom_proxy: Option<String>,
    /// Per-account invalid-certificate acceptance (issue #56); OR-ed with
    /// the global preference.
    #[serde(default)]
    pub trust_invalid_certificates: bool,
}

impl Default for AccountConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            server_url: String::new(),
            login_name: String::new(),
            authentication_type: "manual".to_string(),
            provider: Provider::default(),
            folders: Vec::new(),
            sync: SyncConfig::default(),
            delete_guard: DeleteGuardConfig::default(),
            runtime: RuntimeConfig::default(),
            custom_proxy: None,
            trust_invalid_certificates: false,
        }
    }
}

/// One local/remote folder pair of an account.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FolderConfig {
    pub id: String,
    pub local_root: String,
    pub remote_path: String,
    /// OpenCloud space id; unused by Nextcloud folders.
    #[serde(default)]
    pub space_id: Option<String>,
    /// Whether the user already accepted syncing this folder even though
    /// its remote size exceeded the confirmation threshold (issue #36).
    #[serde(default)]
    pub size_confirmed: bool,
}

/// What to do when the same path changed on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictPolicy {
    /// Write a `(Nextcloud conflicted copy <date>)` file and keep both.
    #[default]
    KeepBoth,
    /// Drop the older side and keep one file, with no conflict copy.
    KeepNewest,
}

/// Per-account sync triggers and exclusions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SyncConfig {
    pub local_inotify_enabled: bool,
    pub local_interval_enabled: bool,
    pub local_interval_minutes: i64,
    pub remote_push_enabled: bool,
    pub remote_interval_enabled: bool,
    pub remote_interval_minutes: i64,
    pub max_sync_retries: i64,
    pub detailed_output: bool,
    pub exclude_patterns_enabled: bool,
    pub exclude_patterns: Vec<String>,
    /// Sync dotfiles.
    pub sync_hidden_files: bool,
    /// How a path changed on both sides is resolved.
    pub conflict_policy: ConflictPolicy,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            local_inotify_enabled: true,
            local_interval_enabled: false,
            local_interval_minutes: 5,
            remote_push_enabled: true,
            remote_interval_enabled: true,
            remote_interval_minutes: 10,
            max_sync_retries: 3,
            detailed_output: true,
            exclude_patterns_enabled: true,
            exclude_patterns: DEFAULT_PATTERNS.iter().map(|s| s.to_string()).collect(),
            sync_hidden_files: false,
            conflict_policy: ConflictPolicy::KeepBoth,
        }
    }
}

/// Per-account deletion guard.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DeleteGuardConfig {
    pub enabled: bool,
    pub count_threshold: i64,
    pub percent_threshold: i64,
}

impl Default for DeleteGuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            count_threshold: 10,
            percent_threshold: 20,
        }
    }
}

/// Per-account runtime bookkeeping.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct RuntimeConfig {
    pub last_successful_sync: Option<String>,
    pub last_exit_code: Option<i64>,
    /// Issue #195: last observed root ETag per folder, keyed by the folder's
    /// `remote_path`. Persisted so a restart can skip the first no-change
    /// reconciliation (the ETag gate #189). Best-effort runtime data.
    #[serde(default)]
    pub remote_etags: std::collections::HashMap<String, String>,
}

/// General (non-account) settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GeneralConfig {
    pub autostart: bool,
    /// Battery pause preference. The UI switch was removed by user decision
    /// (issue #22); the field stays (default false, neutral behavior) so the
    /// runtime plumbing and older config files keep working.
    #[serde(default)]
    pub pause_on_battery: bool,
    /// Whether desktop notifications are sent for sync/auth failures.
    #[serde(default = "yes")]
    pub show_notifications: bool,
    /// Whether the account's server notifications (shares, comments,
    /// mentions) are raised as desktop notifications (issue #31).
    #[serde(default)]
    pub show_server_notifications: bool,
    /// Folder-size confirmation threshold in MiB (issue #36): folders whose
    /// remote size exceeds it ask before their first synchronization.
    /// `0` disables the check.
    #[serde(default = "default_size_confirm_threshold_mb")]
    pub size_confirm_threshold_mb: i64,
    /// Quiet-hours window (`"HH:MM"` start and end, local time) during which
    /// automatic synchronization is suspended (issue #45).
    #[serde(default)]
    pub quiet_hours: Option<(String, String)>,
}

/// Parse the `quiet_hours` pair from its serialized `[start, end]` form,
/// keeping `None` for anything malformed or empty (issue #45).
fn parse_quiet_hours(obj: &Map<String, Value>) -> Option<(String, String)> {
    let pair = obj.get("quiet_hours")?.as_array()?;
    if pair.len() != 2 {
        return None;
    }
    let start = pair.first()?.as_str()?.trim().to_owned();
    let end = pair.get(1)?.as_str()?.trim().to_owned();
    if valid_hhmm(&start) && valid_hhmm(&end) {
        Some((start, end))
    } else {
        None
    }
}

/// `"HH:MM"` with 00-23 hours and 00-59 minutes.
pub fn valid_hhmm(value: &str) -> bool {
    match value.split_once(':') {
        Some((hours, minutes)) => {
            hours.len() == 2
                && minutes.len() == 2
                && hours.bytes().all(|b| b.is_ascii_digit())
                && minutes.bytes().all(|b| b.is_ascii_digit())
                && hours < "24"
                && minutes < "60"
        }
        None => false,
    }
}

/// Settings-facing alias of [`valid_hhmm`].
pub fn valid_hhmm_public(value: &str) -> bool {
    valid_hhmm(value)
}

/// Default for `show_notifications` (on).
fn yes() -> bool {
    true
}

/// Default folder-size confirmation threshold: 500 MiB.
fn default_size_confirm_threshold_mb() -> i64 {
    500
}

/// Tolerant integer read for general settings: unparsable or out-of-range
/// values fall back to `default` instead of failing the whole load.
fn get_i64_tolerant(
    obj: &Map<String, Value>,
    key: &str,
    default: i64,
    lower: i64,
    upper: i64,
) -> i64 {
    match obj.get(key) {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|u| i64::try_from(u).ok())),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
    .unwrap_or(default)
    .clamp(lower, upper)
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            autostart: true,
            pause_on_battery: false,
            show_notifications: yes(),
            show_server_notifications: false,
            size_confirm_threshold_mb: default_size_confirm_threshold_mb(),
            quiet_hours: None,
        }
    }
}

/// Logging settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LoggingConfig {
    pub save_logs: bool,
    pub retention_days: i64,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            save_logs: true,
            retention_days: 30,
        }
    }
}

/// Network settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct NetworkConfig {
    pub custom_proxy: Option<String>,
    pub trust_invalid_certificates: bool,
    /// Wi-Fi SSIDs synchronization is restricted to (comma separated).
    /// Empty or `None` means any network (issue #41).
    #[serde(default)]
    pub allowed_ssids: Option<String>,
}

/// Normalize a Nextcloud server URL: scheme lowered, no embedded credentials,
/// path without trailing slash, query/fragment dropped.
pub fn normalize_server_url(value: &str) -> Result<String, ConfigError> {
    let candidate = value.trim();
    let (scheme, netloc, path) = split_url(candidate);
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") || netloc.is_empty() {
        return Err(ConfigError::new(
            "Enter a complete HTTP or HTTPS Nextcloud URL.",
        ));
    }
    if has_credentials(&netloc) {
        return Err(ConfigError::new(
            "Credentials must not be included in the server URL.",
        ));
    }
    let path = path.trim_end_matches('/');
    Ok(format!("{scheme}://{netloc}{path}"))
}

/// Normalize a remote folder path; the account root is the empty string.
pub fn normalize_remote_path(value: &str) -> Result<String, ConfigError> {
    let raw = value.trim();
    if raw.is_empty() || raw == "/" {
        return Ok(String::new());
    }
    if raw.contains('\\') || raw.contains('\0') {
        return Err(ConfigError::new(
            "The remote folder may not contain backslashes or null bytes.",
        ));
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Err(ConfigError::new(
            "The remote folder must be a path, not a full URL.",
        ));
    }
    if raw.contains('?') || raw.contains('#') {
        return Err(ConfigError::new(
            "The remote folder may not include query parameters or fragments.",
        ));
    }
    let raw = if raw.starts_with('/') {
        raw
    } else {
        return normalize_remote_path(&format!("/{raw}"));
    };
    let mut segments = Vec::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(ConfigError::new(
                "The remote folder may not contain parent directory references.",
            ));
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("/{}", segments.join("/")))
    }
}

/// Stable account identity: SHA-256 of `server\nlogin`, both casefolded.
pub fn account_id(server_url: &str, login_name: &str) -> String {
    let identity = format!(
        "{}\n{}",
        server_url.trim_end_matches('/').to_lowercase(),
        login_name.to_lowercase()
    );
    sha256_hex(identity.as_bytes())
}

/// Stable identity of one folder pair within an account.
pub fn folder_fingerprint(
    server_url: &str,
    login_name: &str,
    local_root: &str,
    remote_path: &str,
) -> String {
    let local =
        std::path::absolute(expanduser(local_root)).unwrap_or_else(|_| PathBuf::from(local_root));
    let identity = format!(
        "{}\n{}\n{}\n{}",
        server_url.trim_end_matches('/').to_lowercase(),
        login_name.to_lowercase(),
        local.to_string_lossy(),
        remote_path
    );
    sha256_hex(identity.as_bytes())
}

/// Choose the remote folder path for the Add Folder dialog.
///
/// A literally empty remote field (whitespace only) maps to a remote folder
/// named after the local folder, e.g. `/home/user/NextCloud` becomes
/// `/NextCloud`. An explicit `/` keeps the account-root mapping (`""`); any
/// other value is normalized as typed.
pub fn remote_path_for(local_root: &str, remote_text: &str) -> Result<String, ConfigError> {
    let text = remote_text.trim();
    if text.is_empty() {
        let expanded = expanduser(local_root);
        let name = expanded
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        return normalize_remote_path(&format!("/{name}"));
    }
    normalize_remote_path(text)
}

/// Validate an exclusion pattern (mirror of `exclusions.validate_pattern`).
pub fn validate_pattern(pattern: &str) -> Result<String, ConfigError> {
    let candidate = pattern.trim();
    if candidate.is_empty() {
        return Err(ConfigError::new("Pattern cannot be empty."));
    }
    if candidate.contains('/') || candidate.contains('\\') || candidate.contains("..") {
        return Err(ConfigError::new(
            "Folder and path patterns are not supported.",
        ));
    }
    if matches!(candidate, "*" | ".*" | "*.*") {
        return Err(ConfigError::new(
            "This pattern is too broad and could hide user files.",
        ));
    }
    if candidate.contains('\0') || candidate.len() > 255 {
        return Err(ConfigError::new("Pattern is invalid or too long."));
    }
    Ok(candidate.to_string())
}

/// Validate and normalize a raw JSON document into the v6 model.
pub fn validate_config(value: Value) -> Result<Config, ConfigError> {
    let mut data = value
        .as_object()
        .cloned()
        .ok_or_else(|| ConfigError::new("Configuration root must be an object."))?;

    let version = match data.get("schema_version") {
        // Absent means legacy v1, which the migrations handle.
        None | Some(Value::Null) => 1,
        // Present but not a clean positive integer is corrupt, not v1
        // (issue #137): running the v1 migrations over such data would
        // misread it.
        Some(Value::Number(number)) => match number.as_i64() {
            Some(version) if version >= 1 => version,
            _ => {
                return Err(ConfigError::new(
                    "Configuration schema_version is not a valid integer.",
                ))
            }
        },
        Some(_) => {
            return Err(ConfigError::new(
                "Configuration schema_version is not a valid integer.",
            ))
        }
    };
    if version > SCHEMA_VERSION as i64 {
        return Err(ConfigError::with_values(
            "Configuration schema {version} is newer than this application supports.",
            vec![("{version}", version.to_string())],
        ));
    }

    migrate_to_v3(&mut data);
    migrate_to_v5(&mut data);
    migrate_to_v6(&mut data);
    migrate_to_v7(&mut data);
    data.insert("schema_version".to_string(), Value::from(SCHEMA_VERSION));

    let mut accounts = Vec::new();
    if let Some(Value::Array(raw_accounts)) = data.get("accounts") {
        for account in raw_accounts {
            accounts.push(validate_account(account)?);
        }
    }

    let general = validate_general(data.get("general"));
    let logging = validate_logging(data.get("logging"))?;
    let network = validate_network(data.get("network"))?;

    Ok(Config {
        schema_version: SCHEMA_VERSION,
        accounts,
        general,
        logging,
        network,
    })
}

const OVERLAP: &str =
    "{folder} and {other} are the same local folder, or one contains the other. Choose separate folders.";
/// The same, about a file being imported: there is no folder to choose there,
/// and the copy an import keeps may have overlaps it was allowed to have.
const OVERLAP_IN_FILE: &str =
    "{folder} and {other} are the same local folder, or one contains the other. Edit the file so that they are separate folders, then import it again.";

/// Read an exported configuration, from this version or an older one.
///
/// Unlike [`validate_config`], which fills in whatever is missing, this refuses
/// a file that does not look like an export (issue #398), and folders that
/// could not be added one by one (issue #428).
pub fn parse_export(content: &[u8]) -> Result<Config, ConfigError> {
    let foreign = || ConfigError::new("This file is not a NextSync configuration.");
    let value: Value = serde_json::from_slice(content).map_err(|_| foreign())?;
    let version = value
        .get("schema_version")
        .and_then(Value::as_i64)
        .ok_or_else(foreign)?;
    let has_accounts = match value.get("accounts") {
        Some(accounts) => accounts.is_array(),
        None => version <= 2 && value.get("account").is_some_and(Value::is_object),
    };
    if !has_accounts {
        return Err(foreign());
    }
    let config = validate_config(value).map_err(in_file)?;
    let mut ids = HashSet::new();
    if !config
        .accounts
        .iter()
        .all(|account| ids.insert(&account.id))
    {
        return Err(ConfigError::new(
            "An account with the same server and username already exists.",
        ));
    }
    match first_overlap(&config.accounts) {
        Some(error) => Err(in_file(error)),
        None => Ok(config),
    }
}

fn in_file(mut error: ConfigError) -> ConfigError {
    if error.message == OVERLAP {
        error.message = OVERLAP_IN_FILE.to_string();
    }
    error
}

/// Default local sync root (`$HOME/NextCloud`), as in `util/paths.py`.
pub fn default_sync_root() -> PathBuf {
    home_dir().join("NextCloud")
}

/// Default local sync root for an account of `provider` (issue #331).
///
/// Nextcloud keeps `$HOME/NextCloud`, the name of its own desktop client.
/// OpenCloud accounts start from the user's documents folder instead, whose
/// name follows the localized XDG layout (`Documentos` on a Spanish system,
/// `Documents` otherwise).
pub fn default_sync_root_for(provider: Provider) -> PathBuf {
    match provider {
        Provider::Nextcloud => default_sync_root(),
        Provider::OpenCloud => home_dir().join(documents_dir_name()),
    }
}

/// Name of the documents folder under `$HOME`, preferring the one that
/// exists so the default points at a real directory.
fn documents_dir_name() -> &'static str {
    let home = home_dir();
    if home.join("Documentos").is_dir() {
        "Documentos"
    } else {
        "Documents"
    }
}

/// Resolve `~`-prefixed paths against `$HOME` (no `~user` support).
pub fn expanduser(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(path)
}

/// Default settings file location (`$XDG_CONFIG_HOME/nextsync/settings.json`).
pub fn default_config_path() -> Result<PathBuf, ConfigError> {
    let base = match env::var_os("XDG_CONFIG_HOME") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => home_dir().join(".config"),
    };
    Ok(base.join("nextsync").join("settings.json"))
}

/// Ensure a directory exists with 0700 permissions.
pub fn ensure_private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    builder.mode(0o700);
    builder.create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Reads and writes the settings file atomically with 0600 permissions.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    /// Create a store for the default settings location.
    pub fn new() -> Result<Self, ConfigError> {
        Ok(Self {
            path: default_config_path()?,
        })
    }

    /// Create a store for an explicit path (used by tests).
    pub fn with_path(path: PathBuf) -> Self {
        Self { path }
    }

    /// The settings file path this store operates on.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load and validate the settings file, falling back to defaults when the
    /// file does not exist.
    pub fn load(&self) -> Result<Config, ConfigError> {
        if !self.path.exists() {
            return validate_config(Value::Object(Map::new()));
        }
        let text = fs::read_to_string(&self.path)
            .map_err(|error| file_error("Could not load {path}: {error}", &self.path, error))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| file_error("Could not load {path}: {error}", &self.path, error))?;
        validate_config(value)
    }

    /// Atomically write the configuration (tmp file + rename, mode 0600).
    pub fn save(&self, config: &Config) -> Result<(), ConfigError> {
        let mut payload = config.clone();
        payload.schema_version = SCHEMA_VERSION;
        let content = serde_json::to_string_pretty(&payload).map_err(|error| {
            ConfigError::new(format!("Could not serialize configuration: {error}"))
        })? + "\n";
        write_private(&self.path, content.as_bytes())
    }

    /// Where [`ConfigStore::import`] leaves the configuration it replaces.
    /// There is only one, the last.
    pub fn backup_path(&self) -> PathBuf {
        let mut name = self.path.as_os_str().to_os_string();
        name.push(".backup");
        PathBuf::from(name)
    }

    /// Copy the settings file as it is, even if it does not load.
    fn back_up(&self) -> Result<(), ConfigError> {
        match fs::read(&self.path) {
            Ok(content) => write_private(&self.backup_path(), &content),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(file_error(
                "Could not load {path}: {error}",
                &self.path,
                error,
            )),
        }
    }

    /// Add a validated account, persisting immediately. The account is
    /// re-validated and normalized (server URL, login name, folder
    /// fingerprints) exactly like a freshly loaded file, mirroring the Python
    /// `add_account` which runs `_validate_account`. Returns the account id.
    pub fn add_account(&self, account: &AccountConfig) -> Result<String, ConfigError> {
        let value = serde_json::to_value(account)
            .map_err(|error| ConfigError::new(format!("Could not serialize account: {error}")))?;
        let validated = validate_account(&value)?;
        let mut config = self.load()?;
        if config.accounts.iter().any(|item| item.id == validated.id) {
            return Err(ConfigError::new(
                "An account with the same server and username already exists.",
            ));
        }
        let mut taken = config.accounts.clone();
        for folder in &validated.folders {
            require_separate(local_roots(&taken), &folder.local_root)?;
            taken.push(AccountConfig {
                folders: vec![folder.clone()],
                ..AccountConfig::default()
            });
        }
        for folder in &validated.folders {
            set_aside_unidentified_journal(&folder.local_root)?;
        }
        let id = validated.id.clone();
        config.accounts.push(validated);
        self.save(&config)?;
        Ok(id)
    }

    /// Fail when a folder of any account is `local_root`, is inside it or
    /// contains it.
    pub fn check_local_root_free(&self, local_root: &str) -> Result<(), ConfigError> {
        require_separate(local_roots(&self.load()?.accounts), local_root)
    }

    /// The configured folder, in any account, that shares files with
    /// `local_root`.
    pub fn folder_overlapping(&self, local_root: &str) -> Result<Option<String>, ConfigError> {
        let accounts = self.load()?.accounts;
        Ok(overlapping(local_roots(&accounts), local_root).map(str::to_string))
    }

    /// Whether several folders synchronize `local_root`. Settings written
    /// before adding one was checked may say so (issue #371).
    pub fn is_configured_twice(&self, local_root: &str) -> Result<bool, ConfigError> {
        Ok(folders_on(&self.load()?.accounts, local_root) > 1)
    }

    /// Replace the whole configuration with an imported one, keeping a copy of
    /// the current file. The folders that are not configured here yet are being
    /// added and the ones that are not in the import are being removed: their
    /// journals get the same treatment as in [`ConfigStore::add_folder`] and
    /// [`ConfigStore::remove_folder`].
    pub fn import(&self, imported: &Config) -> Result<(), ConfigError> {
        let current = self.load();
        let mut imported = imported.clone();
        if let Ok(current) = &current {
            keep_current_folders(current, &mut imported);
        }
        let imported = &imported;
        // Importing the same file again must not lose the earlier copy.
        if current.as_ref() != Ok(imported) {
            self.back_up()?;
        }
        let current = current.unwrap_or_default();
        let known: HashSet<_> = current.accounts.iter().flat_map(folder_pairs).collect();
        for account in &imported.accounts {
            for (folder, pair) in account.folders.iter().zip(folder_pairs(account)) {
                if !known.contains(&pair) {
                    set_aside_unidentified_journal(&folder.local_root)?;
                }
            }
        }
        self.save(imported)?;
        let kept: HashSet<_> = imported.accounts.iter().flat_map(folder_pairs).collect();
        for account in &current.accounts {
            for (folder, pair) in account.folders.iter().zip(folder_pairs(account)) {
                if !kept.contains(&pair) {
                    set_aside_journal(&folder.local_root);
                }
            }
        }
        Ok(())
    }

    /// Remove an account by id, returning `false` when it did not exist.
    pub fn remove_account(&self, account_id: &str) -> Result<bool, ConfigError> {
        let mut config = self.load()?;
        let (removed, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut config.accounts)
            .into_iter()
            .partition(|item| item.id == account_id);
        if removed.is_empty() {
            return Ok(false);
        }
        config.accounts = kept;
        self.save(&config)?;
        for account in &removed {
            native_engine::user_id::forget(&account.server_url, &account.login_name);
        }
        for folder in removed.iter().flat_map(|account| &account.folders) {
            set_aside_journal(&folder.local_root);
        }
        Ok(true)
    }

    /// Fetch one account by id.
    pub fn account(&self, account_id: &str) -> Result<Option<AccountConfig>, ConfigError> {
        let config = self.load()?;
        Ok(config
            .accounts
            .into_iter()
            .find(|item| item.id == account_id))
    }

    /// Add a folder to an account, recomputing the fingerprint over the
    /// normalized local root and remote path (mirrors the Python `add_folder`).
    pub fn add_folder(
        &self,
        account_id: &str,
        folder: &FolderConfig,
    ) -> Result<String, ConfigError> {
        let mut config = self.load()?;
        let index = config
            .accounts
            .iter()
            .position(|item| item.id == account_id)
            .ok_or_else(|| ConfigError::new("Account not found."))?;
        let root = expanduser(&folder.local_root);
        if !root.is_absolute() {
            return Err(ConfigError::new(
                "The local synchronization folder must be absolute.",
            ));
        }
        let local_root = root.to_string_lossy().into_owned();
        let remote_path = normalize_remote_path(&folder.remote_path)?;
        require_separate(local_roots(&config.accounts), &local_root)?;
        set_aside_unidentified_journal(&local_root)?;
        let account = &mut config.accounts[index];
        let id = folder_fingerprint(
            &account.server_url,
            &account.login_name,
            &local_root,
            &remote_path,
        );
        account.folders.push(FolderConfig {
            id: id.clone(),
            local_root,
            remote_path,
            space_id: folder.space_id.clone(),
            size_confirmed: folder.size_confirmed,
        });
        self.save(&config)?;
        Ok(id)
    }

    /// Remove a folder from an account, returning `false` when it (or the
    /// account) did not exist.
    pub fn remove_folder(&self, account_id: &str, folder_id: &str) -> Result<bool, ConfigError> {
        let mut config = self.load()?;
        let account = config
            .accounts
            .iter_mut()
            .find(|item| item.id == account_id);
        let Some(account) = account else {
            return Ok(false);
        };
        let (removed, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut account.folders)
            .into_iter()
            .partition(|item| item.id == folder_id);
        if removed.is_empty() {
            return Ok(false);
        }
        account.folders = kept;
        self.save(&config)?;
        for folder in &removed {
            set_aside_journal(&folder.local_root);
        }
        Ok(true)
    }

    /// Replace the stored account that matches `account.id` and persist
    /// (mirrors the Python `_sync_back` + `save` used by Settings). When the
    /// incoming account carries no id, it is recomputed from its identity.
    pub fn update_account(&self, account: &AccountConfig) -> Result<(), ConfigError> {
        let lookup_id = if account.id.is_empty() {
            account_id(&account.server_url, &account.login_name)
        } else {
            account.id.clone()
        };
        let mut config = self.load()?;
        let index = config
            .accounts
            .iter()
            .position(|item| item.id == lookup_id)
            .ok_or_else(|| ConfigError::new("Account not found."))?;
        let mut updated = account.clone();
        if updated.id.is_empty() {
            updated.id = lookup_id;
        }
        // Another server or user is another remote. A journal that does not
        // name its own would be adopted for the new one (issue #371).
        let stored = &config.accounts[index];
        if native_engine::account_identity(&stored.server_url, &stored.login_name)
            != native_engine::account_identity(&updated.server_url, &updated.login_name)
        {
            for folder in &stored.folders {
                set_aside_unidentified_journal(&folder.local_root)?;
            }
        }
        config.accounts[index] = updated;
        self.save(&config)?;
        Ok(())
    }
}

/// The users of the server that the folders of `account` were synchronized
/// with, as their journals say (issue #396). Reads files.
pub fn synced_users(account: &AccountConfig) -> Vec<String> {
    let identity = native_engine::account_identity(&account.server_url, &account.login_name);
    let provider = account.provider.into();
    let user_of = |folder: &FolderConfig| {
        let journal = native_engine::journal_path(&expanduser(&folder.local_root));
        native_engine::db::user_of(&journal, provider, &identity).unwrap_or_else(|error| {
            eprintln!("could not read {}: {error}", journal.display());
            None
        })
    };
    account.folders.iter().filter_map(user_of).collect()
}

/// Every configured local folder, in any account.
pub fn local_roots(accounts: &[AccountConfig]) -> impl Iterator<Item = &str> {
    accounts
        .iter()
        .flat_map(|account| &account.folders)
        .map(|folder| folder.local_root.as_str())
}

/// The first of `roots` that is `local_root`, is inside it or contains it.
/// Symlinks and trailing slashes do not make it another folder.
pub fn overlapping<'a>(
    roots: impl IntoIterator<Item = &'a str>,
    local_root: &str,
) -> Option<&'a str> {
    let wanted = canonical_sync_root(Path::new(local_root));
    roots
        .into_iter()
        .find(|root| paths_overlap(&canonical_sync_root(Path::new(root)), &wanted))
}

/// Two pairs on one local folder would share its journal, and each would read
/// the other's files as deleted (issue #371). One inside the other sends the
/// same files to two places (issue #428).
pub fn require_separate<'a>(
    roots: impl IntoIterator<Item = &'a str>,
    local_root: &str,
) -> Result<(), ConfigError> {
    match overlapping(roots, local_root) {
        Some(other) => Err(overlap_error(local_root, other)),
        None => Ok(()),
    }
}

fn overlap_error(local_root: &str, other: &str) -> ConfigError {
    ConfigError::with_values(
        OVERLAP,
        vec![
            ("{folder}", local_root.to_string()),
            ("{other}", other.to_string()),
        ],
    )
}

/// The first two configured folders that overlap. Settings written before this
/// was checked may have them: they keep working, and the user is told.
pub fn first_overlap(accounts: &[AccountConfig]) -> Option<ConfigError> {
    let roots: Vec<&str> = local_roots(accounts).collect();
    roots
        .iter()
        .enumerate()
        .find_map(|(index, root)| require_separate(roots[..index].iter().copied(), root).err())
}

/// How many configured folders, in any account, synchronize `local_root`.
fn folders_on(accounts: &[AccountConfig], local_root: &str) -> usize {
    let root = canonical_sync_root(Path::new(local_root));
    accounts
        .iter()
        .flat_map(|account| &account.folders)
        .filter(|folder| canonical_sync_root(Path::new(&folder.local_root)) == root)
        .count()
}

/// A pair that is already configured stays as it is here, however the import
/// writes it. Its deletion guard manifest and its id follow the local path as
/// written: another spelling would drop deletions waiting for an answer.
fn keep_current_folders(current: &Config, imported: &mut Config) {
    let known: Vec<_> = current
        .accounts
        .iter()
        .flat_map(|account| folder_pairs(account).into_iter().zip(&account.folders))
        .collect();
    for account in &mut imported.accounts {
        let pairs = folder_pairs(account);
        for (folder, pair) in account.folders.iter_mut().zip(pairs) {
            let mut same = known.iter().filter(|(old, _)| *old == pair);
            // Old settings may have a pair twice: the same spelling wins.
            let old = same
                .clone()
                .find(|(_, old)| old.id == folder.id)
                .or_else(|| same.next());
            if let Some((_, old)) = old {
                *folder = (*old).clone();
            }
        }
    }
}

/// What makes a folder pair, including the space its fingerprint leaves out.
/// A trailing slash or a symlink does not make it another pair.
fn folder_pairs(account: &AccountConfig) -> Vec<(String, Option<String>)> {
    account
        .folders
        .iter()
        .map(|folder| {
            let local_root = canonical_sync_root(Path::new(&folder.local_root));
            let id = folder_fingerprint(
                &account.server_url,
                &account.login_name,
                &local_root.to_string_lossy(),
                &folder.remote_path,
            );
            (id, folder.space_id.clone())
        })
        .collect()
}

/// A folder is being added: whatever journal it has without the name of its
/// remote is a leftover the engine must not read. One that has it is left to
/// the engine, which compares it (issue #371).
fn set_aside_unidentified_journal(local_root: &str) -> Result<(), ConfigError> {
    let journal = native_engine::journal_path(&expanduser(local_root));
    native_engine::db::set_aside_unidentified(&journal)
        .map(|_| ())
        .map_err(|error| {
            eprintln!("could not set aside {}: {error}", journal.display());
            ConfigError::new(
                "The previous synchronization history of this folder could not be set aside. Try again in a moment.",
            )
        })
}

/// A folder left the configuration. Best effort: a journal that stays, because
/// a run still has it open, is checked by the engine if the folder comes back.
fn set_aside_journal(local_root: &str) {
    let journal = native_engine::journal_path(&expanduser(local_root));
    if let Err(error) = native_engine::db::set_aside(&journal) {
        eprintln!("could not set aside {}: {error}", journal.display());
    }
}

/// A failure on the settings file, translatable.
fn file_error(message: &str, path: &Path, error: impl fmt::Display) -> ConfigError {
    ConfigError::with_values(
        message,
        vec![
            ("{path}", path.display().to_string()),
            ("{error}", error.to_string()),
        ],
    )
}

/// Write a file atomically (tmp file + rename), readable only by the user.
fn write_private(path: &Path, content: &[u8]) -> Result<(), ConfigError> {
    let parent = path
        .parent()
        .ok_or_else(|| ConfigError::new("Configuration path has no parent directory."))?;
    ensure_private_directory(parent).map_err(|error| {
        file_error(
            "Could not create directory for {path}: {error}",
            path,
            error,
        )
    })?;

    let temporary = temporary_path(path);
    let write_result = (|| -> io::Result<()> {
        let mut handle = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        handle.write_all(content)?;
        handle.sync_all()?;
        drop(handle);
        fs::rename(&temporary, path)?;
        // Durability: an fsync of the directory makes the rename itself
        // survive a power cut, not just the file contents (issue #136).
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(file_error("Could not save {path}: {error}", path, error));
    }
    Ok(())
}

/// Counter for unique temporary names within this process.
static TMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A unique temporary path for an atomic config write (issue #136). The
/// fixed `.tmp` suffix allowed two concurrent instances to share the same
/// staging file and interleave writes; pid + a per-process counter keeps
/// every writer on its own file.
fn temporary_path(config_path: &Path) -> PathBuf {
    let pid = std::process::id();
    let sequence = TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut name = config_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    name.push_str(&format!(".tmp-{pid}-{sequence}"));
    config_path.with_file_name(name)
}

// ---------------------------------------------------------------------------
// Schema migrations (order: v3, v5, v6), mirroring `config.py`.
// ---------------------------------------------------------------------------

/// Move a single legacy `account` into `accounts[0]` (schema v3).
fn migrate_to_v3(raw: &mut Map<String, Value>) {
    if raw.contains_key("accounts") || !raw.contains_key("account") {
        return;
    }
    let account = raw.get("account").cloned().unwrap_or(Value::Null);
    let accounts = match account {
        Value::Object(account) => {
            let sync = raw.get("sync").cloned().unwrap_or_else(default_sync_value);
            let runtime = raw
                .get("runtime")
                .cloned()
                .unwrap_or_else(default_runtime_value);
            let authentication_type = match account.get("authentication_type") {
                Some(Value::String(value)) => value.clone(),
                _ => "manual".to_string(),
            };
            vec![json!({
                "server_url": account.get("server_url").map(json_str).unwrap_or_default(),
                "login_name": account.get("login_name").map(json_str).unwrap_or_default(),
                "authentication_type": authentication_type,
                "local_root": account.get("local_root").map(json_str).unwrap_or_default(),
                "remote_path": account.get("remote_path").map(json_str).unwrap_or_default(),
                "sync": sync,
                "runtime": runtime,
            })]
        }
        _ => Vec::new(),
    };
    raw.insert("accounts".to_string(), Value::Array(accounts));
    raw.remove("account");
    raw.remove("sync");
    raw.remove("runtime");
}

/// Drop the safety-subsystem fields introduced in schema v3/v4 (schema v5).
fn migrate_to_v5(raw: &mut Map<String, Value>) {
    if let Some(Value::Array(accounts)) = raw.get_mut("accounts") {
        for account in accounts {
            if let Value::Object(map) = account {
                map.remove("safety");
                for key in DROP_SAFETY_KEYS {
                    map.remove(key);
                }
            }
        }
    }
    raw.remove("safety");
    for key in DROP_SAFETY_KEYS {
        raw.remove(key);
    }
}

/// Move the single `local_root`/`remote_path` pair into `folders[0]` and
/// compute every account id (schema v6).
fn migrate_to_v6(raw: &mut Map<String, Value>) {
    let accounts = match raw.get("accounts").cloned() {
        Some(Value::Array(accounts)) => accounts,
        _ => Vec::new(),
    };
    let migrated: Vec<Value> = accounts
        .into_iter()
        .map(|account| {
            let Value::Object(mut map) = account else {
                return account;
            };
            let folders_empty = match map.get("folders") {
                None | Some(Value::Null) => true,
                Some(Value::Array(folders)) => folders.is_empty(),
                _ => false,
            };
            let has_local_root = map.get("local_root").is_some_and(json_truthy);
            if folders_empty && has_local_root {
                map.insert(
                    "folders".to_string(),
                    json!([{
                        "local_root": map.get("local_root").map(json_str).unwrap_or_default(),
                        "remote_path": map.get("remote_path").map(json_str).unwrap_or_default(),
                    }]),
                );
            }
            map.remove("local_root");
            map.remove("remote_path");
            let server_url = map.get("server_url").map(json_str).unwrap_or_default();
            let login_name = map.get("login_name").map(json_str).unwrap_or_default();
            map.insert(
                "id".to_string(),
                Value::String(account_id(&server_url, &login_name)),
            );
            Value::Object(map)
        })
        .collect();
    raw.insert("accounts".to_string(), Value::Array(migrated));
}

/// Add the account `provider` and the folder `space_id` (schema v7).
///
/// This is a metadata-only migration: legacy files carry neither key, and both
/// default at validation time (`Provider` defaults to `Nextcloud`, `space_id`
/// to `None`). The step exists to mark the version bump in the same place as
/// the other migrations.
fn migrate_to_v7(raw: &mut Map<String, Value>) {
    let _ = raw;
}

// ---------------------------------------------------------------------------
// Per-section validators, mirroring `config.py`.
// ---------------------------------------------------------------------------

fn validate_account(raw: &Value) -> Result<AccountConfig, ConfigError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| ConfigError::new("Account configuration is invalid."))?;

    let server_url =
        normalize_server_url(&obj.get("server_url").map(json_str).unwrap_or_default())?;
    let login_name = obj
        .get("login_name")
        .map(json_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if login_name.is_empty() {
        return Err(ConfigError::new("Account username is missing."));
    }
    let authentication_type = match obj.get("authentication_type") {
        Some(Value::String(value)) => value.clone(),
        _ => "manual".to_string(),
    };

    let mut folders = Vec::new();
    let mut seen = HashSet::new();
    for folder in obj
        .get("folders")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let folder = validate_folder(&server_url, &login_name, folder)?;
        if !seen.insert(folder.id.clone()) {
            return Err(overlap_error(&folder.local_root, &folder.local_root));
        }
        folders.push(folder);
    }

    let provider = match obj.get("provider") {
        Some(Value::String(value)) => Provider::from_str(value).unwrap_or_default(),
        _ => Provider::default(),
    };
    let sync = validate_sync(obj.get("sync"))?;
    let delete_guard = validate_delete_guard(obj.get("delete_guard"))?;
    let runtime = validate_runtime(obj.get("runtime"));
    let id = account_id(&server_url, &login_name);

    Ok(AccountConfig {
        id,
        server_url,
        login_name,
        authentication_type,
        provider,
        folders,
        sync,
        delete_guard,
        runtime,
        custom_proxy: match obj.get("custom_proxy") {
            Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        },
        trust_invalid_certificates: get_bool(obj, "trust_invalid_certificates", false),
    })
}

fn validate_folder(
    server_url: &str,
    login_name: &str,
    raw: &Value,
) -> Result<FolderConfig, ConfigError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| ConfigError::new("Folder configuration is invalid."))?;
    let local_root_default = default_sync_root().to_string_lossy().into_owned();
    let root = expanduser(
        &obj.get("local_root")
            .map(json_str)
            .unwrap_or(local_root_default),
    );
    if !root.is_absolute() {
        return Err(ConfigError::new(
            "The local synchronization folder must be absolute.",
        ));
    }
    let local_root = root.to_string_lossy().into_owned();
    let remote_path =
        normalize_remote_path(&obj.get("remote_path").map(json_str).unwrap_or_default())?;
    let space_id = match obj.get("space_id") {
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.trim().to_string()),
        _ => None,
    };
    let size_confirmed = get_bool(obj, "size_confirmed", false);
    let id = folder_fingerprint(server_url, login_name, &local_root, &remote_path);
    Ok(FolderConfig {
        id,
        local_root,
        remote_path,
        space_id,
        size_confirmed,
    })
}

fn validate_sync(raw: Option<&Value>) -> Result<SyncConfig, ConfigError> {
    let mut merged = serde_json::to_value(SyncConfig::default()).expect("sync defaults serialize");
    if let Some(incoming) = raw {
        merged = deep_merge(&merged, incoming);
    }
    let obj = merged.as_object().expect("sync defaults are an object");

    let local_interval_minutes = read_int_value(
        obj,
        "local_interval_minutes",
        5,
        1,
        1440,
        "Invalid setting: local_interval_minutes",
        "local_interval_minutes must be between 1 and 1440.",
    )?;
    let remote_interval_minutes = read_int_value(
        obj,
        "remote_interval_minutes",
        10,
        1,
        1440,
        "Invalid setting: remote_interval_minutes",
        "remote_interval_minutes must be between 1 and 1440.",
    )?;
    let max_sync_retries = read_int_value(
        obj,
        "max_sync_retries",
        3,
        1,
        10,
        "Invalid setting: max_sync_retries",
        "max_sync_retries must be between 1 and 10.",
    )?;

    let exclude_patterns = match merged.get("exclude_patterns") {
        Some(Value::Array(patterns)) => patterns
            .iter()
            .map(|pattern| validate_pattern(&json_str(pattern)))
            .collect::<Result<Vec<_>, _>>()?,
        _ => DEFAULT_PATTERNS.iter().map(|s| s.to_string()).collect(),
    };

    Ok(SyncConfig {
        local_inotify_enabled: get_bool(obj, "local_inotify_enabled", true),
        local_interval_enabled: get_bool(obj, "local_interval_enabled", false),
        local_interval_minutes,
        remote_push_enabled: get_bool(obj, "remote_push_enabled", true),
        remote_interval_enabled: get_bool(obj, "remote_interval_enabled", true),
        remote_interval_minutes,
        max_sync_retries,
        detailed_output: get_bool(obj, "detailed_output", true),
        exclude_patterns_enabled: get_bool(obj, "exclude_patterns_enabled", true),
        exclude_patterns,
        sync_hidden_files: get_bool(obj, "sync_hidden_files", false),
        conflict_policy: parse_conflict_policy(obj.get("conflict_policy")),
    })
}

/// Unknown or missing values fall back to keeping both copies: that is the
/// only choice that cannot lose data.
fn parse_conflict_policy(value: Option<&Value>) -> ConflictPolicy {
    match value.and_then(Value::as_str) {
        Some("keep-newest") => ConflictPolicy::KeepNewest,
        _ => ConflictPolicy::KeepBoth,
    }
}

fn validate_delete_guard(raw: Option<&Value>) -> Result<DeleteGuardConfig, ConfigError> {
    let mut merged =
        serde_json::to_value(DeleteGuardConfig::default()).expect("guard defaults serialize");
    if let Some(incoming) = raw {
        merged = deep_merge(&merged, incoming);
    }
    let obj = merged.as_object().expect("guard defaults are an object");

    let count_threshold = read_int_value(
        obj,
        "count_threshold",
        10,
        1,
        100_000,
        "Invalid deletion guard threshold.",
        "count_threshold must be between 1 and 100000.",
    )?;
    let percent_threshold = read_int_value(
        obj,
        "percent_threshold",
        20,
        1,
        100,
        "Invalid deletion guard threshold.",
        "percent_threshold must be between 1 and 100.",
    )?;

    Ok(DeleteGuardConfig {
        enabled: get_bool(obj, "enabled", true),
        count_threshold,
        percent_threshold,
    })
}

fn validate_runtime(raw: Option<&Value>) -> RuntimeConfig {
    let mut merged =
        serde_json::to_value(RuntimeConfig::default()).expect("runtime defaults serialize");
    if let Some(incoming) = raw {
        merged = deep_merge(&merged, incoming);
    }
    RuntimeConfig {
        last_successful_sync: merged
            .get("last_successful_sync")
            .and_then(Value::as_str)
            .map(str::to_string),
        last_exit_code: merged.get("last_exit_code").and_then(Value::as_i64),
        remote_etags: merged
            .get("remote_etags")
            .and_then(Value::as_object)
            .map(|object| {
                object
                    .iter()
                    .filter_map(|(key, value)| {
                        value.as_str().map(|text| (key.clone(), text.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn validate_general(raw: Option<&Value>) -> GeneralConfig {
    let mut merged = json!({ "autostart": true, "pause_on_battery": false });
    if let Some(incoming) = raw {
        merged = deep_merge(&merged, incoming);
    }
    let obj = merged.as_object().expect("general defaults are an object");
    GeneralConfig {
        autostart: get_bool(obj, "autostart", true),
        pause_on_battery: get_bool(obj, "pause_on_battery", false),
        show_notifications: get_bool(obj, "show_notifications", true),
        show_server_notifications: get_bool(obj, "show_server_notifications", false),
        size_confirm_threshold_mb: get_i64_tolerant(
            obj,
            "size_confirm_threshold_mb",
            default_size_confirm_threshold_mb(),
            0,
            1_000_000,
        ),
        quiet_hours: parse_quiet_hours(obj),
    }
}

fn validate_logging(raw: Option<&Value>) -> Result<LoggingConfig, ConfigError> {
    let mut merged = json!({ "save_logs": true, "retention_days": 30 });
    if let Some(incoming) = raw {
        merged = deep_merge(&merged, incoming);
    }
    let obj = merged.as_object().expect("logging defaults are an object");
    let retention_days = read_int_value(
        obj,
        "retention_days",
        30,
        1,
        365,
        "Invalid setting: retention_days",
        "retention_days must be between 1 and 365.",
    )?;
    Ok(LoggingConfig {
        save_logs: get_bool(obj, "save_logs", true),
        retention_days,
    })
}

fn validate_network(raw: Option<&Value>) -> Result<NetworkConfig, ConfigError> {
    let mut merged = json!({ "custom_proxy": Value::Null, "trust_invalid_certificates": false });
    if let Some(incoming) = raw {
        merged = deep_merge(&merged, incoming);
    }
    let proxy = merged.get("custom_proxy").cloned().unwrap_or(Value::Null);
    let custom_proxy = if json_truthy(&proxy) {
        let text = json_str(&proxy);
        validate_proxy_url(&text)?;
        Some(text)
    } else {
        None
    };
    let obj = merged.as_object().expect("network defaults are an object");
    Ok(NetworkConfig {
        custom_proxy,
        trust_invalid_certificates: get_bool(obj, "trust_invalid_certificates", false),
        allowed_ssids: match obj.get("allowed_ssids") {
            Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        },
    })
}

fn validate_proxy_url(value: &str) -> Result<(), ConfigError> {
    let (scheme, netloc, _) = split_url(value.trim());
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") || netloc.is_empty() || has_credentials(&netloc)
    {
        return Err(ConfigError::new(
            "The custom proxy must be an HTTP(S) URL without embedded credentials.",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Small helpers.
// ---------------------------------------------------------------------------

/// Split an URL into `(scheme, netloc, path)` approximating `urllib.parse.urlsplit`
/// for http/https inputs: netloc runs to the first `/`, `?` or `#`.
fn split_url(value: &str) -> (String, String, String) {
    let (scheme, rest) = match value.find("://") {
        Some(idx) => (value[..idx].to_string(), &value[idx + 3..]),
        None => (String::new(), value),
    };
    let (netloc, tail) = match rest.find(&['/', '?', '#'][..]) {
        Some(idx) => (rest[..idx].to_string(), &rest[idx..]),
        None => (rest.to_string(), ""),
    };
    let path = match tail.find(&['?', '#'][..]) {
        Some(idx) => &tail[..idx],
        None => tail,
    };
    (scheme, netloc, path.to_string())
}

/// Whether the netloc embeds a `user[:password]@` userinfo.
fn has_credentials(netloc: &str) -> bool {
    let Some(at) = netloc.rfind('@') else {
        return false;
    };
    let userinfo = &netloc[..at];
    match userinfo.find(':') {
        Some(idx) => !userinfo[..idx].is_empty() || !userinfo[idx + 1..].is_empty(),
        None => !userinfo.is_empty(),
    }
}

/// Coerce a JSON value to a string like Python's `str(value)`.
fn json_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Python-like truthiness for JSON values.
fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_i64() != Some(0) && number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Recursive merge of `default` with `incoming` (incoming wins).
fn deep_merge(default: &Value, incoming: &Value) -> Value {
    match (default, incoming) {
        (Value::Object(base), Value::Object(extra)) => {
            let mut merged = base.clone();
            for (key, value) in extra {
                if let Some(existing) = merged.get(key) {
                    merged.insert(key.clone(), deep_merge(existing, value));
                } else {
                    merged.insert(key.clone(), value.clone());
                }
            }
            Value::Object(merged)
        }
        _ => incoming.clone(),
    }
}

/// Read a JSON number as `i64` (accepting numeric strings), validating range.
fn read_int_value(
    obj: &Map<String, Value>,
    key: &str,
    default: i64,
    lower: i64,
    upper: i64,
    invalid_message: &str,
    range_message: &str,
) -> Result<i64, ConfigError> {
    let Some(value) = obj.get(key) else {
        return Ok(default);
    };
    let parsed = match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|u| i64::try_from(u).ok())),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    let Some(value) = parsed else {
        return Err(ConfigError::new(invalid_message));
    };
    if value < lower || value > upper {
        return Err(ConfigError::new(range_message));
    }
    Ok(value)
}

/// Read a JSON boolean, tolerating `"true"`/`"false"` strings.
fn get_bool(obj: &Map<String, Value>, key: &str, default: bool) -> bool {
    match obj.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.to_ascii_lowercase().as_str() {
            "true" => true,
            "false" => false,
            _ => default,
        },
        _ => default,
    }
}

fn sha256_hex(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn default_sync_value() -> Value {
    serde_json::to_value(SyncConfig::default()).expect("sync defaults serialize")
}

fn default_runtime_value() -> Value {
    serde_json::to_value(RuntimeConfig::default()).expect("runtime defaults serialize")
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_sync_root_follows_the_provider() {
        assert!(super::default_sync_root_for(super::Provider::Nextcloud).ends_with("NextCloud"));
        let opencloud = super::default_sync_root_for(super::Provider::OpenCloud);
        assert!(
            opencloud.ends_with("Documentos") || opencloud.ends_with("Documents"),
            "unexpected OpenCloud default: {opencloud:?}"
        );
    }

    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    // ---- normalize_server_url -------------------------------------------------

    #[test]
    fn url_normalizes_scheme_path_and_drops_query_fragment() {
        assert_eq!(
            normalize_server_url("  HTTPS://Host.example.com/nextcloud/  ").unwrap(),
            "https://Host.example.com/nextcloud"
        );
        assert_eq!(
            normalize_server_url("http://example.com/").unwrap(),
            "http://example.com"
        );
        assert_eq!(
            normalize_server_url("https://example.com/path?query=1#frag").unwrap(),
            "https://example.com/path"
        );
        assert_eq!(
            normalize_server_url("https://example.com").unwrap(),
            "https://example.com"
        );
    }

    #[test]
    fn url_rejects_invalid_inputs() {
        for bad in [
            "example.com",
            "ftp://example.com",
            "https://",
            "",
            "https://user@example.com/",
            "https://user:pass@example.com/",
        ] {
            assert!(
                normalize_server_url(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
        let err = normalize_server_url("example.com").unwrap_err();
        assert!(err.message.contains("complete HTTP or HTTPS"));
        let err = normalize_server_url("https://user:pass@example.com").unwrap_err();
        assert!(err.message.contains("Credentials must not be included"));
    }

    // ---- normalize_remote_path ------------------------------------------------

    #[test]
    fn remote_root_is_empty_string() {
        assert_eq!(normalize_remote_path("").unwrap(), "");
        assert_eq!(normalize_remote_path("/").unwrap(), "");
    }

    #[test]
    fn remote_trailing_slash_and_dot_segments_removed() {
        assert_eq!(normalize_remote_path("/Documents/").unwrap(), "/Documents");
        assert_eq!(normalize_remote_path("/./a//b/.").unwrap(), "/a/b");
        assert_eq!(normalize_remote_path("Documents").unwrap(), "/Documents");
    }

    #[test]
    fn remote_rejects_parent_references() {
        let err = normalize_remote_path("/a/../b").unwrap_err();
        assert!(err.message.contains("parent directory references"));
    }

    #[test]
    fn remote_rejects_urls() {
        let err = normalize_remote_path("https://example.com/x").unwrap_err();
        assert!(err.message.contains("must be a path"));
    }

    #[test]
    fn remote_rejects_backslash_query_and_fragment() {
        assert!(normalize_remote_path("\\foo").is_err());
        assert!(normalize_remote_path("/a?b").is_err());
        assert!(normalize_remote_path("/a#b").is_err());
        assert!(normalize_remote_path("\0").is_err());
    }

    // ---- sync config ----------------------------------------------------------

    /// Settings written before the native engine became the only engine carry
    /// a `native_engine` key. Loading them must ignore it silently instead of
    /// failing the whole configuration.
    #[test]
    fn legacy_native_engine_key_is_ignored() {
        for legacy in [true, false] {
            let raw = serde_json::json!({
                "native_engine": legacy,
                "sync_hidden_files": true,
            });
            let sync = validate_sync(Some(&raw)).expect("legacy settings still load");
            assert!(sync.sync_hidden_files);
            let plain = validate_sync(None).expect("defaults load");
            assert_eq!(sync.max_sync_retries, plain.max_sync_retries);
        }
    }

    // ---- identities -----------------------------------------------------------

    #[test]
    fn account_id_is_deterministic_and_casefolded() {
        let a = account_id("https://cloud.example.com/nextcloud", "alice@example.com");
        let b = account_id("https://CLOUD.EXAMPLE.COM/nextcloud/", "ALICE@example.com");
        let c = account_id("https://example.com", "bob");
        assert_eq!(
            a,
            "5fcc57b6eeae77370e1f1b1a1a608d97511bab8cf29c0e02beabeb3e9a393592"
        );
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(
            a,
            account_id("https://cloud.example.com/nextcloud", "alice@example.com")
        );
    }

    #[test]
    fn account_id_matches_real_python_value() {
        assert_eq!(
            account_id("https://hub.domatix.com", "nacho@domatix.com"),
            "f4d9b6644792ad9e662e29d0acd15ce2afc779f849ba10a189d6052a125042e9"
        );
    }

    #[test]
    fn folder_fingerprint_is_deterministic() {
        let a = folder_fingerprint(
            "https://cloud.example.com",
            "alice@example.com",
            "/home/alice/NextCloud",
            "/Documents",
        );
        let b = folder_fingerprint(
            "https://cloud.example.com/",
            "alice@example.com",
            "/home/alice/NextCloud",
            "/Documents",
        );
        let c = folder_fingerprint(
            "https://cloud.example.com",
            "alice@example.com",
            "/home/alice/NextCloud",
            "",
        );
        assert_eq!(
            a,
            "5f41be4bf49f372e3885159f5e6923e8769b5d59ee64d09b1b85c8fb8ce9b0a7"
        );
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    // ---- validation -----------------------------------------------------------

    #[test]
    fn account_requires_login_name() {
        let cfg = json!({
            "schema_version": 6,
            "accounts": [{ "server_url": "https://cloud.example.com", "login_name": "" }]
        });
        let err = validate_config(cfg).unwrap_err();
        assert!(err.message.contains("Account username is missing"));
    }

    #[test]
    fn account_requires_absolute_local_root() {
        let cfg = json!({
            "schema_version": 6,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "folders": [{ "local_root": "relative/path", "remote_path": "" }]
            }]
        });
        let err = validate_config(cfg).unwrap_err();
        assert!(err.message.contains("must be absolute"));
    }

    #[test]
    fn duplicate_folder_rejected() {
        let cfg = json!({
            "schema_version": 6,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "folders": [
                    { "local_root": "/home/alice/NC", "remote_path": "/A" },
                    { "local_root": "/home/alice/NC", "remote_path": "/A" }
                ]
            }]
        });
        let err = validate_config(cfg).unwrap_err();
        assert!(err.message.contains("are the same local folder"));
    }

    #[test]
    fn sync_interval_validation() {
        let bad_minutes = json!({
            "schema_version": 6,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "sync": { "local_interval_minutes": 0 }
            }]
        });
        let err = validate_config(bad_minutes).unwrap_err();
        assert!(err
            .message
            .contains("local_interval_minutes must be between 1 and 1440"));

        let bad_retries = json!({
            "schema_version": 6,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "sync": { "max_sync_retries": 11 }
            }]
        });
        let err = validate_config(bad_retries).unwrap_err();
        assert!(err
            .message
            .contains("max_sync_retries must be between 1 and 10"));
    }

    #[test]
    fn delete_guard_validation() {
        let bad_count = json!({
            "schema_version": 6,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "delete_guard": { "count_threshold": 0 }
            }]
        });
        let err = validate_config(bad_count).unwrap_err();
        assert!(err
            .message
            .contains("count_threshold must be between 1 and 100000"));

        let bad_percent = json!({
            "schema_version": 6,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "delete_guard": { "percent_threshold": 101 }
            }]
        });
        let err = validate_config(bad_percent).unwrap_err();
        assert!(err
            .message
            .contains("percent_threshold must be between 1 and 100"));
    }

    #[test]
    fn future_schema_rejected() {
        let cfg = json!({ "schema_version": 8 });
        let err = validate_config(cfg).unwrap_err();
        assert!(err
            .to_string()
            .contains("Configuration schema 8 is newer than this application supports"));
    }

    #[test]
    fn illegible_schema_version_is_rejected_not_treated_as_v1() {
        // Issue #137: a present but unreadable schema_version must not run
        // the v1 migrations over corrupt data.
        let err = validate_config(json!({ "schema_version": "7" })).unwrap_err();
        assert!(err
            .message
            .contains("schema_version is not a valid integer"));
        let err = validate_config(json!({ "schema_version": 7.5 })).unwrap_err();
        assert!(err
            .message
            .contains("schema_version is not a valid integer"));
        let err = validate_config(json!({ "schema_version": -1 })).unwrap_err();
        assert!(err
            .message
            .contains("schema_version is not a valid integer"));
        // Absent stays the legitimate v1 default.
        assert!(validate_config(json!({})).is_ok());
    }

    #[test]
    fn retention_days_and_proxy_validation() {
        let err = validate_config(json!({ "logging": { "retention_days": 0 } })).unwrap_err();
        assert!(err
            .message
            .contains("retention_days must be between 1 and 365"));

        assert!(validate_config(json!({
            "network": { "custom_proxy": "https://proxy.example.com" }
        }))
        .is_ok());
        let err = validate_config(json!({
            "network": { "custom_proxy": "ftp://proxy.example.com" }
        }))
        .unwrap_err();
        assert!(err.message.contains("custom proxy"));
    }

    #[test]
    fn legacy_color_scheme_key_is_ignored_and_dropped() {
        // Issue #246: the theme switch was removed in v0.70.0 (#53) and the
        // field became dead. Old configs still carry it, so loading must work
        // and the key must be gone from the next save.
        let config = validate_config(json!({ "general": { "color_scheme": "banana" } })).unwrap();
        assert!(config.general.autostart);
        let saved = serde_json::to_value(&config).unwrap();
        assert!(saved["general"].get("color_scheme").is_none());
    }

    // ---- migrations -----------------------------------------------------------

    #[test]
    fn migrate_v5_to_v6_moves_local_root_into_folders() {
        let cfg = json!({
            "schema_version": 5,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "authentication_type": "manual",
                "local_root": "/home/alice/NC",
                "remote_path": "/Docs"
            }]
        });
        let config = validate_config(cfg).unwrap();
        assert_eq!(config.schema_version, 7);
        assert_eq!(config.accounts.len(), 1);
        let account = &config.accounts[0];
        assert_eq!(account.folders.len(), 1);
        assert_eq!(account.folders[0].local_root, "/home/alice/NC");
        assert_eq!(account.folders[0].remote_path, "/Docs");
        assert_eq!(
            account.folders[0].id,
            folder_fingerprint(
                "https://cloud.example.com",
                "alice",
                "/home/alice/NC",
                "/Docs"
            )
        );
        assert_eq!(account.id, account_id("https://cloud.example.com", "alice"));
    }

    #[test]
    fn migrate_v3_moves_root_account_into_accounts() {
        let cfg = json!({
            "schema_version": 3,
            "account": {
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "local_root": "/home/alice/NC",
                "remote_path": "/"
            },
            "sync": { "local_interval_minutes": 15 }
        });
        let config = validate_config(cfg).unwrap();
        let account = &config.accounts[0];
        assert_eq!(account.login_name, "alice");
        assert_eq!(account.folders[0].local_root, "/home/alice/NC");
        assert_eq!(account.folders[0].remote_path, "");
        assert_eq!(account.sync.local_interval_minutes, 15);
    }

    #[test]
    fn migrate_v6_preserves_existing_folders() {
        let cfg = json!({
            "schema_version": 6,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "local_root": "/ignored",
                "folders": [{ "local_root": "/home/alice/NC", "remote_path": "/A" }]
            }]
        });
        let config = validate_config(cfg).unwrap();
        let account = &config.accounts[0];
        assert_eq!(account.folders.len(), 1);
        assert_eq!(account.folders[0].local_root, "/home/alice/NC");
        assert_eq!(account.folders[0].remote_path, "/A");
    }

    #[test]
    fn v6_account_without_local_root_keeps_empty_folders() {
        let cfg = json!({
            "schema_version": 6,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice"
            }]
        });
        let config = validate_config(cfg).unwrap();
        assert!(config.accounts[0].folders.is_empty());
    }

    #[test]
    fn migrate_v6_to_v7_adds_provider_default() {
        let cfg = json!({
            "schema_version": 6,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice"
            }]
        });
        let config = validate_config(cfg).unwrap();
        assert_eq!(config.schema_version, 7);
        assert_eq!(config.accounts[0].provider, Provider::Nextcloud);
    }

    /// Issue #338: keeping both copies is the only choice that cannot lose
    /// data, so it stays the default.
    #[test]
    fn conflict_policy_defaults_to_keeping_both() {
        assert_eq!(
            SyncConfig::default().conflict_policy,
            ConflictPolicy::KeepBoth
        );
    }

    #[test]
    fn conflict_policy_parses_keep_newest_and_ignores_unknown_values() {
        for (raw, expected) in [
            (json!("keep-newest"), ConflictPolicy::KeepNewest),
            (json!("keep-both"), ConflictPolicy::KeepBoth),
            (json!("bogus"), ConflictPolicy::KeepBoth),
            (json!(3), ConflictPolicy::KeepBoth),
        ] {
            let cfg = validate_config(json!({
                "accounts": [{
                    "server_url": "https://cloud.example.com",
                    "login_name": "alice",
                    "sync": { "conflict_policy": raw }
                }]
            }))
            .unwrap();
            assert_eq!(cfg.accounts[0].sync.conflict_policy, expected);
        }
    }

    #[test]
    fn provider_parsed_from_account() {
        let cfg = json!({
            "schema_version": 7,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "provider": "opencloud"
            }]
        });
        let config = validate_config(cfg).unwrap();
        assert_eq!(config.accounts[0].provider, Provider::OpenCloud);
    }

    #[test]
    fn unknown_provider_falls_back_to_nextcloud() {
        let cfg = json!({
            "schema_version": 7,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "provider": "kde"
            }]
        });
        let config = validate_config(cfg).unwrap();
        assert_eq!(config.accounts[0].provider, Provider::Nextcloud);
    }

    #[test]
    fn space_id_optional_and_parsed() {
        let cfg = json!({
            "schema_version": 7,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "provider": "opencloud",
                "folders": [
                    { "local_root": "/home/alice/OC", "remote_path": "", "space_id": "space:abcd" },
                    { "local_root": "/home/alice/OC2", "remote_path": "" }
                ]
            }]
        });
        let config = validate_config(cfg).unwrap();
        let folders = &config.accounts[0].folders;
        assert_eq!(folders[0].space_id.as_deref(), Some("space:abcd"));
        assert_eq!(folders[1].space_id, None);
    }

    #[test]
    fn drop_v4_safety_fields() {
        let cfg = json!({
            "schema_version": 4,
            "safety": { "baseline": "x" },
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "local_root": "/home/alice/NC",
                "remote_path": "",
                "safety": { "baseline": "y" },
                "bootstrap_complete": true
            }]
        });
        let config = validate_config(cfg).unwrap();
        assert_eq!(config.accounts[0].folders.len(), 1);
    }

    #[test]
    fn reads_legacy_python_file_with_root_level_aliases() {
        // The Python v0.2.x also writes `account`, `folders`, `sync` and
        // `runtime` at the root level; those are ignored when reading.
        let cfg = json!({
            "schema_version": 6,
            "accounts": [{
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "authentication_type": "browser",
                "folders": [],
                "id": "old-id",
                "sync": { "max_sync_retries": 2 },
                "delete_guard": { "enabled": false, "count_threshold": 50, "percent_threshold": 30 }
            }],
            "general": { "autostart": false },
            "account": {
                "id": "old-id",
                "server_url": "https://cloud.example.com",
                "login_name": "alice",
                "local_root": "/home/alice/NC",
                "remote_path": ""
            },
            "sync": { "max_sync_retries": 99 },
            "runtime": { "last_exit_code": 1 }
        });
        let config = validate_config(cfg).unwrap();
        let account = &config.accounts[0];
        assert_eq!(account.id, account_id("https://cloud.example.com", "alice"));
        assert!(account.folders.is_empty());
        assert_eq!(account.sync.max_sync_retries, 2);
        assert!(account.sync.local_inotify_enabled);
        assert!(!config.general.autostart);
        assert!(!config.general.pause_on_battery);
        assert!(!config.general.show_server_notifications);
        assert_eq!(account.delete_guard.count_threshold, 50);
    }

    // ---- file IO --------------------------------------------------------------

    /// The new settings take the old file's place: writing over it would
    /// leave half a file if interrupted.
    #[test]
    fn a_save_replaces_the_file_instead_of_writing_over_it() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = ConfigStore::with_path(path.clone());
        let mut config = Config::default();
        store.save(&config).unwrap();
        let old = dir.path().join("old.json");
        fs::hard_link(&path, &old).unwrap();
        let before = fs::read(&old).unwrap();
        config.general.show_notifications = !config.general.show_notifications;
        store.save(&config).unwrap();
        assert_eq!(fs::read(&old).unwrap(), before);
        assert_ne!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn save_load_roundtrip_with_0600_permissions() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = ConfigStore::with_path(path.clone());

        let mut config = Config::default();
        config.general.autostart = false;
        config.accounts.push(AccountConfig {
            id: account_id("https://cloud.example.com", "alice"),
            server_url: "https://cloud.example.com".to_string(),
            login_name: "alice".to_string(),
            authentication_type: "manual".to_string(),
            provider: Provider::OpenCloud,
            folders: vec![FolderConfig {
                id: folder_fingerprint(
                    "https://cloud.example.com",
                    "alice",
                    "/home/alice/NC",
                    "/Docs",
                ),
                local_root: "/home/alice/NC".to_string(),
                remote_path: "/Docs".to_string(),
                space_id: Some("space:abcd".to_string()),
                size_confirmed: false,
            }],
            sync: SyncConfig::default(),
            delete_guard: DeleteGuardConfig::default(),
            runtime: RuntimeConfig::default(),
            custom_proxy: None,
            trust_invalid_certificates: false,
        });

        store.save(&config).unwrap();
        assert!(path.exists());

        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let loaded = store.load().unwrap();
        assert_eq!(loaded, config);

        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let obj = raw.as_object().unwrap();
        assert_eq!(obj.get("schema_version"), Some(&json!(7)));
        assert!(!obj.contains_key("account"));
        assert!(!obj.contains_key("sync"));
        assert!(!obj.contains_key("runtime"));
    }

    #[test]
    fn consecutive_saves_use_unique_temporary_names_and_leave_none_behind() {
        // Issue #136: every write stages on its own pid+counter tmp file, so
        // two writers cannot interleave on a shared settings.tmp, and the
        // rename removes the staging file.
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = ConfigStore::with_path(path.clone());
        let first = temporary_path(&path);
        let second = temporary_path(&path);
        assert_ne!(first, second);
        assert!(first.to_string_lossy().contains(".tmp-"));

        let config = Config::default();
        store.save(&config).unwrap();
        store.save(&config).unwrap();
        let leftovers = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect::<Vec<_>>();
        assert!(
            leftovers.is_empty(),
            "no staging files should remain after saves: {leftovers:?}"
        );
        assert!(path.exists());
    }

    #[test]
    fn load_missing_file_returns_defaults() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let config = store.load().unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(config.schema_version, 7);
        assert!(config.accounts.is_empty());
    }

    #[test]
    fn server_notifications_preference_roundtrips() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = ConfigStore::with_path(path.clone());

        let mut config = Config::default();
        config.general.show_server_notifications = true;
        store.save(&config).unwrap();
        let loaded = store.load().unwrap();
        assert!(loaded.general.show_server_notifications);

        // Older config files without the key keep the (off) default.
        let dir = tempdir().unwrap();
        let legacy = dir.path().join("settings.json");
        std::fs::write(&legacy, r#"{"general":{"show_notifications":true}}"#).unwrap();
        let store = ConfigStore::with_path(legacy);
        assert!(!store.load().unwrap().general.show_server_notifications);
    }

    #[test]
    fn size_confirm_threshold_roundtrips_with_a_safe_default() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = ConfigStore::with_path(path.clone());

        // Default: 500 MiB.
        assert_eq!(Config::default().general.size_confirm_threshold_mb, 500);

        let mut config = Config::default();
        config.general.size_confirm_threshold_mb = 2048;
        store.save(&config).unwrap();
        assert_eq!(
            store.load().unwrap().general.size_confirm_threshold_mb,
            2048
        );

        // Older files without the key, unparsable values and out-of-range
        // values all fall back to the default instead of failing the load.
        let dir = tempdir().unwrap();
        let legacy = dir.path().join("settings.json");
        std::fs::write(
            &legacy,
            r#"{"general":{"size_confirm_threshold_mb":"lots"}}"#,
        )
        .unwrap();
        let store = ConfigStore::with_path(legacy);
        assert_eq!(store.load().unwrap().general.size_confirm_threshold_mb, 500);

        let dir = tempdir().unwrap();
        let huge = dir.path().join("settings.json");
        std::fs::write(
            &huge,
            r#"{"general":{"size_confirm_threshold_mb":9999999999}}"#,
        )
        .unwrap();
        let store = ConfigStore::with_path(huge);
        assert_eq!(
            store.load().unwrap().general.size_confirm_threshold_mb,
            1_000_000
        );
    }

    #[test]
    fn folder_size_confirmed_roundtrips() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let account_id = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();

        let mut folder = folder_fixture("/tmp/nsync-big", "/Big");
        folder.size_confirmed = true;
        store.add_folder(&account_id, &folder).unwrap();
        let loaded = store.load().unwrap();
        let folders = &loaded
            .accounts
            .iter()
            .find(|account| account.id == account_id)
            .unwrap()
            .folders;
        assert_eq!(folders.len(), 1);
        assert!(folders[0].size_confirmed);

        // Legacy folders without the flag load as not confirmed.
        let raw = r#"{"schema_version":7,"accounts":[{"id":"a","server_url":"https://cloud.example.com","login_name":"alice","authentication_type":"manual","folders":[{"id":"f","local_root":"/tmp/nsync-legacy","remote_path":"/L"}]}]}"#;
        let dir = tempdir().unwrap();
        let legacy = dir.path().join("settings.json");
        std::fs::write(&legacy, raw).unwrap();
        let store = ConfigStore::with_path(legacy);
        let legacy_folder = &store.load().unwrap().accounts[0].folders[0];
        assert!(!legacy_folder.size_confirmed);
    }

    #[test]
    fn load_rejects_future_schema_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, json!({ "schema_version": 99 }).to_string()).unwrap();
        let store = ConfigStore::with_path(path);
        let err = store.load().unwrap_err();
        assert!(err.message.contains("newer than this application supports"));
    }

    #[test]
    fn empty_document_validates_to_defaults() {
        let config = validate_config(json!({})).unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(config.schema_version, 7);
        assert!(config.accounts.is_empty());
    }

    #[test]
    fn validate_pattern_rejects_broad_and_path_patterns() {
        for bad in ["*", ".*", "*.*", "a/b", "..foo", ""] {
            assert!(
                validate_pattern(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
        assert_eq!(validate_pattern("  *.tmp ").unwrap(), "*.tmp");
    }

    // ---- remote_path_for --------------------------------------------------

    #[test]
    fn remote_path_for_blank_uses_local_folder_name() {
        assert_eq!(
            remote_path_for("/home/user/NextCloud", "").unwrap(),
            "/NextCloud"
        );
        assert_eq!(
            remote_path_for("/home/user/NextCloud", "   ").unwrap(),
            "/NextCloud"
        );
        assert_eq!(remote_path_for("~/NextCloud", "").unwrap(), "/NextCloud");
    }

    #[test]
    fn remote_path_for_explicit_root_keeps_account_root() {
        assert_eq!(remote_path_for("/home/user/NextCloud", "/").unwrap(), "");
    }

    #[test]
    fn remote_path_for_typed_value_is_normalized() {
        assert_eq!(
            remote_path_for("/home/user/NextCloud", "Documents").unwrap(),
            "/Documents"
        );
        assert_eq!(
            remote_path_for("/home/user/NextCloud", "/Documents/").unwrap(),
            "/Documents"
        );
    }

    // ---- account mutations -------------------------------------------------

    fn account_fixture(server_url: &str, login_name: &str) -> AccountConfig {
        AccountConfig {
            id: account_id(server_url, login_name),
            server_url: server_url.to_string(),
            login_name: login_name.to_string(),
            authentication_type: "browser".to_string(),
            provider: Provider::Nextcloud,
            folders: Vec::new(),
            sync: SyncConfig::default(),
            delete_guard: DeleteGuardConfig::default(),
            runtime: RuntimeConfig::default(),
            custom_proxy: None,
            trust_invalid_certificates: false,
        }
    }

    fn folder_fixture(local_root: &str, remote_path: &str) -> FolderConfig {
        FolderConfig {
            id: "bogus-id".to_string(),
            local_root: local_root.to_string(),
            remote_path: remote_path.to_string(),
            space_id: None,
            size_confirmed: false,
        }
    }

    #[test]
    fn add_and_remove_account_round_trip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = ConfigStore::with_path(path.clone());

        let first_id = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let second_id = store
            .add_account(&account_fixture("https://work.example.com", "bob"))
            .unwrap();
        assert_ne!(first_id, second_id);
        assert_eq!(
            store.account(&first_id).unwrap().unwrap().login_name,
            "alice"
        );

        assert!(store.remove_account(&second_id).unwrap());
        assert!(store.account(&second_id).unwrap().is_none());
        assert!(!store.remove_account(&second_id).unwrap());

        let reloaded = ConfigStore::with_path(path);
        let config = reloaded.load().unwrap();
        assert_eq!(config.accounts.len(), 1);
        assert_eq!(config.accounts[0].login_name, "alice");
    }

    #[test]
    fn add_duplicate_account_is_rejected() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let err = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap_err();
        assert!(err.message.contains("same server and username"));

        let err = store
            .add_account(&account_fixture("https://cloud.example.com", "ALICE"))
            .unwrap_err();
        assert!(err.message.contains("same server and username"));
    }

    #[test]
    fn add_account_normalizes_server_url() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let id = store
            .add_account(&account_fixture("HTTPS://cloud.example.com/", "alice"))
            .unwrap();
        let stored = store.account(&id).unwrap().unwrap();
        assert_eq!(stored.server_url, "https://cloud.example.com");
    }

    #[test]
    fn account_getter_returns_none_for_missing() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        assert!(store.account("missing").unwrap().is_none());
    }

    // ---- folder mutations -------------------------------------------------

    #[test]
    fn add_and_remove_folder_idempotent() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let account_id = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();

        let first_id = store
            .add_folder(&account_id, &folder_fixture("/tmp/NextCloud", ""))
            .unwrap();
        // The id is recomputed over normalized values, ignoring the caller's.
        assert_eq!(
            first_id,
            folder_fingerprint("https://cloud.example.com", "alice", "/tmp/NextCloud", "")
        );

        let second_id = store
            .add_folder(&account_id, &folder_fixture("/tmp/Second", "Docs"))
            .unwrap();
        let account = store.account(&account_id).unwrap().unwrap();
        assert_eq!(account.folders.len(), 2);
        assert_eq!(account.folders[1].local_root, "/tmp/Second");
        assert_eq!(account.folders[1].remote_path, "/Docs");
        assert_eq!(account.folders[1].id, second_id);

        let err = store
            .add_folder(&account_id, &folder_fixture("/tmp/NextCloud", ""))
            .unwrap_err();
        assert!(err.message.contains("are the same local folder"));

        assert!(store.remove_folder(&account_id, &second_id).unwrap());
        assert_eq!(
            store.account(&account_id).unwrap().unwrap().folders.len(),
            1
        );
        assert!(!store.remove_folder(&account_id, &second_id).unwrap());
        assert!(!store.remove_folder("missing", &second_id).unwrap());
    }

    #[test]
    fn add_folder_rejects_relative_local_root_and_missing_account() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let account_id = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();

        let err = store
            .add_folder(&account_id, &folder_fixture("relative/path", ""))
            .unwrap_err();
        assert!(err.message.contains("must be absolute"));

        let err = store
            .add_folder("missing", &folder_fixture("/tmp/X", ""))
            .unwrap_err();
        assert!(err.message.contains("Account not found."));
    }

    // ---- update_account ---------------------------------------------------

    #[test]
    fn update_account_persists_changes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = ConfigStore::with_path(path.clone());
        let id = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();

        let mut account = store.account(&id).unwrap().unwrap();
        account.sync.local_interval_minutes = 42;
        account.delete_guard.enabled = false;
        account.runtime.last_exit_code = Some(7);
        store.update_account(&account).unwrap();

        let reloaded = ConfigStore::with_path(path);
        let stored = &reloaded.load().unwrap().accounts[0];
        assert_eq!(stored.sync.local_interval_minutes, 42);
        assert!(!stored.delete_guard.enabled);
        assert_eq!(stored.runtime.last_exit_code, Some(7));
        assert_eq!(stored.id, id);
    }

    #[test]
    fn update_account_missing_is_an_error() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let account = account_fixture("https://cloud.example.com", "alice");
        let err = store.update_account(&account).unwrap_err();
        assert!(err.message.contains("Account not found."));
    }

    // ---- persistence ------------------------------------------------------

    #[test]
    fn mutations_persist_across_stores() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let writer = ConfigStore::with_path(path.clone());
        let id = writer
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        writer
            .add_folder(&id, &folder_fixture("/tmp/NextCloud", ""))
            .unwrap();
        writer
            .add_folder(&id, &folder_fixture("/tmp/Docs", "/Documents"))
            .unwrap();

        let reader = ConfigStore::with_path(path);
        let config = reader.load().unwrap();
        assert_eq!(config.accounts.len(), 1);
        assert_eq!(config.accounts[0].folders.len(), 2);
        let account = reader.account(&id).unwrap().unwrap();
        assert_eq!(account.folders[1].remote_path, "/Documents");
    }

    // ---- one journal per folder (issue #371) ------------------------------

    fn journal_in(root: &Path, identity: Option<&str>) -> PathBuf {
        let path = root.join(".nextsync").join("state.db");
        let db = native_engine::StateDb::open(&path).unwrap();
        db.upsert(&native_engine::DbEntry {
            path: "a.txt".into(),
            is_dir: false,
            size: 1,
            mtime: 1,
            etag: "e".into(),
            fileid: None,
            inode: 1,
        })
        .unwrap();
        if let Some(identity) = identity {
            db.set_meta("identity", identity).unwrap();
        }
        path
    }

    fn previous(journal: &Path) -> PathBuf {
        journal.with_file_name("state.db.previous")
    }

    /// Issue #485: a folder that is removed and added again starts over. The
    /// engine must not take that for a journal that was lost.
    #[test]
    fn removing_or_adding_a_folder_forgets_that_it_was_synchronized() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("Docs");
        let journal = journal_in(&root, Some("remote"));
        let mark = journal.with_file_name("state.db.synced");
        let store = ConfigStore::with_path(dir.path().join("config.json"));
        let id = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let folder = folder_fixture(root.to_str().unwrap(), "/Documents");
        native_engine::StateDb::mark_synced(&journal, "remote").unwrap();

        let added = store.add_folder(&id, &folder).unwrap();
        assert!(mark.is_file(), "the journal is still there");
        assert!(store.remove_folder(&id, &added).unwrap());
        assert!(!mark.exists());

        std::fs::write(&mark, "remote").unwrap();
        store.add_folder(&id, &folder).unwrap();
        assert!(!mark.exists(), "left without a journal");
    }

    #[test]
    fn a_local_folder_is_only_accepted_once() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("Docs");
        std::fs::create_dir(&root).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let root = root.to_str().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let alice = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let bob = store
            .add_account(&account_fixture("https://cloud.example.com", "bob"))
            .unwrap();
        store
            .add_folder(&alice, &folder_fixture(root, "/A"))
            .unwrap();

        for account in [&alice, &bob] {
            for spelling in [root, &format!("{root}/"), link.to_str().unwrap()] {
                let error = store
                    .add_folder(account, &folder_fixture(spelling, "/B"))
                    .expect_err(spelling);
                assert!(error.to_string().contains(root));
            }
        }
        let mut carol = account_fixture("https://cloud.example.com", "carol");
        carol.folders = vec![folder_fixture(root, "/C")];
        assert!(store.add_account(&carol).is_err());
        let other = dir.path().join("Other");
        carol.folders = vec![
            folder_fixture(other.to_str().unwrap(), "/C"),
            folder_fixture(other.to_str().unwrap(), "/D"),
        ];
        assert!(store.add_account(&carol).is_err());
        assert_eq!(store.load().unwrap().accounts.len(), 2);
    }

    #[test]
    fn a_folder_inside_or_around_another_is_refused_by_name() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("Docs");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&root, base.join("link")).unwrap();
        let root = root.to_str().unwrap();
        let store = ConfigStore::with_path(base.join("settings.json"));
        let alice = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let bob = store
            .add_account(&account_fixture("https://cloud.example.com", "bob"))
            .unwrap();
        store
            .add_folder(&alice, &folder_fixture(root, "/A"))
            .unwrap();

        // None of them exists, except the one around.
        let inside = format!("{root}/work/new");
        let linked = base.join("link/new").to_string_lossy().into_owned();
        let around = base.to_string_lossy().into_owned();
        for account in [&alice, &bob] {
            for other in [&inside, &linked, &around] {
                let error = store
                    .add_folder(account, &folder_fixture(other, "/B"))
                    .expect_err(other)
                    .to_string();
                assert!(
                    error.contains(other.as_str()) && error.contains(root),
                    "{error}"
                );
                assert!(store.check_local_root_free(other).is_err());
            }
        }
        let mut carol = account_fixture("https://cloud.example.com", "carol");
        carol.folders = vec![folder_fixture(&inside, "/C")];
        assert!(store.add_account(&carol).is_err());

        // A name that only starts the same is another folder.
        store
            .add_folder(&bob, &folder_fixture(&format!("{root}-2"), "/B"))
            .unwrap();
    }

    #[test]
    fn settings_with_overlapping_folders_still_load_and_are_reported() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let mut alice = account_fixture("https://cloud.example.com", "alice");
        alice.folders = vec![
            folder_fixture("/data/nc", "/"),
            folder_fixture("/data/other", "/Other"),
            folder_fixture("/data/nc/work", "/Work"),
        ];
        store
            .save(&Config {
                accounts: vec![alice],
                ..Config::default()
            })
            .unwrap();

        let config = store.load().unwrap();
        assert_eq!(config.accounts[0].folders.len(), 3);
        // Only an equal folder stops a sync.
        assert!(!store.is_configured_twice("/data/nc").unwrap());
        assert!(!store.is_configured_twice("/data/nc/work").unwrap());
        let overlap = first_overlap(&config.accounts).unwrap().to_string();
        assert!(overlap.starts_with("/data/nc/work and /data/nc are"));
        // And it does not get in the way of other changes.
        let id = config.accounts[0].id.clone();
        store
            .add_folder(&id, &folder_fixture("/data/third", "/Third"))
            .unwrap();
        let folder = config.accounts[0].folders[2].id.clone();
        assert!(store.remove_folder(&id, &folder).unwrap());
        assert!(first_overlap(&store.load().unwrap().accounts).is_none());
    }

    #[test]
    fn an_error_that_names_folders_is_translated() {
        crate::util::i18n::set_locale(crate::util::i18n::Locale::Spanish);
        let error = require_separate(["/data/nc"], "/data/nc/work").unwrap_err();
        let localized = error.localized();
        crate::util::i18n::reset_locale();
        assert!(localized.contains("/data/nc/work") && localized.contains("/data/nc "));
        assert_ne!(localized, error.to_string());
    }

    #[test]
    fn the_import_error_about_overlaps_is_translated() {
        use crate::util::i18n::{reset_locale, set_locale, Locale};
        let error = parse_export(&export(json!([exported_account(
            "alice",
            &["/data/nc", "/data/nc/work"]
        )])))
        .unwrap_err();
        set_locale(Locale::Spanish);
        let localized = error.localized();
        reset_locale();
        assert!(localized.contains("vuelve a importarlo"), "{localized}");
        assert!(localized.contains("/data/nc/work"), "{localized}");
    }

    #[test]
    fn adding_a_folder_sets_aside_a_journal_without_identity() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let alice = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        let (first, second) = (journal_in(&one, None), journal_in(&two, None));

        store
            .add_folder(&alice, &folder_fixture(one.to_str().unwrap(), "/A"))
            .unwrap();
        let mut bob = account_fixture("https://cloud.example.com", "bob");
        bob.folders = vec![folder_fixture(two.to_str().unwrap(), "/A")];
        store.add_account(&bob).unwrap();

        for journal in [first, second] {
            assert!(!journal.exists());
            assert!(previous(&journal).is_file());
        }
    }

    #[test]
    fn adding_a_folder_leaves_an_identified_journal_to_the_engine() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let alice = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let root = dir.path().join("one");
        let journal = journal_in(&root, Some("somewhere"));

        store
            .add_folder(&alice, &folder_fixture(root.to_str().unwrap(), "/A"))
            .unwrap();

        assert!(journal.is_file());
    }

    #[test]
    fn removing_a_folder_or_its_account_sets_the_journal_aside() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let alice = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        let folder = store
            .add_folder(&alice, &folder_fixture(one.to_str().unwrap(), "/A"))
            .unwrap();
        store
            .add_folder(&alice, &folder_fixture(two.to_str().unwrap(), "/B"))
            .unwrap();
        let first = journal_in(&one, Some("a"));
        let second = journal_in(&two, Some("b"));

        assert!(store.remove_folder(&alice, &folder).unwrap());
        assert!(!first.exists() && previous(&first).is_file());
        assert!(second.is_file());
        assert!(store.remove_account(&alice).unwrap());
        assert!(!second.exists() && previous(&second).is_file());
    }

    #[test]
    fn importing_only_sets_aside_the_journals_of_new_folders() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let alice = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        store
            .add_folder(&alice, &folder_fixture(one.to_str().unwrap(), "/A"))
            .unwrap();
        let (known, new) = (journal_in(&one, None), journal_in(&two, None));
        let mut config = store.load().unwrap();
        config.accounts[0]
            .folders
            .push(folder_fixture(two.to_str().unwrap(), "/B"));

        store.import(&config).unwrap();

        assert!(known.is_file());
        assert!(!new.exists() && previous(&new).is_file());
        assert_eq!(store.load().unwrap().accounts[0].folders.len(), 2);
    }

    /// Issue #496: settings saved while the switch existed still load.
    #[test]
    fn a_retired_network_setting_is_dropped_and_nothing_else_is() {
        let dir = tempdir().unwrap();
        let old = json!({
            "schema_version": SCHEMA_VERSION,
            "accounts": [exported_account("alice", &["/a"])],
            "network": {
                "custom_proxy": "https://proxy.example.com",
                "trust_invalid_certificates": true,
                "reduce_transfer_impact": true,
                "allowed_ssids": "HomeNet",
            },
        })
        .to_string();
        let kept = |config: &Config| {
            assert_eq!(config.accounts[0].login_name, "alice");
            assert_eq!(config.accounts[0].folders[0].local_root, "/a");
            assert_eq!(
                config.network.custom_proxy.as_deref(),
                Some("https://proxy.example.com")
            );
            assert!(config.network.trust_invalid_certificates);
            assert_eq!(config.network.allowed_ssids.as_deref(), Some("HomeNet"));
        };

        let path = dir.path().join("settings.json");
        std::fs::write(&path, &old).unwrap();
        let store = ConfigStore::with_path(path.clone());
        let loaded = store.load().unwrap();
        kept(&loaded);
        store.save(&loaded).unwrap();
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains("reduce_transfer_impact"));

        let target = ConfigStore::with_path(dir.path().join("imported.json"));
        target
            .import(&parse_export(old.as_bytes()).unwrap())
            .unwrap();
        let imported = target.load().unwrap();
        kept(&imported);
        assert!(!serde_json::to_string(&imported)
            .unwrap()
            .contains("reduce_transfer_impact"));
    }

    // ---- importing (issue #398) -------------------------------------------

    fn export(accounts: Value) -> Vec<u8> {
        json!({"schema_version": SCHEMA_VERSION, "accounts": accounts})
            .to_string()
            .into_bytes()
    }

    fn exported_account(login: &str, roots: &[&str]) -> Value {
        let folders: Vec<Value> = roots
            .iter()
            .enumerate()
            .map(|(index, root)| json!({"local_root": root, "remote_path": format!("/{index}")}))
            .collect();
        json!({
            "server_url": "https://cloud.example.com",
            "login_name": login,
            "folders": folders,
        })
    }

    #[test]
    fn a_file_that_is_not_an_export_is_refused() {
        for content in [
            "",
            "[]",
            "{}",
            r#"{"name": "package", "version": "1.0.0"}"#,
            r#"{"accounts": []}"#,
            r#"{"schema_version": 7}"#,
            r#"{"schema_version": 7, "accounts": {}}"#,
            r#"{"schema_version": 7, "account": {"login_name": "alice"}}"#,
            r#"{"schema_version": 2, "account": null}"#,
            r#"{"schema_version": "7", "accounts": []}"#,
        ] {
            let error = parse_export(content.as_bytes()).expect_err(content);
            assert_eq!(
                error.message, "This file is not a NextSync configuration.",
                "{content}"
            );
        }
        let newer = parse_export(br#"{"schema_version": 99, "accounts": []}"#).unwrap_err();
        assert!(newer.to_string().contains("99"));
    }

    #[test]
    fn exports_of_every_schema_are_migrated() {
        let current = parse_export(&export(json!([exported_account("alice", &["/a"])]))).unwrap();
        assert_eq!(current.accounts[0].folders.len(), 1);

        for version in [1, 2] {
            let old = json!({
                "schema_version": version,
                "account": {
                    "server_url": "https://cloud.example.com",
                    "login_name": "alice",
                    "local_root": "/a",
                    "remote_path": "/0",
                },
            });
            let config = parse_export(old.to_string().as_bytes()).unwrap();
            assert_eq!(config.schema_version, SCHEMA_VERSION);
            assert_eq!(config.accounts.len(), 1, "schema {version}");
            assert_eq!(config.accounts[0].folders[0].local_root, "/a");
        }
        let config = Config {
            accounts: current.accounts.clone(),
            ..Config::default()
        };
        let text = serde_json::to_vec_pretty(&config).unwrap();
        assert_eq!(parse_export(&text).unwrap(), config);
    }

    #[test]
    fn an_export_that_would_not_load_or_repeats_folders_is_refused() {
        let mut out_of_range = exported_account("alice", &["/a"]);
        out_of_range["sync"] = json!({"remote_interval_minutes": 0});
        assert!(parse_export(&export(json!([out_of_range]))).is_err());
        let alice = exported_account("alice", &[]);
        assert!(parse_export(&export(json!([alice, alice]))).is_err());

        for accounts in [
            json!([exported_account("alice", &["/data/nc", "/data/nc"])]),
            json!([
                exported_account("alice", &["/data/nc"]),
                exported_account("bob", &["/data/nc"])
            ]),
            json!([
                exported_account("alice", &["/data/nc/work"]),
                exported_account("bob", &["/data/nc"])
            ]),
        ] {
            let error = parse_export(&export(accounts)).unwrap_err().to_string();
            assert!(error.contains("/data/nc"), "{error}");
            assert!(error.contains("Edit the file"), "{error}");
        }
        let mut same_pair = exported_account("alice", &["/data/nc"]);
        let folder = same_pair["folders"][0].clone();
        same_pair["folders"].as_array_mut().unwrap().push(folder);
        let error = parse_export(&export(json!([same_pair]))).unwrap_err();
        assert!(error.to_string().contains("/data/nc"));
        assert!(error.to_string().contains("Edit the file"), "{error}");
    }

    #[test]
    fn importing_keeps_one_private_copy_of_the_replaced_settings() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = ConfigStore::with_path(path.clone());
        let imported =
            |login: &str| parse_export(&export(json!([exported_account(login, &[])]))).unwrap();
        // Nothing to copy yet.
        store.import(&imported("alice")).unwrap();
        assert!(!store.backup_path().exists());

        let first = std::fs::read(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        store.import(&imported("bob")).unwrap();
        // The same file again: there is nothing new to lose.
        store.import(&imported("bob")).unwrap();
        assert_eq!(std::fs::read(store.backup_path()).unwrap(), first);
        for file in [&path, &store.backup_path()] {
            let mode = std::fs::metadata(file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Even one that does not load is worth a copy.
        std::fs::write(&path, "{broken").unwrap();
        store.import(&imported("carol")).unwrap();
        assert_eq!(std::fs::read(store.backup_path()).unwrap(), b"{broken");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn importing_sets_aside_the_journals_of_the_folders_it_drops() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let alice = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        for root in [&one, &two] {
            store
                .add_folder(&alice, &folder_fixture(root.to_str().unwrap(), "/A"))
                .unwrap();
        }
        let (kept, dropped) = (journal_in(&one, Some("x")), journal_in(&two, Some("x")));
        let mut config = store.load().unwrap();
        config.accounts[0].folders.pop();

        store.import(&config).unwrap();

        assert!(kept.is_file());
        assert!(!dropped.exists() && previous(&dropped).is_file());
    }

    #[test]
    fn importing_keeps_the_journal_of_a_folder_written_another_way() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let alice = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        for (root, remote) in [(&one, "/A"), (&two, "/B")] {
            store
                .add_folder(&alice, &folder_fixture(root.to_str().unwrap(), remote))
                .unwrap();
        }
        let (identified, unidentified) = (journal_in(&one, Some("x")), journal_in(&two, None));
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&two, &link).unwrap();
        let mut config = store.load().unwrap();
        config.accounts[0].folders[0].local_root = format!("{}/", one.display());
        config.accounts[0].folders[1].local_root = link.to_string_lossy().into_owned();

        store.import(&config).unwrap();

        assert!(identified.is_file() && unidentified.is_file());
        assert!(!previous(&identified).exists() && !previous(&unidentified).exists());
    }

    /// The deletion guard's manifest, the folder id and the runtime behind it
    /// follow the path as written: another spelling must not replace it.
    #[test]
    fn importing_a_folder_written_another_way_changes_nothing_of_it() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let alice = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let root = dir.path().join("one");
        std::fs::create_dir(&root).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let mut folder = folder_fixture(root.to_str().unwrap(), "/A");
        folder.size_confirmed = true;
        store.add_folder(&alice, &folder).unwrap();
        let before = store.load().unwrap();
        let original = std::fs::read(dir.path().join("settings.json")).unwrap();

        let (parent, link) = (dir.path().display(), link.display());
        for spelling in [
            format!("{parent}/one/"),
            format!("{parent}/./one"),
            format!("{parent}/one/../one"),
            link.to_string(),
        ] {
            let mut exported = before.clone();
            exported.general.autostart = !before.general.autostart;
            exported.accounts[0].folders[0] = folder_fixture(&spelling, "/A/");
            let imported = parse_export(&serde_json::to_vec(&exported).unwrap()).unwrap();
            std::fs::write(dir.path().join("settings.json"), &original).unwrap();

            store.import(&imported).unwrap();
            // The same file again must not replace the copy.
            store.import(&imported).unwrap();

            let saved = store.load().unwrap();
            assert_eq!(
                saved.accounts[0].folders, before.accounts[0].folders,
                "{spelling}"
            );
            assert_eq!(saved.general, exported.general);
            assert_eq!(std::fs::read(store.backup_path()).unwrap(), original);
        }
    }

    #[test]
    fn importing_the_same_folder_with_another_remote_is_a_new_pair() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let alice = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        let space = dir.path().join("space");
        let in_space = |id: &str| {
            let mut folder = folder_fixture(space.to_str().unwrap(), "/C");
            folder.space_id = Some(id.to_string());
            folder
        };
        for mut folder in [
            folder_fixture(one.to_str().unwrap(), "/A"),
            folder_fixture(two.to_str().unwrap(), "/B"),
            in_space("first"),
        ] {
            folder.size_confirmed = true;
            store.add_folder(&alice, &folder).unwrap();
        }
        let (identified, unidentified) = (journal_in(&one, Some("x")), journal_in(&two, None));
        let moved_space = journal_in(&space, Some("x"));
        let before = store.load().unwrap();
        let mut exported = before.clone();
        exported.accounts[0].folders = vec![
            folder_fixture(&format!("{}/", one.display()), "/Other"),
            folder_fixture(two.to_str().unwrap(), "/Another"),
            in_space("second"),
        ];
        let imported = parse_export(&serde_json::to_vec(&exported).unwrap()).unwrap();

        store.import(&imported).unwrap();

        let saved = store.load().unwrap().accounts.remove(0).folders;
        assert_eq!(saved, imported.accounts[0].folders);
        for (new, old) in saved.iter().zip(&before.accounts[0].folders) {
            assert!(!new.size_confirmed);
            // The id does not cover the space: the same folder and remote in
            // another OpenCloud space keeps it, and is a new pair all the same.
            assert_eq!(new.id == old.id, new.space_id.is_some());
        }
        for journal in [identified, unidentified, moved_space] {
            assert!(!journal.exists() && previous(&journal).is_file());
        }
    }

    /// Settings from before issue #371 may hold one folder under two spellings,
    /// each with its own state.
    #[test]
    fn an_import_does_not_swap_two_spellings_of_one_folder() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let mut alice = account_fixture("https://cloud.example.com", "alice");
        alice.folders = vec![
            folder_fixture("/data/nc", "/A"),
            folder_fixture("/data/nc/", "/A"),
        ];
        store
            .save(&Config {
                accounts: vec![alice],
                ..Config::default()
            })
            .unwrap();
        let mut imported = store.load().unwrap();
        imported.accounts[0].folders.remove(0);

        store.import(&imported).unwrap();

        assert_eq!(store.load().unwrap(), imported);
    }

    #[test]
    fn an_import_that_cannot_save_keeps_the_journals() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = ConfigStore::with_path(path.clone());
        let alice = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let root = dir.path().join("one");
        store
            .add_folder(&alice, &folder_fixture(root.to_str().unwrap(), "/A"))
            .unwrap();
        let journal = journal_in(&root, Some("x"));
        let before = store.load().unwrap();
        // Directories where `save` wants its temporary files. The backup uses
        // other names, so only the save fails.
        let next = TMP_SEQUENCE.load(Ordering::Relaxed);
        for sequence in next..next + 2000 {
            let name = format!("settings.json.tmp-{}-{sequence}", std::process::id());
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }

        let error = store.import(&Config::default()).unwrap_err();

        assert!(error.message.starts_with("Could not save "), "{error}");
        assert!(store.backup_path().is_file());
        assert_eq!(store.load().unwrap(), before);
        assert!(journal.is_file() && !previous(&journal).exists());
    }

    /// "Sign in again" with another user before the first run gave the journal
    /// its identity: the engine would adopt it for the new user.
    #[test]
    fn changing_the_login_sets_aside_a_journal_without_identity() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let id = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        for root in [&one, &two] {
            store
                .add_folder(&id, &folder_fixture(root.to_str().unwrap(), "/A"))
                .unwrap();
        }
        let (unknown, sealed) = (journal_in(&one, None), journal_in(&two, Some("a")));
        let mut account = store.account(&id).unwrap().unwrap();
        account.login_name = "bob".to_string();

        store.update_account(&account).unwrap();

        assert!(!unknown.exists(), "it would be adopted for bob");
        assert!(previous(&unknown).is_file());
        assert!(sealed.is_file(), "the engine compares this one");
    }

    #[test]
    fn updating_an_account_without_changing_the_login_keeps_its_journals() {
        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let id = store
            .add_account(&account_fixture("https://cloud.example.com", "alice"))
            .unwrap();
        let root = dir.path().join("one");
        store
            .add_folder(&id, &folder_fixture(root.to_str().unwrap(), "/A"))
            .unwrap();
        let journal = journal_in(&root, None);
        let mut account = store.account(&id).unwrap().unwrap();
        account.login_name = "Alice".to_string();
        account.server_url = "https://Cloud.example.com:443/".to_string();
        account.sync.sync_hidden_files = !account.sync.sync_hidden_files;

        store.update_account(&account).unwrap();

        assert!(journal.is_file());
    }

    /// Issue #396: "remove the account and add it again" is the way out when a
    /// login belongs to another user, so removing forgets the old user id.
    #[test]
    fn removing_an_account_forgets_its_user_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("settings.json"));
        let server = "https://forget-user-id.example.com";
        let answer = |id: &str| format!(r#"{{"ocs":{{"data":{{"id":"{id}"}}}}}}"#).into_bytes();
        let confirm = |id| {
            native_engine::user_id::confirm(
                native_engine::Provider::Nextcloud,
                server,
                "ana@example.com",
                &answer(id),
                &[],
            )
        };
        let account: AccountConfig = serde_json::from_value(serde_json::json!({
            "id": account_id(server, "ana@example.com"),
            "server_url": server,
            "login_name": "ana@example.com",
        }))
        .unwrap();
        let id = store.add_account(&account).unwrap();

        assert!(confirm("ana"));
        assert!(!confirm("eve"));
        assert!(store.remove_account(&id).unwrap());
        assert!(confirm("eve"));
    }

    /// Issue #396: right after the start, only the journals know who the login
    /// was. One of another account says nothing about this one.
    #[test]
    fn the_journals_of_an_account_say_who_its_user_is() {
        let dir = tempfile::tempdir().unwrap();
        let root = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let folders = ["mine", "old", "moved", "new"].map(
            |name| serde_json::json!({"id": name, "local_root": root(name), "remote_path": "/"}),
        );
        let account: AccountConfig = serde_json::from_value(serde_json::json!({
            "id": "a",
            "server_url": "https://cloud.example.com",
            "login_name": "ana@example.com",
            "folders": folders,
        }))
        .unwrap();
        for (name, login, user) in [
            ("mine", "ana@example.com", Some("ana")),
            ("old", "ana@example.com", None),
            ("moved", "eve@example.com", Some("eve")),
        ] {
            let journal = native_engine::journal_path(Path::new(&root(name)));
            let db = native_engine::StateDb::open(&journal).unwrap();
            let owner = native_engine::account_identity(&account.server_url, login);
            db.set_meta("identity", &format!("nextcloud\n{owner}\n/"))
                .unwrap();
            if let Some(user) = user {
                db.set_meta("user_id", user).unwrap();
            }
        }

        assert_eq!(synced_users(&account), ["ana"]);
    }
}
