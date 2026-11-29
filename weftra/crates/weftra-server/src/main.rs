//! The `weftra` binary.
//!
//! Settings come from flags, then `WEFTRA_*` environment variables, then the pre-rename `NEXURA_FLOW_*`
//! names, then their Langflow aliases (`LANGFLOW_*`). Ours win when several are set; an empty value counts as
//! unset.

use std::path::PathBuf;
#[cfg(not(feature = "builtin-components"))]
use std::sync::Arc;

use clap::Parser;
#[cfg(not(feature = "builtin-components"))]
use weftra_core::ComponentRegistry;
use weftra_server::config::SameSite;
use weftra_server::{DatabaseLocation, SecretKeySource, ServerConfig, TelemetrySettings};

/// weftra: visual flow builder backend (Langflow-compatible API).
#[derive(Debug, Parser, Default)]
#[command(name = "weftra", version, about)]
struct Cli {
    /// Address to bind (IP address or `localhost`) [env: WEFTRA_HOST, LANGFLOW_HOST; default 127.0.0.1].
    #[arg(long)]
    host: Option<String>,
    /// Port to listen on [env: WEFTRA_PORT, LANGFLOW_PORT; default 7860].
    #[arg(long)]
    port: Option<u16>,
    /// SQLite database file [env: WEFTRA_DB, LANGFLOW_DATABASE_URL=sqlite:///path].
    #[arg(long)]
    db: Option<PathBuf>,
    /// Data directory: default home of the database, files and key file [env: WEFTRA_DATA_DIR, LANGFLOW_CONFIG_DIR].
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Directory with the built web UI (served with SPA fallback when it contains index.html) [env: WEFTRA_STATIC_DIR].
    #[arg(long)]
    static_dir: Option<PathBuf>,
    /// Allow binding a non-loopback address (users must then log in unless --auto-login is given).
    #[arg(long)]
    allow_network: bool,
    /// Allowed CORS origin (repeatable, `*` for any) [env: WEFTRA_CORS_ORIGINS, LANGFLOW_CORS_ORIGINS, comma separated].
    #[arg(long = "cors-origin")]
    cors_origins: Vec<String>,
    /// Legacy single-user mode only: require an API key on run, webhook, workflow and MCP endpoints.
    #[arg(long)]
    require_api_key: bool,
    /// Legacy single-user mode (auto-login, no login screen). On a network bind it needs --require-api-key.
    #[arg(long)]
    no_auth: bool,
    /// Requests without credentials run as the superuser [env: WEFTRA_AUTO_LOGIN, LANGFLOW_AUTO_LOGIN;
    /// default: on for loopback binds, off otherwise].
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    auto_login: Option<String>,
    /// Bootstrap superuser name [env: WEFTRA_SUPERUSER, LANGFLOW_SUPERUSER; default admin]. The password is
    /// only read from WEFTRA_SUPERUSER_PASSWORD / LANGFLOW_SUPERUSER_PASSWORD (never a flag).
    #[arg(long)]
    superuser: Option<String>,
    /// Directory for uploaded files [env: WEFTRA_FILES_DIR].
    #[arg(long)]
    files_dir: Option<PathBuf>,
    /// Key file for variable encryption and token signing (64 hex characters; created when missing) [env: WEFTRA_SECRET_KEY_FILE].
    #[arg(long)]
    secret_key_file: Option<PathBuf>,
    /// Directory of starter flow JSON files (`/starter-projects`, `/flows/basic_examples`) [env: WEFTRA_STARTERS_DIR].
    #[arg(long)]
    starters_dir: Option<PathBuf>,
    /// Let `load_from_db` fields fall back to environment variables [env: WEFTRA_ENV_VARIABLES, LANGFLOW_STORE_ENVIRONMENT_VARIABLES].
    #[arg(long)]
    env_variables: bool,
    /// Run every model / embedding component through the offline `fake` provider (demos, tests) [env: WEFTRA_FAKE_MODELS].
    #[arg(long)]
    fake_models: bool,
    /// Public base URL for generated links (webhook URLs, A2A cards) [env: WEFTRA_PUBLIC_URL].
    #[arg(long)]
    public_url: Option<String>,
    /// Let superusers register stdio (command) MCP servers [env: WEFTRA_ALLOW_MCP_STDIO].
    #[arg(long)]
    allow_mcp_stdio: bool,
    /// Let outbound MCP / A2A / URL calls reach loopback, private and metadata addresses [env: WEFTRA_ALLOW_PRIVATE_DESTINATIONS].
    #[arg(long)]
    allow_private_destinations: bool,
    /// External component worker command, run without a shell (repeatable) [env: WEFTRA_COMPONENT_WORKERS,
    /// `;`-separated or a JSON array]. Its components are registered at startup (spec 10, 2.8).
    #[arg(long = "component-worker")]
    component_workers: Vec<String>,
    /// Run Python (Langflow / lfx) custom components in a worker; off by default [env: WEFTRA_PYTHON_COMPONENTS].
    #[arg(long)]
    python_components: bool,
    /// Python interpreter with `lfx` installed for --python-components [env: WEFTRA_PYTHON; default python3].
    #[arg(long)]
    python: Option<PathBuf>,
    /// Processes per component worker [env: WEFTRA_COMPONENT_WORKER_POOL; default min(4, cores)].
    #[arg(long)]
    component_worker_pool: Option<usize>,
    /// Longest worker build in seconds [env: WEFTRA_COMPONENT_WORKER_TIMEOUT; default 300].
    #[arg(long)]
    component_worker_timeout: Option<u64>,
}

