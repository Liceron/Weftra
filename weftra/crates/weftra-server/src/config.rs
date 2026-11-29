//! Server configuration and the bind-safety check.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

/// Where the SQLite database lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatabaseLocation {
    /// A private in-memory database (tests, throwaway runs).
    Memory,
    /// A database file (created when missing).
    File(PathBuf),
}

/// Where the AES-256-GCM key for stored variables (and the derived JWT signing key) comes from.
#[derive(Clone, PartialEq, Eq)]
pub enum SecretKeySource {
    /// Raw 32-byte key.
    Bytes([u8; 32]),
    /// Any passphrase; the key is its SHA-256.
    Passphrase(String),
    /// A key file (64 hex chars). Created with a random key (mode 0600 on unix) when missing.
    File(PathBuf),
    /// A random key that lives only as long as the process (variables and sessions do not survive a restart).
    Ephemeral,
}

impl std::fmt::Debug for SecretKeySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretKeySource::Bytes(_) => f.write_str("Bytes(..)"),
            SecretKeySource::Passphrase(_) => f.write_str("Passphrase(..)"),
            SecretKeySource::File(p) => f.debug_tuple("File").field(p).finish(),
            SecretKeySource::Ephemeral => f.write_str("Ephemeral"),
        }
    }
}

/// `SameSite` attribute of the session cookies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    /// `Lax` (default).
    Lax,
    /// `Strict`.
    Strict,
    /// `None` (browsers require `Secure` with it).
    None,
}

impl SameSite {
    /// Parse `lax` / `strict` / `none` (case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lax" => Some(SameSite::Lax),
            "strict" => Some(SameSite::Strict),
            "none" => Some(SameSite::None),
            _ => None,
        }
    }
    /// Cookie attribute value.
    pub fn as_str(self) -> &'static str {
        match self {
            SameSite::Lax => "Lax",
            SameSite::Strict => "Strict",
            SameSite::None => "None",
        }
    }
}

/// Users, login and session settings (Langflow's `AUTO_LOGIN`, `SUPERUSER`, token lifetimes, cookies).
#[derive(Clone)]
pub struct AuthSettings {
    /// Requests without credentials run as the superuser and `/auto_login` issues sessions.
    /// `None` = on for loopback binds, off otherwise (an explicit `Some(true)` is needed on a network bind).
    pub auto_login: Option<bool>,
    /// Bootstrap superuser name (created at startup when no superuser exists).
    pub superuser: String,
    /// Bootstrap superuser password. Required when auto-login is off and no superuser exists;
    /// with auto-login on and no password a random one is generated and never shown.
    pub superuser_password: Option<String>,
    /// Access-token lifetime in seconds.
    pub access_token_ttl: i64,
    /// Refresh-token lifetime in seconds.
    pub refresh_token_ttl: i64,
    /// Users created by public sign-up are active immediately.
    pub new_user_is_active: bool,
    /// Public sign-up (`POST /api/v1/users/` without a superuser); always refused while auto-login is on.
    pub enable_signup: bool,
    /// `Secure` on the refresh cookie.
    pub refresh_secure: bool,
    /// `Secure` on the access cookie.
    pub access_secure: bool,
    /// `SameSite` of the refresh cookie.
    pub refresh_same_site: SameSite,
    /// `SameSite` of the access cookie.
    pub access_same_site: SameSite,
    /// `Domain` of the cookies.
    pub cookie_domain: Option<String>,
    /// `API_KEY_SOURCE=env`: this key (from `LANGFLOW_API_KEY`) authenticates as the superuser.
    pub env_api_key: Option<String>,
    /// bcrypt cost for new hashes (Langflow uses 12; verification accepts any cost).
    pub bcrypt_cost: u32,
    /// Failed logins allowed per username and per client address within `login_window_secs`.
    pub login_max_failures: u32,
    /// Window of the login rate limit.
    pub login_window_secs: u64,
}

impl std::fmt::Debug for AuthSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthSettings")
            .field("auto_login", &self.auto_login)
            .field("superuser", &self.superuser)
            .field("superuser_password", &self.superuser_password.as_ref().map(|_| "***"))
            .field("access_token_ttl", &self.access_token_ttl)
            .field("refresh_token_ttl", &self.refresh_token_ttl)
            .field("new_user_is_active", &self.new_user_is_active)
            .field("enable_signup", &self.enable_signup)
            .field("env_api_key", &self.env_api_key.as_ref().map(|_| "***"))
            .finish_non_exhaustive()
    }
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            auto_login: None,
            superuser: "admin".into(),
            superuser_password: None,
            access_token_ttl: 3600,
            refresh_token_ttl: 604_800,
            new_user_is_active: false,
            enable_signup: true,
            refresh_secure: false,
            access_secure: false,
            refresh_same_site: SameSite::Lax,
            access_same_site: SameSite::Lax,
            cookie_domain: None,
            env_api_key: None,
            bcrypt_cost: bcrypt::DEFAULT_COST,
            login_max_failures: 10,
            login_window_secs: 300,
        }
    }
}

