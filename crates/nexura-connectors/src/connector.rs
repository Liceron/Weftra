//! The connector framework: [`Connector`] trait, operation tables, `invoke`, the manifest
//! builder and the [`Tool`] adapter.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use nexura_core::tool::{Tool, ToolContext, ToolEffect, ToolOutput, ToolSpec};
use nexura_core::NexuraError;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::env::{ConnectorConfig, ConnectorEnv, InvokeContext};
use crate::error::{ConnectorError, ErrorCode, Result};
use crate::http::{
    ConnectorHttp, RateProfile, DEFAULT_MAX_PAGES, DEFAULT_MAX_RESPONSE_BYTES, HARD_MAX_PAGES, HARD_MAX_RESPONSE_BYTES, HARD_MAX_RETRIES,
    MAX_TIMEOUT_SECONDS, MIN_TIMEOUT_SECONDS,
};
use crate::params::{ParamSpec, Params};
use crate::redact::{redact, scrub, secret_variants};
use crate::rest::RestSpec;

/// Recovery class of an operation (maps to [`ToolEffect`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectClass {
    /// No side effects.
    Pure,
    /// Safe to re-run with the same idempotency key.
    Idempotent,
    /// Outcome unknown after a crash needs a human.
    NonIdempotent,
}

impl EffectClass {
    /// Wire name used in manifests.
    pub fn as_str(&self) -> &'static str {
        match self {
            EffectClass::Pure => "pure",
            EffectClass::Idempotent => "idempotent",
            EffectClass::NonIdempotent => "non_idempotent",
        }
    }
    fn tool_effect(&self) -> ToolEffect {
        match self {
            EffectClass::Pure => ToolEffect::Pure,
            EffectClass::Idempotent => ToolEffect::Idempotent,
            EffectClass::NonIdempotent => ToolEffect::NonIdempotent,
        }
    }
}

/// One operation of a connector.
#[derive(Debug, Clone)]
pub struct OpDef {
    /// Operation name (`post_message`).
    pub name: &'static str,
    /// Write operations need approval and carry an idempotency key.
    pub write: bool,
    /// Recovery class.
    pub effect: EffectClass,
    /// One-line description.
    pub description: &'static str,
    /// Parameter table (limits live here).
    pub params: ParamSpec,
}

impl OpDef {
    /// A read operation (`Pure`).
    pub fn read(name: &'static str, description: &'static str, params: ParamSpec) -> Self {
        Self { name, write: false, effect: EffectClass::Pure, description, params }
    }
    /// A write operation (`NonIdempotent`).
    pub fn write(name: &'static str, description: &'static str, params: ParamSpec) -> Self {
        Self { name, write: true, effect: EffectClass::NonIdempotent, description, params }
    }
    /// Override the effect class.
    pub fn effect(mut self, e: EffectClass) -> Self {
        self.effect = e;
        self
    }
}

/// A connector module (one per service).
#[async_trait]
pub trait Connector: Send + Sync {
    /// Module id (`nexura.connectors.slack`).
    fn module_id(&self) -> &str;
    /// Display title.
    fn title(&self) -> &str;
    /// Description (operations are appended in the manifest).
    fn description(&self) -> &str;
    /// Credential type the stored secret must have.
    fn credential_type(&self) -> &str;
    /// The operation table.
    fn ops(&self) -> &[OpDef];
    /// Default API base URL.
    fn default_base_url(&self) -> Option<&str> {
        None
    }
    /// Whether a credential is mandatory (webhook: optional).
    fn needs_credential(&self) -> bool {
        true
    }
    /// Writes send `Idempotency-Key` (connectors that sign headers opt out).
    fn sends_idempotency_key(&self) -> bool {
        true
    }
    /// Vendor rate-limit profile.
    fn rate_profile(&self) -> Option<RateProfile> {
        None
    }
    /// HTTP >= 500 / 408 on a write is an indeterminate outcome.
    fn indeterminate_status(&self) -> bool {
        false
    }
    /// REST conventions (headers, auth style, refresh).
    fn rest(&self) -> RestSpec {
        RestSpec::bearer(self.default_base_url())
    }
    /// Execute one validated operation.
    async fn run(&self, op: &OpDef, params: Params, call: &mut Call) -> Result<Value>;
}