/// Environment lookup (injected so tests do not touch the process environment).
type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Pre-rename prefix of our variables (`NEXURA_FLOW_*`), still read after `WEFTRA_*`.
const LEGACY_PREFIX: &str = "NEXURA_FLOW_";

/// The pre-rename name of one of our variables (`WEFTRA_X` -> `NEXURA_FLOW_X`).
fn legacy(ours: &str) -> Option<String> {
    ours.strip_prefix("WEFTRA_").map(|rest| format!("{LEGACY_PREFIX}{rest}"))
}

/// Our variable, then its pre-rename `NEXURA_FLOW_*` name, then the Langflow alias; empty values count as unset.
fn var(env: Env<'_>, ours: &str, alias: Option<&str>) -> Option<String> {
    let set = |name: &str| env(name).filter(|v| !v.trim().is_empty());
    set(ours).or_else(|| legacy(ours).and_then(|l| set(&l))).or_else(|| alias.and_then(set))
}

/// True when `name` is present in the environment with an empty value.
fn set_but_empty(env: Env<'_>, name: &str) -> bool {
    env(name).is_some_and(|v| v.trim().is_empty())
}

fn parse_bool(name: &str, v: &str) -> Result<bool, String> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!("{name} must be true or false, got '{v}'")),
    }
}

fn bool_var(env: Env<'_>, ours: &str, alias: Option<&str>) -> Result<Option<bool>, String> {
    var(env, ours, alias).map(|v| parse_bool(ours, &v)).transpose()
}

fn int_var(env: Env<'_>, ours: &str, alias: Option<&str>) -> Result<Option<i64>, String> {
    var(env, ours, alias).map(|v| v.trim().parse::<i64>().map_err(|_| format!("{ours} must be an integer, got '{v}'"))).transpose()
}

/// `sqlite:///relative.db` or `sqlite:////absolute/path.db` (SQLAlchemy URL forms).
fn sqlite_url_path(url: &str) -> Result<PathBuf, String> {
    let u = url.trim();
    if let Some(rest) = u.strip_prefix("sqlite:///") {
        if rest.is_empty() || rest == ":memory:" {
            return Err("LANGFLOW_DATABASE_URL must name a database file".into());
        }
        return Ok(PathBuf::from(rest.split('?').next().unwrap_or(rest)));
    }
    if u.starts_with("postgres") {
        return Err("LANGFLOW_DATABASE_URL: Postgres is not supported yet; use sqlite (sqlite:///path/to/db)".into());
    }
    Err("LANGFLOW_DATABASE_URL: only sqlite:///path URLs are supported".into())
}

fn secs_var(env: Env<'_>, ours: &str, alias: Option<&str>) -> Result<Option<std::time::Duration>, String> {
    var(env, ours, alias)
        .map(|v| match v.trim().parse::<f64>() {
            Ok(s) if s.is_finite() && s >= 0.0 => Ok(std::time::Duration::from_secs_f64(s)),
            _ => Err(format!("{ours} must be a non-negative number of seconds, got '{v}'")),
        })
        .transpose()
}