/// The telemetry writer and the build-log retention (Langflow's `telemetry_writer_*`, `max_*_to_keep` and
/// `max_text_length` / `max_items_length` settings, with the same defaults). Environment variables:
/// `WEFTRA_<NAME>` or `LANGFLOW_<NAME>` with the upper-cased field name, e.g.
/// `WEFTRA_TELEMETRY_WRITER_BATCH_SIZE` / `LANGFLOW_MAX_TRANSACTIONS_TO_KEEP`.
#[derive(Debug, Clone, PartialEq)]
pub struct TelemetrySettings {
    /// Route transaction, vertex-build, span and trace writes through the batched background writer
    /// (`TELEMETRY_WRITER_ENABLED`, default on). Off: each row is written by the run as it happens.
    pub writer_enabled: bool,
    /// Rows per database transaction (`TELEMETRY_WRITER_BATCH_SIZE`, 200).
    pub batch_size: usize,
    /// Longest wait before a partial batch is written (`TELEMETRY_WRITER_FLUSH_INTERVAL_S`, 0.5 s).
    pub flush_interval: std::time::Duration,
    /// Cadence of the retention sweeper (`TELEMETRY_WRITER_CLEANUP_INTERVAL_S`, 60 s).
    pub cleanup_interval: std::time::Duration,
    /// Queue cap; beyond it the oldest rows are dropped and counted (`TELEMETRY_WRITER_MAX_QUEUE`, 100000).
    pub max_queue: usize,
    /// Longest wait for the queue to drain at shutdown, and for a reader's flush
    /// (`TELEMETRY_WRITER_SHUTDOWN_DRAIN_S`, 5 s).
    pub shutdown_drain: std::time::Duration,
    /// Transactions kept per flow (`MAX_TRANSACTIONS_TO_KEEP`, 3000).
    pub max_transactions_to_keep: i64,
    /// Vertex builds kept overall (`MAX_VERTEX_BUILDS_TO_KEEP`, 3000).
    pub max_vertex_builds_to_keep: i64,
    /// Vertex builds kept per vertex (`MAX_VERTEX_BUILDS_PER_VERTEX`, 50).
    pub max_vertex_builds_per_vertex: i64,
    /// Strings in stored build data, transactions and spans are cut to this many characters
    /// (`MAX_TEXT_LENGTH`, 6000).
    pub max_text_length: usize,
    /// Lists in stored build data, transactions and spans keep this many items (`MAX_ITEMS_LENGTH`, 1000).
    pub max_items_length: usize,
}

impl Default for TelemetrySettings {
    fn default() -> Self {
        Self {
            writer_enabled: true,
            batch_size: 200,
            flush_interval: std::time::Duration::from_millis(500),
            cleanup_interval: std::time::Duration::from_secs(60),
            max_queue: 100_000,
            shutdown_drain: std::time::Duration::from_secs(5),
            max_transactions_to_keep: 3000,
            max_vertex_builds_to_keep: 3000,
            max_vertex_builds_per_vertex: 50,
            max_text_length: 6000,
            max_items_length: 1000,
        }
    }
}