/// Everything an operation handler needs, resolved once per invocation.
pub struct Call {
    /// The resolved secret (for refreshing connectors: the current access token).
    pub secret: String,
    /// Bounded HTTP helper.
    pub http: ConnectorHttp,
    /// Config.
    pub cfg: ConnectorConfig,
    /// Invocation context.
    pub ctx: InvokeContext,
    /// Host environment.
    pub env: ConnectorEnv,
    /// Credential type of this connector.
    pub credential_type: String,
    /// One 401 refresh-and-retry per invocation.
    pub auth_retried: bool,
}

impl Call {
    /// Page cap (config `max_pages`, clamped to `1..=10`).
    pub fn max_pages(&self) -> u32 {
        self.cfg.max_pages.filter(|p| *p > 0).unwrap_or(DEFAULT_MAX_PAGES).clamp(1, HARD_MAX_PAGES)
    }

    /// Resolve the API base URL (config override, SSRF-checked, or the default).
    pub fn base_url(&self, default: Option<&str>) -> Result<String> {
        let url = self.cfg.base_url.as_deref().filter(|u| !u.is_empty()).or(default);
        let url = url.ok_or_else(|| ConnectorError::invalid_config("config 'base_url' is required for this connector"))?;
        if self.cfg.base_url.as_deref().is_some_and(|u| !u.is_empty()) {
            self.http.check_base_url(url)?;
        }
        Ok(url.trim_end_matches('/').to_string())
    }
}

/// The outcome of [`invoke`] (the Rust shape of Python's `ModuleResult`).
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Success; `outputs` is `{data, truncated, next_cursor?, operation, write, ...}`.
    Success {
        /// Output payload.
        outputs: Value,
        /// HTTP attempts made.
        attempts: u32,
    },
    /// A failure with a stable code.
    Failure {
        /// Error code.
        code: ErrorCode,
        /// Redacted message.
        message: String,
        /// Whether a retry may succeed.
        retryable: bool,
        /// Suggested wait.
        retry_after_seconds: Option<f64>,
        /// Partial outputs gathered before the failure.
        outputs: Option<Value>,
    },
    /// A write may or may not have been applied; reconcile before retrying (`effect_unknown`).
    Indeterminate {
        /// Redacted message.
        message: String,
    },
}

fn ref_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$").expect("static"))
}

const TOKEN_PREFIXES: &[&str] = &["xox", "ghp_", "gho_", "ghs_", "github_pat_", "secret_", "ntn_", "sk-", "sk_", "akia", "asia", "ya29", "pat", "eyj"];

async fn resolve_secret(env: &ConnectorEnv, cfg: &ConnectorConfig, credential_type: &str) -> Result<String> {
    let r = cfg.credential_ref.as_deref().filter(|r| !r.is_empty()).ok_or_else(|| ConnectorError::missing_credential("config 'credential_ref' is required"))?;
    let lower = r.to_ascii_lowercase();
    if !ref_re().is_match(r) || TOKEN_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return Err(ConnectorError::missing_credential("credential_ref must be a credential id from the secrets store, not a literal token"));
    }
    if let Some(actual) = env.credentials.credential_type(r).await {
        if actual != credential_type {
            return Err(ConnectorError::missing_credential(format!("credential '{r}' has type '{actual}' but this connector needs '{credential_type}'")));
        }
    }
    match env.credentials.resolve(r, credential_type).await {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(ConnectorError::missing_credential(format!("credential '{r}' did not resolve"))),
    }
}

/// Re-resolve the configured credential (used by refreshing connectors before each request).
pub(crate) async fn resolve_call_secret(call: &Call) -> Result<String> {
    resolve_secret(&call.env, &call.cfg, &call.credential_type).await
}