/// The telemetry writer and retention settings: `WEFTRA_<NAME>` or Langflow's `LANGFLOW_<NAME>`.
fn telemetry_settings(env: Env<'_>) -> Result<TelemetrySettings, String> {
    let mut t = TelemetrySettings::default();
    if let Some(v) = bool_var(env, "WEFTRA_TELEMETRY_WRITER_ENABLED", Some("LANGFLOW_TELEMETRY_WRITER_ENABLED"))? {
        t.writer_enabled = v;
    }
    let count = |ours: &str, alias: &str, min: i64| -> Result<Option<i64>, String> {
        match int_var(env, ours, Some(alias))? {
            Some(n) if n < min => Err(format!("{ours} must be at least {min}, got {n}")),
            other => Ok(other),
        }
    };
    if let Some(n) = count("WEFTRA_TELEMETRY_WRITER_BATCH_SIZE", "LANGFLOW_TELEMETRY_WRITER_BATCH_SIZE", 1)? {
        t.batch_size = n as usize;
    }
    if let Some(n) = count("WEFTRA_TELEMETRY_WRITER_MAX_QUEUE", "LANGFLOW_TELEMETRY_WRITER_MAX_QUEUE", 1)? {
        t.max_queue = n as usize;
    }
    if let Some(d) = secs_var(env, "WEFTRA_TELEMETRY_WRITER_FLUSH_INTERVAL_S", Some("LANGFLOW_TELEMETRY_WRITER_FLUSH_INTERVAL_S"))? {
        t.flush_interval = d;
    }
    if let Some(d) = secs_var(env, "WEFTRA_TELEMETRY_WRITER_CLEANUP_INTERVAL_S", Some("LANGFLOW_TELEMETRY_WRITER_CLEANUP_INTERVAL_S"))? {
        t.cleanup_interval = d.max(std::time::Duration::from_secs(1));
    }
    if let Some(d) = secs_var(env, "WEFTRA_TELEMETRY_WRITER_SHUTDOWN_DRAIN_S", Some("LANGFLOW_TELEMETRY_WRITER_SHUTDOWN_DRAIN_S"))? {
        t.shutdown_drain = d;
    }
    if let Some(n) = count("WEFTRA_MAX_TRANSACTIONS_TO_KEEP", "LANGFLOW_MAX_TRANSACTIONS_TO_KEEP", 0)? {
        t.max_transactions_to_keep = n;
    }
    if let Some(n) = count("WEFTRA_MAX_VERTEX_BUILDS_TO_KEEP", "LANGFLOW_MAX_VERTEX_BUILDS_TO_KEEP", 0)? {
        t.max_vertex_builds_to_keep = n;
    }
    if let Some(n) = count("WEFTRA_MAX_VERTEX_BUILDS_PER_VERTEX", "LANGFLOW_MAX_VERTEX_BUILDS_PER_VERTEX", 0)? {
        t.max_vertex_builds_per_vertex = n;
    }
    if let Some(n) = count("WEFTRA_MAX_TEXT_LENGTH", "LANGFLOW_MAX_TEXT_LENGTH", 1)? {
        t.max_text_length = n as usize;
    }
    if let Some(n) = count("WEFTRA_MAX_ITEMS_LENGTH", "LANGFLOW_MAX_ITEMS_LENGTH", 1)? {
        t.max_items_length = n as usize;
    }
    Ok(t)
}

fn same_site(env: Env<'_>, ours: &str, alias: &str) -> Result<Option<SameSite>, String> {
    var(env, ours, Some(alias)).map(|v| SameSite::parse(&v).ok_or_else(|| format!("{ours} must be lax, strict or none"))).transpose()
}

