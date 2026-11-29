//! Injectable environment: credentials, transport, DNS resolver, clock and sleeper.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nexura_core::http::DynTransport;
use parking_lot::Mutex;
use serde_json::{Map, Value};

use crate::error::{ConnectorError, Result};
use crate::security::{allowed_hosts_from_env, merge_hosts, parse_hosts, PinnedTransport, Resolver, SystemResolver};

/// Unix clock (injectable so token expiry and JWT claims are testable).
pub trait Clock: Send + Sync {
    /// Seconds since the Unix epoch.
    fn now_unix(&self) -> f64;
}

/// Wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> f64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
    }
}

/// Fixed, adjustable clock for tests.
#[derive(Debug, Default)]
pub struct FixedClock(Mutex<f64>);

impl FixedClock {
    /// Clock reading `t`.
    pub fn new(t: f64) -> Self {
        Self(Mutex::new(t))
    }
    /// Move the clock.
    pub fn set(&self, t: f64) {
        *self.0.lock() = t;
    }
}

impl Clock for FixedClock {
    fn now_unix(&self) -> f64 {
        *self.0.lock()
    }
}

/// Sleep seam (retry waits can reach 60 s).
#[async_trait]
pub trait Sleeper: Send + Sync {
    /// Wait for `d`.
    async fn sleep(&self, d: Duration);
}

/// Real sleeper.
#[derive(Debug, Clone, Copy, Default)]
pub struct TokioSleeper;

#[async_trait]
impl Sleeper for TokioSleeper {
    async fn sleep(&self, d: Duration) {
        tokio::time::sleep(d).await;
    }
}

/// Sleeper that records requested waits and returns immediately (tests).
#[derive(Debug, Default)]
pub struct RecordingSleeper {
    waits: Mutex<Vec<Duration>>,
}

impl RecordingSleeper {
    /// Waits requested so far.
    pub fn waits(&self) -> Vec<Duration> {
        self.waits.lock().clone()
    }
}

#[async_trait]
impl Sleeper for RecordingSleeper {
    async fn sleep(&self, d: Duration) {
        self.waits.lock().push(d);
    }
}

/// Secret store seam; the runtime plugs its credential store in here. A credential is always a
/// reference (`credential_ref`) and the stored type must match the connector's type.
#[async_trait]
pub trait CredentialResolver: Send + Sync {
    /// The secret for `credential_ref`, or `None` when it does not resolve.
    async fn resolve(&self, credential_ref: &str, credential_type: &str) -> Option<String>;

    /// The stored credential type, when the store exposes metadata (`None` = cannot check).
    async fn credential_type(&self, _credential_ref: &str) -> Option<String> {
        None
    }

    /// Whether [`update_secret`](Self::update_secret) is implemented (checked before a refresh
    /// token is consumed, so a rotating refresh token is never lost to a read-only store).
    fn supports_update(&self) -> bool {
        false
    }

    /// Atomically replace a stored secret (needed to persist refreshed OAuth / App tokens).
    async fn update_secret(&self, _credential_ref: &str, _credential_type: &str, _secret: &str) -> Result<()> {
        Err(ConnectorError::invalid_config(
            "refresh needs a resolver that implements update_secret; a read-only resolver can use static tokens",
        ))
    }
}

/// In-memory credential store (tests, examples, simple hosts).
#[derive(Debug, Default)]
pub struct StaticCredentials {
    items: Mutex<HashMap<String, (String, String)>>,
    resolves: Mutex<u32>,
}

impl StaticCredentials {
    /// Empty store.
    pub fn new() -> Self {
        Self::default()
    }
    /// Add or replace a credential.
    pub fn with(self, credential_ref: &str, credential_type: &str, secret: &str) -> Self {
        self.items.lock().insert(credential_ref.into(), (credential_type.into(), secret.into()));
        self
    }
    /// Current secret (tests).
    pub fn secret(&self, credential_ref: &str) -> Option<String> {
        self.items.lock().get(credential_ref).map(|(_, s)| s.clone())
    }
    /// Number of `resolve` calls so far.
    pub fn resolve_count(&self) -> u32 {
        *self.resolves.lock()
    }
}

#[async_trait]
impl CredentialResolver for StaticCredentials {
    async fn resolve(&self, credential_ref: &str, _credential_type: &str) -> Option<String> {
        *self.resolves.lock() += 1;
        self.items.lock().get(credential_ref).map(|(_, s)| s.clone())
    }
    async fn credential_type(&self, credential_ref: &str) -> Option<String> {
        self.items.lock().get(credential_ref).map(|(t, _)| t.clone())
    }
    fn supports_update(&self) -> bool {
        true
    }
    async fn update_secret(&self, credential_ref: &str, credential_type: &str, secret: &str) -> Result<()> {
        let mut g = self.items.lock();
        match g.get_mut(credential_ref) {
            Some(e) => {
                *e = (credential_type.to_string(), secret.to_string());
                Ok(())
            }
            None => Err(ConnectorError::missing_credential("credential does not exist")),
        }
    }
}

/// Everything a connector needs from its host.
#[derive(Clone)]
pub struct ConnectorEnv {
    /// Secret store.
    pub credentials: Arc<dyn CredentialResolver>,
    /// Injected transport (mocks). `None` selects the SSRF-pinned production transport.
    pub transport: Option<DynTransport>,
    /// DNS resolver used by the destination checks (default: the OS).
    pub resolver: Option<Arc<dyn Resolver>>,
    /// Wait seam.
    pub sleeper: Arc<dyn Sleeper>,
    /// Time seam.
    pub clock: Arc<dyn Clock>,
    /// Operator host allow-list (constructor level; never from flow config).
    pub allowed_hosts: Vec<String>,
}