fn build_http(c: &dyn Connector, env: &ConnectorEnv, cfg: &ConnectorConfig, ctx: &InvokeContext, secret: &str) -> Result<ConnectorHttp> {
    let timeout = cfg.timeout_seconds.filter(|t| *t != 0.0).unwrap_or(30.0).clamp(MIN_TIMEOUT_SECONDS, MAX_TIMEOUT_SECONDS);
    let max_bytes = (cfg.max_response_bytes.filter(|b| *b > 0).unwrap_or(DEFAULT_MAX_RESPONSE_BYTES as u64) as usize).clamp(1, HARD_MAX_RESPONSE_BYTES);
    let retries = cfg.max_retries.unwrap_or(2).min(HARD_MAX_RETRIES);
    let allowed = env.effective_allowed_hosts(&ctx.allowed_hosts);
    let (transport, _injected, resolver) = env.transport_for(&allowed);
    let mut http = ConnectorHttp::new(
        transport,
        resolver,
        allowed,
        Duration::from_secs_f64(timeout),
        max_bytes,
        retries,
        if secret.is_empty() { vec![] } else { secret_variants(secret, true) },
        env.sleeper.clone(),
        env.clock.clone(),
    );
    http.default_host = c.default_base_url().and_then(|u| url::Url::parse(u).ok()).and_then(|u| u.host_str().map(str::to_ascii_lowercase));
    let override_url = cfg.base_url.as_deref().filter(|u| !u.is_empty());
    http.base_origin = override_url.or(c.default_base_url()).map(str::to_string);
    http.idempotency_key = if c.sends_idempotency_key() { ctx.idempotency_key.clone() } else { None };
    http.rate_profile = c.rate_profile();
    http.indeterminate_status = c.indeterminate_status();
    if let Some(u) = override_url {
        http.check_base_url(u)?;
    }
    Ok(http)
}

/// Validate, gate on approval, resolve the credential, run and redact.
///
/// Steps: unknown `operation` gives `INVALID_PARAMS`; params are validated strictly; writes need
/// `ctx.approval_granted` (the `approved` input is ignored); the secret is resolved; the
/// operation runs; the payload is scrubbed and `operation`/`write` are added.
pub async fn invoke(c: &dyn Connector, env: &ConnectorEnv, cfg: &ConnectorConfig, ctx: &InvokeContext, input: &Value) -> Outcome {
    let fail = |e: ConnectorError, secrets: &[String], op: Option<&OpDef>| -> Outcome {
        let outputs = e.partial_outputs.as_ref().map(|p| {
            let mut v = scrub(p, secrets);
            if let (Value::Object(m), Some(op)) = (&mut v, op) {
                m.insert("operation".into(), json!(op.name));
                m.insert("write".into(), json!(op.write));
            }
            v
        });
        Outcome::Failure {
            code: e.code,
            message: redact(&e.message, secrets),
            retryable: e.retryable(),
            retry_after_seconds: if e.code == ErrorCode::RateLimited { e.retry_after.map(|d| d.as_secs_f64()) } else { None },
            outputs,
        }
    };
    let Some(op) = input.get("operation").and_then(Value::as_str).and_then(|n| c.ops().iter().find(|o| o.name == n)) else {
        return fail(ConnectorError::invalid_params("unknown operation"), &[], None);
    };
    let mut secrets: Vec<String> = Vec::new();
    let inner = async {
        let params = op.params.validate(input.get("params").unwrap_or(&Value::Null))?;
        if op.write && !ctx.approval_granted {
            return Err(ConnectorError::approval_required(format!(
                "operation '{}' writes to an external system and needs human approval granted by the workflow engine or an operator; the 'approved' input grants nothing",
                op.name
            )));
        }
        let wants_secret = c.needs_credential() || cfg.credential_ref.as_deref().is_some_and(|r| !r.is_empty());
        let secret = if wants_secret { resolve_secret(env, cfg, c.credential_type()).await? } else { String::new() };
        let http = build_http(c, env, cfg, ctx, &secret)?;
        let mut call = Call {
            secret,
            http,
            cfg: cfg.clone(),
            ctx: ctx.clone(),
            env: env.clone(),
            credential_type: c.credential_type().to_string(),
            auth_retried: false,
        };
        let res = c.run(op, params, &mut call).await;
        secrets = std::mem::take(&mut call.http.secrets);
        let attempts = call.http.attempts_made;
        res.map(|v| (v, attempts))
    };
    match inner.await {
        Ok((payload, attempts)) => {
            let mut payload = scrub(&payload, &secrets);
            if let Value::Object(m) = &mut payload {
                m.insert("operation".into(), json!(op.name));
                m.insert("write".into(), json!(op.write));
            }
            Outcome::Success { outputs: payload, attempts }
        }
        Err(e) if e.code == ErrorCode::IndeterminateEffect => Outcome::Indeterminate { message: redact(&e.message, &secrets) },
        Err(e) => fail(e, &secrets, Some(op)),
    }
}