impl Cli {
    fn into_config(self, env: Env<'_>) -> Result<ServerConfig, String> {
        let mut c = ServerConfig::default();
        let data_dir = self.data_dir.or_else(|| var(env, "WEFTRA_DATA_DIR", Some("LANGFLOW_CONFIG_DIR")).map(PathBuf::from));
        if let Some(d) = &data_dir {
            c.database = DatabaseLocation::File(d.join("weftra.db"));
            c.files_dir = d.join("files");
            c.secret_key = SecretKeySource::File(d.join("secret.key"));
        }
        c.host = self.host.or_else(|| var(env, "WEFTRA_HOST", Some("LANGFLOW_HOST"))).unwrap_or(c.host);
        c.port = match self.port {
            Some(p) => p,
            None => match var(env, "WEFTRA_PORT", Some("LANGFLOW_PORT")) {
                Some(p) => p.trim().parse().map_err(|_| format!("WEFTRA_PORT must be a port number, got '{p}'"))?,
                None => c.port,
            },
        };
        c.allow_network = self.allow_network;
        if let Some(db) = self.db.or_else(|| var(env, "WEFTRA_DB", None).map(PathBuf::from)) {
            c.database = DatabaseLocation::File(db);
        } else if let Some(url) = env("LANGFLOW_DATABASE_URL").filter(|v| !v.trim().is_empty()) {
            c.database = DatabaseLocation::File(sqlite_url_path(&url)?);
        }
        c.static_dir = self.static_dir.or_else(|| var(env, "WEFTRA_STATIC_DIR", None).map(PathBuf::from));
        c.cors_origins = if self.cors_origins.is_empty() {
            var(env, "WEFTRA_CORS_ORIGINS", Some("LANGFLOW_CORS_ORIGINS")).map(|v| v.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect()).unwrap_or_default()
        } else {
            self.cors_origins
        };
        c.auth_enabled = self.require_api_key;
        if let Some(f) = self.files_dir.or_else(|| var(env, "WEFTRA_FILES_DIR", None).map(PathBuf::from)) {
            c.files_dir = f;
        }
        // secret: passphrase (env) wins over a key file; a present-but-empty passphrase is a mistake
        let secret = var(env, "WEFTRA_SECRET_KEY", Some("LANGFLOW_SECRET_KEY"));
        if let Some(p) = secret {
            if p.chars().count() < 32 {
                eprintln!("warning: WEFTRA_SECRET_KEY is shorter than 32 characters; use a long random value");
            }
            c.secret_key = SecretKeySource::Passphrase(p);
        } else if let Some(f) = self.secret_key_file.or_else(|| var(env, "WEFTRA_SECRET_KEY_FILE", None).map(PathBuf::from)) {
            c.secret_key = SecretKeySource::File(f);
        }
        c.env_variable_fallback = self.env_variables || bool_var(env, "WEFTRA_ENV_VARIABLES", Some("LANGFLOW_STORE_ENVIRONMENT_VARIABLES"))?.unwrap_or(false);
        if let Some(mib) = int_var(env, "WEFTRA_MAX_FILE_SIZE_UPLOAD", Some("LANGFLOW_MAX_FILE_SIZE_UPLOAD"))? {
            if mib <= 0 {
                return Err("WEFTRA_MAX_FILE_SIZE_UPLOAD must be a positive number of MiB".into());
            }
            c.max_upload_bytes = (mib as usize).saturating_mul(1024 * 1024);
        }

        c.starters_dir = self.starters_dir.or_else(|| var(env, "WEFTRA_STARTERS_DIR", None).map(PathBuf::from));
        if let Some(n) = int_var(env, "WEFTRA_MAX_FLOW_VERSIONS", None)? {
            c.max_flow_versions = n.max(1);
        }
        if let Some(n) = int_var(env, "WEFTRA_SUSPENDED_JOB_TTL", None)? {
            c.suspended_job_ttl_secs = n.max(0);
        }
        if self.fake_models || bool_var(env, "WEFTRA_FAKE_MODELS", None)?.unwrap_or(false) {
            c.model_override = Some("fake".into());
        }
        c.public_base_url = self.public_url.or_else(|| var(env, "WEFTRA_PUBLIC_URL", None));
        c.allow_mcp_stdio = self.allow_mcp_stdio || bool_var(env, "WEFTRA_ALLOW_MCP_STDIO", None)?.unwrap_or(false);
        c.allow_private_destinations = self.allow_private_destinations || bool_var(env, "WEFTRA_ALLOW_PRIVATE_DESTINATIONS", None)?.unwrap_or(false);
        c.telemetry = telemetry_settings(env)?;

        // ---- component workers (spec 10, 2.8) ----
        let w = &mut c.workers;
        w.commands = if self.component_workers.is_empty() {
            var(env, "WEFTRA_COMPONENT_WORKERS", None).map(|v| weftra_server::config::parse_worker_commands(&v)).transpose()?.unwrap_or_default()
        } else {
            let mut all = vec![];
            for cmd in &self.component_workers {
                all.extend(weftra_server::config::parse_worker_commands(cmd)?);
            }
            all
        };
        w.python_components = self.python_components || bool_var(env, "WEFTRA_PYTHON_COMPONENTS", None)?.unwrap_or(false);
        if let Some(p) = self.python.or_else(|| var(env, "WEFTRA_PYTHON", None).map(PathBuf::from)) {
            w.python = p;
        }
        if let Some(cmd) = var(env, "WEFTRA_PYTHON_WORKER", None) {
            w.python_worker = weftra_server::config::parse_worker_commands(&cmd)?.into_iter().next().unwrap_or_default();
        }
        if let Some(n) = self.component_worker_pool.map(|n| n as i64).or(int_var(env, "WEFTRA_COMPONENT_WORKER_POOL", None)?) {
            if n < 1 {
                return Err("WEFTRA_COMPONENT_WORKER_POOL must be at least 1".into());
            }
            w.pool_size = Some(n as usize);
        }
        if let Some(t) = self.component_worker_timeout.map(|t| t as i64).or(int_var(env, "WEFTRA_COMPONENT_WORKER_TIMEOUT", None)?) {
            if t < 1 {
                return Err("WEFTRA_COMPONENT_WORKER_TIMEOUT must be a positive number of seconds".into());
            }
            w.build_timeout_secs = t as u64;
        }

        // ---- auth ----
        let a = &mut c.auth;
        a.auto_login = match self.auto_login {
            Some(v) => Some(parse_bool("--auto-login", &v)?),
            None => bool_var(env, "WEFTRA_AUTO_LOGIN", Some("LANGFLOW_AUTO_LOGIN"))?,
        };
        if self.no_auth {
            if a.auto_login == Some(false) {
                return Err("--no-auth contradicts --auto-login=false".into());
            }
            a.auto_login = Some(true);
            if self.allow_network && !self.require_api_key {
                return Err("--no-auth on a network bind requires --require-api-key".into());
            }
        }
        if let Some(s) = self.superuser.or_else(|| var(env, "WEFTRA_SUPERUSER", Some("LANGFLOW_SUPERUSER"))) {
            a.superuser = s.trim().to_owned();
        }
        a.superuser_password = var(env, "WEFTRA_SUPERUSER_PASSWORD", Some("LANGFLOW_SUPERUSER_PASSWORD"));
        if let Some(t) = int_var(env, "WEFTRA_ACCESS_TOKEN_EXPIRE_SECONDS", Some("LANGFLOW_ACCESS_TOKEN_EXPIRE_SECONDS"))? {
            a.access_token_ttl = t.max(60);
        }
        if let Some(t) = int_var(env, "WEFTRA_REFRESH_TOKEN_EXPIRE_SECONDS", Some("LANGFLOW_REFRESH_TOKEN_EXPIRE_SECONDS"))? {
            a.refresh_token_ttl = t.max(60);
        }
        if let Some(v) = bool_var(env, "WEFTRA_NEW_USER_IS_ACTIVE", Some("LANGFLOW_NEW_USER_IS_ACTIVE"))? {
            a.new_user_is_active = v;
        }
        if let Some(v) = bool_var(env, "WEFTRA_ENABLE_SIGNUP", Some("LANGFLOW_ENABLE_SIGNUP"))? {
            a.enable_signup = v;
        }
        if let Some(v) = bool_var(env, "WEFTRA_REFRESH_SECURE", Some("LANGFLOW_REFRESH_SECURE"))? {
            a.refresh_secure = v;
        }
        if let Some(v) = bool_var(env, "WEFTRA_ACCESS_SECURE", Some("LANGFLOW_ACCESS_SECURE"))? {
            a.access_secure = v;
        }
        if let Some(v) = same_site(env, "WEFTRA_REFRESH_SAME_SITE", "LANGFLOW_REFRESH_SAME_SITE")? {
            a.refresh_same_site = v;
        }
        if let Some(v) = same_site(env, "WEFTRA_ACCESS_SAME_SITE", "LANGFLOW_ACCESS_SAME_SITE")? {
            a.access_same_site = v;
        }
        a.cookie_domain = var(env, "WEFTRA_COOKIE_DOMAIN", Some("LANGFLOW_COOKIE_DOMAIN"));
        match var(env, "WEFTRA_API_KEY_SOURCE", Some("LANGFLOW_API_KEY_SOURCE")).map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("db") => {}
            Some("env") => {
                let key = var(env, "WEFTRA_API_KEY", Some("LANGFLOW_API_KEY")).ok_or("API_KEY_SOURCE=env needs WEFTRA_API_KEY (or LANGFLOW_API_KEY)")?;
                a.env_api_key = Some(key);
            }
            Some(other) => return Err(format!("WEFTRA_API_KEY_SOURCE must be db or env, got '{other}'")),
        }

