//! Shared application state and startup (migrations, superuser bootstrap, owner backfill).

use std::ops::Deref;
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use dashmap::DashMap;
use weftra_core::component::VariableResolver;
use weftra_core::{ComponentRegistry, FlowEngine};

use crate::auth::{self, LoginLimiter};
use crate::config::ServerConfig;
use crate::crypto::{Crypto, CryptoError};
use crate::jobs::JobRegistry;
use crate::model::User;
use crate::sqlite::SqliteStore;
use crate::store::{FlowStore, StoreError};

/// Startup failure.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// Storage could not be opened.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The encryption key could not be loaded.
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    /// Invalid configuration (for example a refused bind address).
    #[error("{0}")]
    Config(String),
    /// Socket or filesystem failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Resolves `load_from_db` fields from one user's variables (decrypting values), then optionally the
/// process environment. Each run uses the resolver of the flow owner, so variables never cross users.
pub struct DbVariables {
    store: Arc<dyn FlowStore>,
    crypto: Arc<Crypto>,
    user_id: Option<String>,
    env_fallback: bool,
}

impl DbVariables {
    /// A resolver over `user_id`'s variables (`None`: environment only).
    pub fn new(store: Arc<dyn FlowStore>, crypto: Arc<Crypto>, user_id: Option<String>, env_fallback: bool) -> Self {
        Self { store, crypto, user_id, env_fallback }
    }
}

impl DbVariables {
    /// The value of `name` for the resolver's user (then the environment fallback).
    pub async fn lookup_value(&self, name: &str) -> Option<String> {
        self.lookup(self.user_id.as_deref(), name).await
    }

    async fn lookup(&self, user_id: Option<&str>, name: &str) -> Option<String> {
        if let Some(uid) = user_id {
            if let Ok(Some(v)) = self.store.get_variable_by_name(uid, name).await {
                if let Ok(plain) = self.crypto.decrypt(&v.value) {
                    return Some(plain);
                }
                tracing::warn!("variable '{name}' could not be decrypted");
                return None;
            }
        }
        if self.env_fallback {
            return std::env::var(name).ok();
        }
        None
    }
}

#[async_trait]
impl VariableResolver for DbVariables {
    async fn resolve(&self, name: &str) -> Option<String> {
        self.lookup(self.user_id.as_deref(), name).await
    }
    /// The run's user wins over the resolver's own user: a sub-flow running on the shared engine as
    /// user U reads U's variables (then the environment fallback, as for top-level runs).
    async fn resolve_for(&self, user: Option<&str>, name: &str) -> Option<String> {
        match user.filter(|u| !u.is_empty()) {
            Some(u) => self.lookup(Some(u), name).await,
            None => self.resolve(name).await,
        }
    }
}

/// Late-bound weak handle to the application state. Host services handed to the component registry
/// are built before the state exists (the state owns the registry), so they reach it through this.
#[derive(Clone, Default)]
pub struct StateHandle(Arc<OnceLock<Weak<Inner>>>);

impl StateHandle {
    /// An unbound handle.
    pub fn new() -> Self {
        Self::default()
    }
    /// Bind the state (weakly; returns false when already bound).
    pub fn bind(&self, state: &AppState) -> bool {
        self.0.set(Arc::downgrade(&state.0)).is_ok()
    }
    /// The state, when bound and alive.
    pub fn get(&self) -> Option<AppState> {
        self.0.get().and_then(Weak::upgrade).map(AppState)
    }
}