/// Build the module manifest (port of Python `build_manifest`).
pub fn build_manifest(c: &dyn Connector) -> Value {
    let ops = c.ops();
    let has_writes = ops.iter().any(|o| o.write);
    let has_reads = ops.iter().any(|o| !o.write);
    let mut names: Vec<&str> = ops.iter().map(|o| o.name).collect();
    names.sort_unstable();
    let mut writes: Vec<&str> = ops.iter().filter(|o| o.write).map(|o| o.name).collect();
    writes.sort_unstable();
    let desc = format!(
        "{} Operations: {}. Writes need a human approval (the 'approved' input is ignored).",
        c.description(),
        ops.iter().map(|o| format!("{} ({})", o.name, if o.write { "write" } else { "read" })).collect::<Vec<_>>().join(", ")
    );
    let examples: Vec<Value> = ops.iter().map(|o| json!({"operation": o.name, "write": o.write, "effect_class": o.effect.as_str()})).collect();
    json!({
        "schema_version": 1,
        "module_id": c.module_id(),
        "version": "1.0.0",
        "kind": "integration",
        "title": c.title(),
        "description": desc,
        "input_schema": {
            "type": "object",
            "properties": {"operation": {"type": "string", "enum": names}, "params": {"type": "object"}, "approved": {"type": "boolean"}},
            "required": ["operation"],
        },
        "output_schema": {
            "type": "object",
            "properties": {
                "operation": {"type": "string"}, "write": {"type": "boolean"}, "data": {},
                "truncated": {"type": "boolean"}, "next_cursor": {"type": "string"},
            },
            "required": ["operation", "write"],
        },
        "config_schema": {
            "type": "object",
            "properties": {
                "credential_ref": {"type": "string"},
                "base_url": {"type": "string"},
                "timeout_seconds": {"type": "number", "minimum": 0.1, "maximum": 120},
                "max_response_bytes": {"type": "integer", "minimum": 1},
                "max_retries": {"type": "integer", "minimum": 0, "maximum": HARD_MAX_RETRIES},
                "max_pages": {"type": "integer", "minimum": 1, "maximum": HARD_MAX_PAGES},
            },
        },
        "capabilities": {"network": true, "streaming": false, "reads": has_reads, "writes": has_writes, "requires_approval": has_writes},
        "effect_policy": if has_writes { "non_idempotent_write" } else { "read" },
        "write_operations": writes,
        "timeout_seconds": 30.0,
        "output_limit_bytes": HARD_MAX_RESPONSE_BYTES,
        "required_credential_types": if c.needs_credential() { vec![c.credential_type()] } else { vec![] },
        "supported_modalities": ["text"],
        "supported_locales": ["all"],
        "source_reference": "packages/nexura-connectors/src/nexura_connectors/",
        "verification_status": "mock_verified",
        "display": {"label": c.title(), "group": "connectors", "examples": examples, "secret_hints": ["credential_ref"]},
    })
}

/// One connector operation exposed as a [`Tool`]. `credential_ref`, `base_url`, limits and the
/// host allow-list are bound at construction; model arguments are operation params only.
pub struct ConnectorTool {
    connector: Arc<dyn Connector>,
    op_index: usize,
    env: ConnectorEnv,
    cfg: ConnectorConfig,
    name: String,
}

fn short_name(module_id: &str) -> &str {
    module_id.rsplit('.').next().unwrap_or(module_id)
}