impl ConnectorEnv {
    /// Production environment with the given credential store.
    pub fn new(credentials: Arc<dyn CredentialResolver>) -> Self {
        Self {
            credentials,
            transport: None,
            resolver: None,
            sleeper: Arc::new(TokioSleeper),
            clock: Arc::new(SystemClock),
            allowed_hosts: Vec::new(),
        }
    }
    /// Use an injected transport (no DNS is performed for named hosts unless a resolver is set).
    pub fn with_transport(mut self, t: DynTransport) -> Self {
        self.transport = Some(t);
        self
    }
    /// Set a resolver.
    pub fn with_resolver(mut self, r: Arc<dyn Resolver>) -> Self {
        self.resolver = Some(r);
        self
    }
    /// Set the sleeper.
    pub fn with_sleeper(mut self, s: Arc<dyn Sleeper>) -> Self {
        self.sleeper = s;
        self
    }
    /// Set the clock.
    pub fn with_clock(mut self, c: Arc<dyn Clock>) -> Self {
        self.clock = c;
        self
    }
    /// Set the operator allow-list.
    pub fn with_allowed_hosts<I: IntoIterator<Item = S>, S: AsRef<str>>(mut self, hosts: I) -> Self {
        self.allowed_hosts = parse_hosts(&hosts.into_iter().map(|h| h.as_ref().to_string()).collect::<Vec<_>>().join(","));
        self
    }

    /// Constructor hosts + execution-context hosts + `NEXURA_CONNECTOR_ALLOWED_HOSTS`.
    pub fn effective_allowed_hosts(&self, context_hosts: &[String]) -> Vec<String> {
        merge_hosts(&[&self.allowed_hosts, context_hosts, &allowed_hosts_from_env()])
    }

    /// The transport to use plus the resolver the destination check should consult.
    pub(crate) fn transport_for(&self, allowed: &[String]) -> (DynTransport, bool, Option<Arc<dyn Resolver>>) {
        match &self.transport {
            Some(t) => (t.clone(), true, self.resolver.clone()),
            None => {
                let r: Arc<dyn Resolver> = self.resolver.clone().unwrap_or_else(|| Arc::new(SystemResolver));
                (Arc::new(PinnedTransport::new(r, allowed.to_vec())), false, None)
            }
        }
    }
}

/// Per-invocation context set by the trusted caller (never by model output).
#[derive(Debug, Clone, Default)]
pub struct InvokeContext {
    /// Set only by the engine after human approval / by an operator.
    pub approval_granted: bool,
    /// Step idempotency key (sent as `Idempotency-Key` on writes).
    pub idempotency_key: Option<String>,
    /// Workspace id (part of the single-flight key).
    pub workspace_id: Option<String>,
    /// Run id.
    pub run_id: Option<String>,
    /// Execution-context allow-listed hosts (`connector_allowed_hosts`), operator-controlled.
    pub allowed_hosts: Vec<String>,
}

/// Connector configuration (`credential_ref`, `base_url`, limits, connector-specific extras).
#[derive(Debug, Clone, Default)]
pub struct ConnectorConfig {
    /// Credential reference id.
    pub credential_ref: Option<String>,
    /// API base URL override (SSRF-checked).
    pub base_url: Option<String>,
    /// Request timeout seconds (clamped 0.1..120).
    pub timeout_seconds: Option<f64>,
    /// Response cap in bytes (clamped to 10 MB).
    pub max_response_bytes: Option<u64>,
    /// Read retries (0..3).
    pub max_retries: Option<u32>,
    /// Page cap (1..10).
    pub max_pages: Option<u32>,
    /// Other keys (`host`, `port`, `region`, `max_upload_bytes`, ...).
    pub extra: Map<String, Value>,
}

impl ConnectorConfig {
    /// Parse a JSON config object (unknown keys land in `extra`).
    pub fn from_value(v: &Value) -> Result<Self> {
        let Some(m) = v.as_object() else {
            if v.is_null() {
                return Ok(Self::default());
            }
            return Err(ConnectorError::invalid_config("config must be an object"));
        };
        let mut c = Self::default();
        for (k, val) in m {
            match k.as_str() {
                "credential_ref" => c.credential_ref = val.as_str().map(str::to_string).or(if val.is_null() { None } else { Some(String::new()) }),
                "base_url" => c.base_url = val.as_str().map(str::to_string),
                "timeout_seconds" => c.timeout_seconds = Some(val.as_f64().ok_or_else(|| ConnectorError::invalid_config("timeout_seconds, max_response_bytes, max_retries must be numbers"))?),
                "max_response_bytes" => c.max_response_bytes = Some(val.as_u64().ok_or_else(|| ConnectorError::invalid_config("timeout_seconds, max_response_bytes, max_retries must be numbers"))?),
                "max_retries" => c.max_retries = Some(val.as_u64().ok_or_else(|| ConnectorError::invalid_config("timeout_seconds, max_response_bytes, max_retries must be numbers"))? as u32),
                "max_pages" => c.max_pages = Some(val.as_u64().unwrap_or(3) as u32),
                _ => {
                    c.extra.insert(k.clone(), val.clone());
                }
            }
        }
        Ok(c)
    }

    /// Config with a credential reference.
    pub fn with_ref(credential_ref: &str) -> Self {
        Self { credential_ref: Some(credential_ref.to_string()), ..Self::default() }
    }

    /// Builder: base URL.
    pub fn base_url(mut self, u: &str) -> Self {
        self.base_url = Some(u.to_string());
        self
    }

    /// Builder: extra key.
    pub fn extra(mut self, k: &str, v: Value) -> Self {
        self.extra.insert(k.to_string(), v);
        self
    }

    /// String extra.
    pub fn extra_str(&self, k: &str) -> Option<&str> {
        self.extra.get(k).and_then(Value::as_str)
    }
}