/// Everything handlers share.
pub struct Inner {
    /// Configuration.
    pub config: ServerConfig,
    /// Storage.
    pub store: Arc<dyn FlowStore>,
    /// Secret encryption and token signing.
    pub crypto: Arc<Crypto>,
    /// Component registry supplied by the caller.
    pub registry: Arc<ComponentRegistry>,
    /// The shared flow engine. Its resolver only sees the process environment (when enabled); runs use
    /// [`AppState::engine_for`] so that `load_from_db` resolves the flow owner's variables.
    pub engine: Arc<FlowEngine>,
    /// Build and workflow jobs.
    pub jobs: JobRegistry,
    /// Failed-login counter.
    pub limiter: LoginLimiter,
    /// bcrypt hash of a random secret at the configured cost: unknown usernames are verified against it so
    /// that a login attempt takes the same time whether or not the account exists.
    pub dummy_hash: String,
    /// Starter flow documents (from `ServerConfig::starters_dir`).
    pub starters: Arc<Vec<serde_json::Value>>,
    engines: DashMap<String, Arc<FlowEngine>>,
    /// Live subscribers of `/webhook-events/{flow}`: one broadcast channel per flow.
    pub webhook_bus: DashMap<String, tokio::sync::broadcast::Sender<weftra_core::events::BuildEvent>>,
    /// Jobs started by `build_public_tmp`: job id -> anonymous client id that may read its events.
    pub public_jobs: DashMap<String, String>,
    /// Start limiter of anonymous public builds (per client id).
    pub public_limiter: LoginLimiter,
    /// Open MCP SSE sessions by session id.
    pub(crate) mcp_sessions: DashMap<String, crate::routes::mcp::McpSession>,
    /// Streamable HTTP MCP sessions: session id -> (user id, project id).
    pub(crate) mcp_http_sessions: DashMap<String, (String, Option<String>)>,
    /// HTTP transport of server-initiated calls (MCP probes, A2A); tests inject a mock.
    http: RwLock<Option<nexura_core::http::DynTransport>>,
    /// Open knowledge bases and running ingestions.
    #[cfg(feature = "builtin-components")]
    pub(crate) kb: crate::kb::KbCache,
    superuser_id: RwLock<String>,
    /// The batched writer of vertex builds, transactions, spans and traces (`None` when
    /// `config.telemetry.writer_enabled` is off: the runs write them directly).
    pub telemetry: Option<crate::telemetry::TelemetryWriter>,
    /// Parsed graphs of stored flows, keyed by flow id and checked against the row's version.
    pub(crate) flow_cache: crate::exec::FlowCache,
    /// Component workers (spec 10, 2.8), bound once after startup; empty unless configured.
    workers: OnceLock<crate::workers::Workers>,
}