/// Everything [`crate::serve`] and [`crate::AppState::new`] need.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Bind host (IP address or `localhost`).
    pub host: String,
    /// Bind port.
    pub port: u16,
    /// Permit binding a non-loopback address.
    pub allow_network: bool,
    /// Database location.
    pub database: DatabaseLocation,
    /// Directory for uploaded files (`<dir>/v2/...` and `<dir>/<flow id>/...`).
    pub files_dir: PathBuf,
    /// Variable-encryption key source (the JWT signing key is derived from it).
    pub secret_key: SecretKeySource,
    /// Legacy single-user mode (auto-login on): require an API key on run, webhook, v2 workflow and MCP
    /// endpoints. Without auto-login every non-public route needs a principal anyway.
    pub auth_enabled: bool,
    /// Legacy mode: require an API key on `/webhook` (defaults to `auth_enabled`).
    pub webhook_auth: Option<bool>,
    /// Directory with the built web UI (served with SPA fallback when it exists).
    pub static_dir: Option<PathBuf>,
    /// Allowed CORS origins; `*` allows any. Empty disables CORS (same-origin only).
    pub cors_origins: Vec<String>,
    /// Maximum size of an uploaded file in bytes.
    pub max_upload_bytes: usize,
    /// Let `load_from_db` fields fall back to process environment variables of the same name.
    pub env_variable_fallback: bool,
    /// Users and sessions.
    pub auth: AuthSettings,
    /// Snapshots kept per flow (oldest non-retained ones are pruned).
    pub max_flow_versions: i64,
    /// Directory of starter flow JSON files served by `/starter-projects` and `/flows/basic_examples`
    /// (unset: no starters).
    pub starters_dir: Option<PathBuf>,
    /// Suspended (human-in-the-loop) jobs paused longer than this many seconds expire to `timed_out`
    /// (`WEFTRA_SUSPENDED_JOB_TTL`, default 7 days).
    pub suspended_job_ttl_secs: i64,
    /// Force every model / embedding component through this model-registry provider (`--fake-models`
    /// sets `fake`: offline demos and tests).
    pub model_override: Option<String>,
    /// Public base URL used in generated links (webhook URLs, A2A cards). Defaults to `http://<host>:<port>`.
    pub public_base_url: Option<String>,
    /// Let superusers register stdio (`command`) MCP servers (`--allow-mcp-stdio`).
    pub allow_mcp_stdio: bool,
    /// Let outbound MCP / A2A calls reach loopback, private, link-local and metadata addresses.
    pub allow_private_destinations: bool,
    /// Out-of-process component workers and opt-in Python custom components (spec 10, 2.8).
    pub workers: WorkerSettings,
    /// Telemetry writer, retention and stored-payload bounds.
    pub telemetry: TelemetrySettings,
}

/// Component worker settings (spec 10, 2.8). Everything is off by default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerSettings {
    /// External worker commands (`WEFTRA_COMPONENT_WORKERS`): program and arguments, run without a
    /// shell. Each worker's `list` result is registered at startup.
    pub commands: Vec<Vec<String>>,
    /// Run Python (Langflow / lfx) custom components (`WEFTRA_PYTHON_COMPONENTS`).
    pub python_components: bool,
    /// Interpreter of the Python worker (`WEFTRA_PYTHON`): a Python with `lfx` installed.
    pub python: PathBuf,
    /// Replace the embedded lfx worker with this command (`WEFTRA_PYTHON_WORKER`; program and arguments):
    /// a custom worker for code components speaking the same protocol. Empty = `<python> -I -c <embedded>`.
    pub python_worker: Vec<String>,
    /// Processes per worker (`WEFTRA_COMPONENT_WORKER_POOL`); `None` = min(4, CPU cores).
    pub pool_size: Option<usize>,
    /// Longest a single worker build may take (`WEFTRA_COMPONENT_WORKER_TIMEOUT`, seconds); the
    /// engine's `component_timeout` wins when it is shorter.
    pub build_timeout_secs: u64,
}

impl Default for WorkerSettings {
    fn default() -> Self {
        Self { commands: vec![], python_components: false, python: PathBuf::from("python3"), python_worker: vec![], pool_size: None, build_timeout_secs: 300 }
    }
}

impl WorkerSettings {
    /// Effective processes per worker.
    pub fn effective_pool_size(&self) -> usize {
        self.pool_size.unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(4)).max(1)
    }
    /// True when any worker is configured.
    pub fn any(&self) -> bool {
        self.python_components || !self.commands.is_empty()
    }
}

/// Split `WEFTRA_COMPONENT_WORKERS`: a JSON array (each item a command string or an argv array), or
/// commands separated by `;` / newlines. A command string is split on whitespace; single and double
/// quotes group words (no other shell syntax).
pub fn parse_worker_commands(raw: &str) -> Result<Vec<Vec<String>>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(vec![]);
    }
    let mut out = vec![];
    if raw.starts_with('[') {
        let items: Vec<serde_json::Value> = serde_json::from_str(raw).map_err(|e| format!("WEFTRA_COMPONENT_WORKERS is not a valid JSON array: {e}"))?;
        for item in items {
            let argv = match item {
                serde_json::Value::String(s) => split_command(&s)?,
                serde_json::Value::Array(a) => a.into_iter().map(|v| v.as_str().map(str::to_owned).ok_or("WEFTRA_COMPONENT_WORKERS: argv items must be strings")).collect::<Result<Vec<_>, _>>()?,
                _ => return Err("WEFTRA_COMPONENT_WORKERS: each item must be a command string or an argv array".into()),
            };
            if !argv.is_empty() {
                out.push(argv);
            }
        }
        return Ok(out);
    }
    for part in raw.split([';', '\n']) {
        let argv = split_command(part)?;
        if !argv.is_empty() {
            out.push(argv);
        }
    }
    Ok(out)
}