        let auto = c.auto_login();
        if !auto {
            for name in ["WEFTRA_SECRET_KEY", "NEXURA_FLOW_SECRET_KEY", "LANGFLOW_SECRET_KEY"] {
                if set_but_empty(env, name) && var(env, "WEFTRA_SECRET_KEY", Some("LANGFLOW_SECRET_KEY")).is_none() {
                    return Err(format!("{name} is set but empty: fill it with a long random value (32+ characters) or remove it to use the key file"));
                }
            }
        }
        if auto && !c.is_loopback() && c.allow_network {
            eprintln!("warning: auto-login is on for a network bind: anyone who can reach the server acts as the superuser");
        }
        Ok(c)
    }
}

/// Open the server state. With the `builtin-components` feature the registry is the full
/// `weftra-components` catalog wired to the server's host services (flows, files, knowledge bases,
/// memory bases, MCP servers, server info; see `weftra_server::host`).
#[cfg(feature = "builtin-components")]
async fn open_state(cfg: ServerConfig) -> Result<weftra_server::AppState, weftra_server::ServerError> {
    weftra_server::host::builtin_state(cfg).await
}

/// Without `builtin-components` the catalog is empty: flows using unregistered components fail per vertex.
#[cfg(not(feature = "builtin-components"))]
async fn open_state(cfg: ServerConfig) -> Result<weftra_server::AppState, weftra_server::ServerError> {
    let mut registry = ComponentRegistry::with_default_aliases();
    let workers = weftra_server::workers::install(&cfg, &mut registry).await?;
    if registry.is_empty() {
        tracing::warn!("no components are registered: the component catalog is empty");
    }
    let state = weftra_server::AppState::new(cfg, Arc::new(registry)).await?;
    state.set_workers(workers);
    Ok(state)
}