/// Cheaply cloneable handle to [`Inner`].
#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl AppState {
    /// Open the configured SQLite database and the key, bootstrap the superuser, assign legacy rows to it
    /// and create its default project.
    pub async fn new(config: ServerConfig, registry: Arc<ComponentRegistry>) -> Result<Self, ServerError> {
        let store: Arc<dyn FlowStore> = Arc::new(SqliteStore::open(&config.database).await?);
        Self::with_store(config, registry, store).await
    }

    /// Use any [`FlowStore`] implementation.
    pub async fn with_store(config: ServerConfig, registry: Arc<ComponentRegistry>, store: Arc<dyn FlowStore>) -> Result<Self, ServerError> {
        let crypto = Arc::new(Crypto::from_source(&config.secret_key)?);
        std::fs::create_dir_all(&config.files_dir)?;
        let su = bootstrap_superuser(store.as_ref(), &config).await?;
        let moved = store.backfill_owner(&su.id).await?;
        if moved > 0 {
            tracing::info!("assigned {moved} rows created before user accounts existed to superuser '{}'", su.username);
        }
        store.default_folder(&su.id, crate::DEFAULT_FOLDER_NAME).await?;
        let orphans = store.fail_orphaned_jobs().await?;
        if orphans > 0 {
            tracing::warn!("{orphans} workflow jobs were running when the server stopped; marked failed (worker_lost)");
        }
        let stuck = store.reset_ingesting_kbs().await?;
        if stuck > 0 {
            tracing::warn!("{stuck} knowledge bases were ingesting when the server stopped; marked ready (the run failed)");
        }
        // suspended (human-in-the-loop) jobs survive restarts until their TTL
        let cutoff = (chrono::Utc::now() - chrono::Duration::seconds(config.suspended_job_ttl_secs.max(0))).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let expired = store.expire_suspended_jobs(&cutoff).await?;
        if expired > 0 {
            tracing::info!("{expired} suspended jobs expired (timed_out)");
        }
        // Sub-flows (RunFlow / SubFlow) run on this shared engine without a user context. In single-user
        // (auto-login) mode they keep resolving the superuser's variables; with real users only the
        // environment fallback applies (see the README).
        let shared_user = config.auto_login().then(|| su.id.clone());
        let resolver = Arc::new(DbVariables::new(store.clone(), crypto.clone(), shared_user, config.env_variable_fallback));
        let engine = Arc::new(FlowEngine::new(registry.clone()).with_variables(resolver));
        let limiter = LoginLimiter::new(config.auth.login_max_failures, Duration::from_secs(config.auth.login_window_secs));
        let starters = Arc::new(config.starters_dir.as_deref().map(crate::routes::load_starters).unwrap_or_default());
        let dummy_hash = auth::password::hash(&auth::random_token(16), config.auth.bcrypt_cost).await.map_err(|e| ServerError::Config(format!("bcrypt unavailable: {}", e.detail)))?;
        let telemetry = config.telemetry.writer_enabled.then(|| crate::telemetry::TelemetryWriter::start(store.clone(), config.telemetry.clone()));
        Ok(Self(Arc::new(Inner { config, store, crypto, registry, engine, jobs: JobRegistry::default(), limiter, dummy_hash, starters, engines: DashMap::new(), webhook_bus: DashMap::new(), public_jobs: DashMap::new(), public_limiter: LoginLimiter::new(10, Duration::from_secs(60)), mcp_sessions: DashMap::new(), mcp_http_sessions: DashMap::new(), http: RwLock::new(None), #[cfg(feature = "builtin-components")] kb: crate::kb::KbCache::default(), superuser_id: RwLock::new(su.id), telemetry, flow_cache: crate::exec::FlowCache::default(), workers: OnceLock::new() })))
    }

    /// The engine whose `load_from_db` resolution reads `user_id`'s variables (cached per user; shares the
    /// registry and the frozen-result cache with [`Inner::engine`]).
    pub fn engine_for(&self, user_id: &str) -> Arc<FlowEngine> {
        if let Some(e) = self.engines.get(user_id) {
            return e.clone();
        }
        let resolver = Arc::new(DbVariables::new(self.store.clone(), self.crypto.clone(), Some(user_id.to_owned()), self.config.env_variable_fallback));
        let base = &self.engine;
        let e = Arc::new(FlowEngine {
            registry: base.registry.clone(),
            variables: resolver,
            cache: base.cache.clone(),
            component_timeout: base.component_timeout,
            max_vertex_runs: base.max_vertex_runs,
            strict_edges: base.strict_edges,
            reconcile: base.reconcile,
            // prepared flows depend on the registry and flags only: share them across users
            prepared: base.prepared.clone(),
        });
        self.engines.insert(user_id.to_owned(), e.clone());
        e
    }

    /// The superuser that auto-login and the env API key act as (the bootstrap superuser, or the oldest
    /// active superuser when that one was demoted or deleted).
    pub async fn superuser(&self) -> Result<Option<User>, StoreError> {
        let id = self.superuser_id.read().map(|s| s.clone()).unwrap_or_default();
        if let Some(u) = self.store.get_user(&id).await? {
            if u.is_active && u.is_superuser {
                return Ok(Some(u));
            }
        }
        let next = self.store.first_superuser().await?;
        if let (Some(u), Ok(mut w)) = (&next, self.superuser_id.write()) {
            *w = u.id.clone();
        }
        Ok(next)
    }

    /// The broadcast channel of a flow's webhook runs, when someone is listening.
    pub fn webhook_tap(&self, flow_id: &str) -> Option<tokio::sync::broadcast::Sender<weftra_core::events::BuildEvent>> {
        let tx = self.webhook_bus.get(flow_id)?.clone();
        if tx.receiver_count() == 0 {
            self.webhook_bus.remove_if(flow_id, |_, t| t.receiver_count() == 0);
            return None;
        }
        Some(tx)
    }

    /// Subscribe to a flow's webhook runs (queue of 100 events per subscriber).
    pub fn webhook_subscribe(&self, flow_id: &str) -> tokio::sync::broadcast::Receiver<weftra_core::events::BuildEvent> {
        self.webhook_bus.entry(flow_id.to_owned()).or_insert_with(|| tokio::sync::broadcast::channel(100).0).subscribe()
    }

    /// The transport of server-initiated HTTP calls (`ReqwestTransport` unless replaced).
    pub fn http(&self) -> nexura_core::http::DynTransport {
        self.http.read().ok().and_then(|g| g.clone()).unwrap_or_else(nexura_core::http::ReqwestTransport::shared)
    }

    /// Replace the transport of server-initiated HTTP calls (tests use `MockTransport`).
    pub fn set_http_transport(&self, t: nexura_core::http::DynTransport) {
        if let Ok(mut g) = self.http.write() {
            *g = Some(t);
        }
    }

    /// The component workers (empty unless configured; see [`crate::workers::install`]).
    pub fn workers(&self) -> crate::workers::Workers {
        self.workers.get().cloned().unwrap_or_default()
    }

    /// Bind the started workers (once; returns false when already bound).
    pub fn set_workers(&self, workers: crate::workers::Workers) -> bool {
        self.workers.set(workers).is_ok()
    }

    /// Wait until every telemetry row queued so far is stored (no-op without the writer). Endpoints that
    /// read vertex builds, transactions or traces call this first; tests use it as their flush hook.
    pub async fn flush_telemetry(&self) {
        if let Some(w) = &self.telemetry {
            w.flush().await;
        }
    }

    /// Drain the telemetry writer (bounded by `telemetry.shutdown_drain`); called when the server stops.
    pub async fn shutdown_telemetry(&self) {
        if let Some(w) = &self.telemetry {
            w.shutdown().await;
        }
    }

    /// Forget the cached engine of a deleted user.
    pub fn forget_user(&self, user_id: &str) {
        self.engines.remove(user_id);
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// A user row with a fresh id and session version.
pub(crate) fn new_user(username: &str, password_hash: String, is_active: bool, is_superuser: bool) -> User {
    let ts = now();
    User {
        id: uuid::Uuid::new_v4().to_string(),
        username: username.to_owned(),
        password: password_hash,
        session_version: auth::random_token(12),
        profile_image: None,
        is_active,
        is_superuser,
        create_at: ts.clone(),
        updated_at: ts,
        last_login_at: None,
        optins: None,
    }
}

/// Create the configured superuser when none exists. Without auto-login a password is mandatory (no
/// default credentials); with auto-login and no password a random one is generated and never shown.
async fn bootstrap_superuser(store: &dyn FlowStore, cfg: &ServerConfig) -> Result<User, ServerError> {
    if let Some(u) = store.first_superuser().await? {
        return Ok(u);
    }
    let a = &cfg.auth;
    let name = a.superuser.trim();
    if name.is_empty() {
        return Err(ServerError::Config("the superuser name (WEFTRA_SUPERUSER / LANGFLOW_SUPERUSER) must not be empty".into()));
    }
    let password = match a.superuser_password.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => p.to_owned(),
        None if cfg.auto_login() => auth::random_token(24),
        None => {
            return Err(ServerError::Config(
                "no superuser exists: set WEFTRA_SUPERUSER_PASSWORD (or LANGFLOW_SUPERUSER_PASSWORD) to create one, or enable auto-login on a loopback bind".into(),
            ))
        }
    };
    let hash = auth::password::hash(&password, a.bcrypt_cost).await.map_err(|e| ServerError::Config(format!("invalid superuser password: {}", e.detail)))?;
    if let Some(mut existing) = store.get_user_by_username(name).await? {
        // a regular account already uses the name: promote it instead of failing
        existing.is_superuser = true;
        existing.is_active = true;
        existing.updated_at = now();
        tracing::info!("promoted existing user '{name}' to superuser");
        return Ok(store.update_user(&existing).await?);
    }
    let u = store.create_user(new_user(name, hash, true, true)).await?;
    tracing::info!("created superuser '{name}'");
    Ok(u)
}