fn split_command(s: &str) -> Result<Vec<String>, String> {
    let mut words = vec![];
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            None => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err(format!("unterminated quote in worker command '{}'", s.trim()));
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

impl Default for ServerConfig {
    fn default() -> Self {
        let base = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join(".weftra");
        Self {
            host: "127.0.0.1".into(),
            port: 7860,
            allow_network: false,
            database: DatabaseLocation::File(base.join("weftra.db")),
            files_dir: base.join("files"),
            secret_key: SecretKeySource::File(base.join("secret.key")),
            auth_enabled: false,
            webhook_auth: None,
            static_dir: None,
            cors_origins: vec![],
            max_upload_bytes: 100 * 1024 * 1024,
            env_variable_fallback: false,
            auth: AuthSettings::default(),
            max_flow_versions: 50,
            starters_dir: None,
            suspended_job_ttl_secs: 7 * 24 * 3600,
            model_override: None,
            public_base_url: None,
            allow_mcp_stdio: false,
            allow_private_destinations: false,
            workers: WorkerSettings::default(),
            telemetry: TelemetrySettings::default(),
        }
    }
}

impl ServerConfig {
    /// In-memory database, ephemeral key, files under `files_dir`, loopback with auto-login (single-user,
    /// no credentials needed) and the minimum bcrypt cost. Used by tests and demos.
    pub fn in_memory(files_dir: PathBuf) -> Self {
        let mut c = Self { database: DatabaseLocation::Memory, files_dir, secret_key: SecretKeySource::Ephemeral, ..Self::default() };
        c.auth.bcrypt_cost = 4;
        c
    }
    /// Whether the webhook endpoint requires an API key in legacy (auto-login) mode.
    pub fn webhook_auth_enabled(&self) -> bool {
        self.webhook_auth.unwrap_or(self.auth_enabled)
    }
    /// Whether the bind host is a loopback address (unparsable hosts count as non-loopback).
    pub fn is_loopback(&self) -> bool {
        parse_host(&self.host).is_ok_and(|ip| ip.is_loopback())
    }
    /// Effective auto-login: the explicit setting, else on for loopback binds only.
    pub fn auto_login(&self) -> bool {
        self.auth.auto_login.unwrap_or_else(|| self.is_loopback())
    }
    /// Base URL for generated links (no trailing slash).
    pub fn base_url(&self) -> String {
        match &self.public_base_url {
            Some(u) if !u.trim().is_empty() => u.trim().trim_end_matches('/').to_owned(),
            _ if self.host.contains(':') => format!("http://[{}]:{}", self.host, self.port),
            _ => format!("http://{}:{}", self.host, self.port),
        }
    }
    /// The socket address to bind, or an error when it is not loopback and `allow_network` is off.
    pub fn bind_addr(&self) -> Result<SocketAddr, String> {
        validate_bind(&self.host, self.port, self.allow_network)
    }
}

fn parse_host(host: &str) -> Result<IpAddr, String> {
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    host.trim_start_matches('[').trim_end_matches(']').parse().map_err(|_| format!("host '{host}' must be an IP address or 'localhost'"))
}

/// Resolve `host:port` and refuse non-loopback addresses unless `allow_network` is set.
pub fn validate_bind(host: &str, port: u16, allow_network: bool) -> Result<SocketAddr, String> {
    let ip = parse_host(host)?;
    if !ip.is_loopback() && !allow_network {
        return Err(format!("refusing to bind to non-loopback address {ip}: pass --allow-network to expose the server (users must log in unless --auto-login is given)"));
    }
    Ok(SocketAddr::new(ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_is_allowed_and_network_is_refused() {
        assert_eq!(validate_bind("127.0.0.1", 7860, false).unwrap().to_string(), "127.0.0.1:7860");
        assert!(validate_bind("localhost", 1, false).is_ok());
        assert!(validate_bind("::1", 1, false).is_ok());
        assert!(validate_bind("0.0.0.0", 1, false).unwrap_err().contains("--allow-network"));
        assert!(validate_bind("192.168.1.5", 1, false).is_err());
        assert!(validate_bind("0.0.0.0", 1, true).is_ok());
        assert!(validate_bind("example.com", 1, true).is_err());
    }

    #[test]
    fn auto_login_defaults_to_loopback_only() {
        let mut c = ServerConfig::default();
        assert!(c.auto_login());
        c.host = "0.0.0.0".into();
        assert!(!c.auto_login(), "a network bind never gets auto-login implicitly");
        c.auth.auto_login = Some(true);
        assert!(c.auto_login());
        c.host = "127.0.0.1".into();
        c.auth.auto_login = Some(false);
        assert!(!c.auto_login());
        assert_eq!(SameSite::parse("NONE"), Some(SameSite::None));
        assert!(SameSite::parse("x").is_none());
        let dbg = format!("{:?}", AuthSettings { superuser_password: Some("hunter2".into()), ..AuthSettings::default() });
        assert!(!dbg.contains("hunter2"));
    }
}