fn derive_idempotency_key(tool: &str, args: &Value, ctx: &ToolContext) -> String {
    let basis = match &ctx.tool_call_id {
        Some(id) => id.clone(),
        None => nexura_core::canonical::canonical_json(args).unwrap_or_else(|_| args.to_string()),
    };
    let material = format!("{}|{}|{}|{}", ctx.exec.run_id.as_deref().unwrap_or(""), ctx.exec.node_id.as_deref().unwrap_or(""), tool, basis);
    hex::encode(Sha256::digest(material.as_bytes()))
}

fn exec_hosts(ctx: &ToolContext) -> Vec<String> {
    match ctx.exec.metadata.get("connector_allowed_hosts") {
        Some(Value::String(s)) => crate::security::parse_hosts(s),
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty()).collect(),
        _ => Vec::new(),
    }
}

#[async_trait]
impl Tool for ConnectorTool {
    fn spec(&self) -> ToolSpec {
        let op = &self.connector.ops()[self.op_index];
        let note = if op.write { " Writes to an external system; requires approval." } else { "" };
        ToolSpec::new(self.name.clone(), format!("{} ({}){}", op.description, self.connector.title(), note), op.params.json_schema())
    }

    fn requires_approval(&self) -> bool {
        self.connector.ops()[self.op_index].write
    }

    fn effect(&self) -> ToolEffect {
        self.connector.ops()[self.op_index].effect.tool_effect()
    }

    fn tags(&self) -> Vec<String> {
        vec![format!("toolset:{}", self.connector.module_id())]
    }

    async fn call(&self, arguments: Value, ctx: &ToolContext) -> nexura_core::Result<ToolOutput> {
        let op = &self.connector.ops()[self.op_index];
        if op.write && !ctx.approval_granted {
            return Err(NexuraError::ToolExecution {
                tool: self.name.clone(),
                message: format!("{}: operation '{}' needs human approval", ErrorCode::ApprovalRequired.as_str(), op.name),
            });
        }
        let ictx = InvokeContext {
            approval_granted: ctx.approval_granted,
            idempotency_key: op.write.then(|| derive_idempotency_key(&self.name, &arguments, ctx)),
            workspace_id: ctx.exec.workspace_id.clone(),
            run_id: ctx.exec.run_id.clone(),
            allowed_hosts: exec_hosts(ctx),
        };
        let input = json!({"operation": op.name, "params": arguments});
        match invoke(self.connector.as_ref(), &self.env, &self.cfg, &ictx, &input).await {
            Outcome::Success { outputs, .. } => Ok(ToolOutput::json(outputs)),
            Outcome::Indeterminate { message } => Err(NexuraError::ToolExecution {
                tool: self.name.clone(),
                message: format!("{}: {message}", ErrorCode::IndeterminateEffect.as_str()),
            }),
            Outcome::Failure { code: ErrorCode::ApprovalRequired, message, .. } => {
                Err(NexuraError::ToolExecution { tool: self.name.clone(), message: format!("{}: {message}", ErrorCode::ApprovalRequired.as_str()) })
            }
            Outcome::Failure { code, message, retryable, retry_after_seconds, outputs } => {
                let mut v = Map::new();
                v.insert("code".into(), json!(code.as_str()));
                v.insert("message".into(), json!(message));
                v.insert("retryable".into(), json!(retryable));
                if let Some(r) = retry_after_seconds {
                    v.insert("retry_after_seconds".into(), json!(r));
                }
                if let Some(o) = outputs {
                    v.insert("partial_outputs".into(), o);
                }
                Ok(ToolOutput { content: format!("{}: {message}", code.as_str()), value: Some(Value::Object(v)), is_error: true })
            }
        }
    }
}

/// Expose every operation of `connector` as a tool named `<module>_<op>` (e.g. `slack_post_message`).
/// Write operations return `requires_approval() == true`.
pub fn as_tools(connector: Arc<dyn Connector>, env: ConnectorEnv, cfg: ConnectorConfig) -> Vec<Arc<dyn Tool>> {
    let n = connector.ops().len();
    (0..n)
        .map(|i| {
            let name = format!("{}_{}", short_name(connector.module_id()), connector.ops()[i].name);
            Arc::new(ConnectorTool { connector: connector.clone(), op_index: i, env: env.clone(), cfg: cfg.clone(), name }) as Arc<dyn Tool>
        })
        .collect()
}