async fn run(cfg: ServerConfig) -> Result<(), weftra_server::ServerError> {
    let addr = cfg.bind_addr().map_err(weftra_server::ServerError::Config)?;
    let state = open_state(cfg).await?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("weftra listening on http://{} (auto-login {})", listener.local_addr()?, if state.config.auto_login() { "on" } else { "off" });
    let workers = state.workers();
    let r = weftra_server::serve_listener(listener, state, shutdown_signal()).await;
    workers.shutdown();
    r
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())).init();
    let env = |k: &str| std::env::var(k).ok();
    let cfg = match Cli::parse().into_config(&env) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = run(cfg).await {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

/// Resolves on Ctrl-C (SIGINT) or, on Unix, SIGTERM (what `docker stop` sends).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(args: &[&str], vars: &[(&str, &str)]) -> Result<ServerConfig, String> {
        let map: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let env = move |k: &str| map.get(k).cloned();
        let mut argv = vec!["weftra"];
        argv.extend_from_slice(args);
        Cli::parse_from(argv).into_config(&env)
    }

    #[test]
    fn langflow_aliases_apply_and_ours_win() {
        let c = cfg(&[], &[("LANGFLOW_SUPERUSER", "lf"), ("LANGFLOW_SUPERUSER_PASSWORD", "p1"), ("LANGFLOW_AUTO_LOGIN", "false"), ("LANGFLOW_PORT", "9000")]).unwrap();
        assert_eq!((c.auth.superuser.as_str(), c.auth.superuser_password.as_deref(), c.auth.auto_login, c.port), ("lf", Some("p1"), Some(false), 9000));
        let c = cfg(&[], &[("LANGFLOW_SUPERUSER", "lf"), ("WEFTRA_SUPERUSER", "ours"), ("WEFTRA_SUPERUSER_PASSWORD", ""), ("LANGFLOW_SUPERUSER_PASSWORD", "alias")]).unwrap();
        assert_eq!(c.auth.superuser, "ours");
        assert_eq!(c.auth.superuser_password.as_deref(), Some("alias"), "an empty value of ours counts as unset");
        let c = cfg(&["--superuser", "flag", "--port", "1"], &[("WEFTRA_SUPERUSER", "env"), ("WEFTRA_PORT", "2")]).unwrap();
        assert_eq!((c.auth.superuser.as_str(), c.port), ("flag", 1));
        let c = cfg(&[], &[("LANGFLOW_ACCESS_TOKEN_EXPIRE_SECONDS", "120"), ("LANGFLOW_REFRESH_SAME_SITE", "strict"), ("LANGFLOW_ACCESS_SECURE", "1"), ("LANGFLOW_CORS_ORIGINS", "http://a, http://b")]).unwrap();
        assert_eq!((c.auth.access_token_ttl, c.auth.refresh_same_site, c.auth.access_secure), (120, SameSite::Strict, true));
        assert_eq!(c.cors_origins, vec!["http://a", "http://b"]);
        assert!(cfg(&[], &[("LANGFLOW_AUTO_LOGIN", "maybe")]).is_err());
        let c = cfg(&["--fake-models", "--public-url", "https://f.example/"], &[("WEFTRA_SUSPENDED_JOB_TTL", "60"), ("WEFTRA_ALLOW_MCP_STDIO", "true")]).unwrap();
        assert_eq!((c.model_override.as_deref(), c.base_url(), c.suspended_job_ttl_secs, c.allow_mcp_stdio, c.allow_private_destinations), (Some("fake"), "https://f.example".to_owned(), 60, true, false));
        assert_eq!(cfg(&[], &[]).unwrap().model_override, None);
    }

    #[test]
    fn pre_rename_nexura_flow_names_still_apply_after_ours() {
        let c = cfg(&[], &[("NEXURA_FLOW_PORT", "9100"), ("NEXURA_FLOW_SUPERUSER", "old"), ("LANGFLOW_SUPERUSER", "lf")]).unwrap();
        assert_eq!((c.port, c.auth.superuser.as_str()), (9100, "old"), "legacy name beats the Langflow alias");
        let c = cfg(&[], &[("NEXURA_FLOW_PORT", "9100"), ("WEFTRA_PORT", "9200")]).unwrap();
        assert_eq!(c.port, 9200, "WEFTRA_* wins over the legacy name");
        assert_eq!(legacy("WEFTRA_DB").as_deref(), Some("NEXURA_FLOW_DB"));
        assert_eq!(legacy("LANGFLOW_HOST"), None);
    }

    #[test]
    fn auto_login_flags_and_no_auth_rules() {
        assert_eq!(cfg(&[], &[]).unwrap().auth.auto_login, None);
        assert!(cfg(&[], &[]).unwrap().auto_login(), "loopback default");
        let net = cfg(&["--host", "0.0.0.0", "--allow-network"], &[]).unwrap();
        assert!(!net.auto_login(), "never implicit on a network bind");
        assert!(cfg(&["--host", "0.0.0.0", "--allow-network", "--auto-login"], &[]).unwrap().auto_login());
        assert_eq!(cfg(&["--auto-login=false"], &[]).unwrap().auth.auto_login, Some(false));
        assert!(cfg(&["--no-auth"], &[]).unwrap().auto_login());
        assert!(cfg(&["--no-auth", "--host", "0.0.0.0", "--allow-network"], &[]).unwrap_err().contains("--require-api-key"));
        assert!(cfg(&["--no-auth", "--host", "0.0.0.0", "--allow-network", "--require-api-key"], &[]).is_ok());
    }

    #[test]
    fn database_urls_secrets_and_api_key_source() {
        let c = cfg(&[], &[("LANGFLOW_DATABASE_URL", "sqlite:////data/lf.db")]).unwrap();
        assert_eq!(c.database, DatabaseLocation::File(PathBuf::from("/data/lf.db")));
        assert_eq!(cfg(&[], &[("LANGFLOW_DATABASE_URL", "sqlite:///./x.db")]).unwrap().database, DatabaseLocation::File(PathBuf::from("./x.db")));
        assert!(cfg(&[], &[("LANGFLOW_DATABASE_URL", "postgresql://u@h/db")]).unwrap_err().contains("Postgres is not supported yet"));
        assert_eq!(cfg(&["--db", "a.db"], &[("LANGFLOW_DATABASE_URL", "postgresql://x")]).unwrap().database, DatabaseLocation::File(PathBuf::from("a.db")), "--db wins");
        // empty secret with auto-login off is refused; with auto-login it falls back to the key file
        let err = cfg(&[], &[("WEFTRA_AUTO_LOGIN", "false"), ("WEFTRA_SECRET_KEY", "")]).unwrap_err();
        assert!(err.contains("WEFTRA_SECRET_KEY is set but empty"), "{err}");
        assert!(matches!(cfg(&[], &[("WEFTRA_SECRET_KEY", "")]).unwrap().secret_key, SecretKeySource::File(_)));
        assert!(matches!(cfg(&[], &[("LANGFLOW_SECRET_KEY", "x".repeat(40).as_str())]).unwrap().secret_key, SecretKeySource::Passphrase(_)));
        let c = cfg(&["--data-dir", "/srv/flow"], &[]).unwrap();
        assert_eq!((c.database.clone(), c.files_dir.clone()), (DatabaseLocation::File(PathBuf::from("/srv/flow/weftra.db")), PathBuf::from("/srv/flow/files")));
        assert_eq!(cfg(&[], &[("LANGFLOW_API_KEY_SOURCE", "env"), ("LANGFLOW_API_KEY", "sk-x")]).unwrap().auth.env_api_key.as_deref(), Some("sk-x"));
        assert!(cfg(&[], &[("LANGFLOW_API_KEY_SOURCE", "env")]).is_err());
        assert_eq!(cfg(&[], &[("LANGFLOW_MAX_FILE_SIZE_UPLOAD", "5")]).unwrap().max_upload_bytes, 5 * 1024 * 1024);
    }

    #[test]
    fn component_workers_are_off_by_default_and_configurable() {
        let c = cfg(&[], &[]).unwrap();
        assert!(!c.workers.any() && !c.workers.python_components && c.workers.commands.is_empty());
        let c = cfg(&[], &[
            ("WEFTRA_COMPONENT_WORKERS", "python3 /opt/w.py --x; '/opt/my worker' a"),
            ("WEFTRA_PYTHON_COMPONENTS", "true"),
            ("WEFTRA_PYTHON", "/venv/bin/python"),
            ("WEFTRA_COMPONENT_WORKER_POOL", "2"),
            ("WEFTRA_COMPONENT_WORKER_TIMEOUT", "30"),
        ])
        .unwrap();
        assert_eq!(c.workers.commands, vec![vec!["python3", "/opt/w.py", "--x"], vec!["/opt/my worker", "a"]]);
        assert!(c.workers.python_components);
        assert_eq!((c.workers.python.clone(), c.workers.pool_size, c.workers.build_timeout_secs), (PathBuf::from("/venv/bin/python"), Some(2), 30));
        let c = cfg(&["--component-worker", "a b", "--component-worker", "c", "--python-components", "--python", "/p"], &[("WEFTRA_COMPONENT_WORKERS", "ignored")]).unwrap();
        assert_eq!(c.workers.commands, vec![vec!["a", "b"], vec!["c"]]);
        assert_eq!(c.workers.python, PathBuf::from("/p"));
        assert_eq!(cfg(&[], &[("WEFTRA_PYTHON_WORKER", "/w/run --x")]).unwrap().workers.python_worker, vec!["/w/run", "--x"]);
        let c = cfg(&[], &[("WEFTRA_COMPONENT_WORKERS", r#"[["/bin/w", "x y"], "z --q"]"#)]).unwrap();
        assert_eq!(c.workers.commands, vec![vec!["/bin/w", "x y"], vec!["z", "--q"]]);
        assert!(cfg(&[], &[("WEFTRA_COMPONENT_WORKER_POOL", "0")]).is_err());
        assert!(cfg(&[], &[("WEFTRA_COMPONENT_WORKERS", "a 'b")]).is_err());
        assert!(cfg(&[], &[("WEFTRA_PYTHON_COMPONENTS", "maybe")]).is_err());
    }

    #[test]
    fn telemetry_settings_default_like_langflow_and_read_both_env_names() {
        let t = cfg(&[], &[]).unwrap().telemetry;
        assert_eq!(t, TelemetrySettings::default());
        assert_eq!((t.batch_size, t.flush_interval.as_millis(), t.cleanup_interval.as_secs(), t.max_queue), (200, 500, 60, 100_000));
        assert_eq!((t.max_transactions_to_keep, t.max_vertex_builds_to_keep, t.max_vertex_builds_per_vertex), (3000, 3000, 50));
        assert_eq!((t.max_text_length, t.max_items_length, t.writer_enabled), (6000, 1000, true));
        let t = cfg(
            &[],
            &[
                ("LANGFLOW_TELEMETRY_WRITER_ENABLED", "false"),
                ("LANGFLOW_TELEMETRY_WRITER_BATCH_SIZE", "50"),
                ("WEFTRA_TELEMETRY_WRITER_BATCH_SIZE", "70"),
                ("LANGFLOW_TELEMETRY_WRITER_FLUSH_INTERVAL_S", "0.25"),
                ("LANGFLOW_MAX_TRANSACTIONS_TO_KEEP", "10"),
                ("WEFTRA_MAX_VERTEX_BUILDS_PER_VERTEX", "5"),
                ("LANGFLOW_MAX_TEXT_LENGTH", "100"),
                ("LANGFLOW_MAX_ITEMS_LENGTH", "7"),
            ],
        )
        .unwrap()
        .telemetry;
        assert!(!t.writer_enabled);
        assert_eq!((t.batch_size, t.flush_interval.as_millis()), (70, 250), "ours win over the Langflow alias");
        assert_eq!((t.max_transactions_to_keep, t.max_vertex_builds_per_vertex, t.max_text_length, t.max_items_length), (10, 5, 100, 7));
        assert!(cfg(&[], &[("LANGFLOW_TELEMETRY_WRITER_BATCH_SIZE", "0")]).unwrap_err().contains("at least 1"));
        assert!(cfg(&[], &[("LANGFLOW_TELEMETRY_WRITER_FLUSH_INTERVAL_S", "-1")]).is_err());
    }
}
