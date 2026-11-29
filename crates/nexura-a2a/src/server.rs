//! A2A server: serves a Nexura [`Agent`] over JSON-RPC (HTTP + SSE) with an axum [`Router`].
//!
//! * `GET /.well-known/agent-card.json` serves the (optionally signed) agent card.
//! * `POST <path>` (default `/`) is the JSON-RPC endpoint: `SendMessage`,
//!   `SendStreamingMessage`, `GetTask`, `ListTasks`, `CancelTask`, `SubscribeToTask`, and the 0.3
//!   names `message/send`, `message/stream`, `tasks/get`, `tasks/cancel`, `tasks/resubscribe`.
//!   Push-notification methods answer `-32003`, extended-card methods `-32007`.
//! * A run that pauses for approval (or an `ask_user` question) becomes `input-required`. The
//!   agent message carries `{"pendingApprovals": [{key, tool, arguments, digest, ...}]}`; the
//!   client continues the same task with a data part
//!   `{"approve": true | [keys] | {key: digest}, "reject": {key: reason}, "answers": {key: text}}`.
//!   Digest maps are compared in constant time and bind the approval to the reviewed action.
//!
//! Security model: one bearer token (when set) guards the endpoint, so every holder can read,
//! continue and cancel every task. [`A2aServer::serve`] refuses to bind a non-loopback address
//! unless a token is set or [`A2aServerBuilder::allow_remote`] is used.

use std::any::Any;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures::stream::BoxStream;
use futures::StreamExt;
use nexura_agents::session::{DynSessionStore, InMemorySessionStore};
use nexura_agents::{Agent, Decisions, Input, InputPart, RunConfig, RunEventType, RunInterruption, Runner};
use nexura_core::{Attachment, ExecutionContext, NexuraError};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::card::{AgentCapabilities, AgentCard, AgentInterface, AgentSkill};
use crate::protocol::*;
use crate::signing::sign_agent_card;
use crate::store::{InMemoryTaskStore, StoreError, TaskFilter, TaskRecord, TaskStore};

/// Text reported for a failed run (no internals are ever exposed).
pub const FAILED_TEXT: &str = "The agent run failed.";
/// Default address for [`A2aServer::serve`] callers that have no preference.
pub const DEFAULT_ADDR: &str = "127.0.0.1:8200";

struct Cfg {
    token: Option<String>,
    allowed_origins: Vec<String>,
    max_body_bytes: usize,
    path: String,
    allow_remote: bool,
}

struct Live {
    subs: Mutex<Vec<UnboundedSender<StreamResponse>>>,
    cancel: Mutex<Option<CancellationToken>>,
    join: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Live {
    fn new() -> Self {
        Self { subs: Mutex::new(vec![]), cancel: Mutex::new(None), join: Mutex::new(None) }
    }
    fn subscribe(&self) -> UnboundedReceiver<StreamResponse> {
        let (tx, rx) = unbounded_channel();
        self.subs.lock().push(tx);
        rx
    }
    fn emit(&self, ev: &StreamResponse) {
        self.subs.lock().retain(|s| s.send(ev.clone()).is_ok());
    }
    fn close(&self) {
        self.subs.lock().clear();
    }
}

struct CloseGuard(Arc<Live>);
impl Drop for CloseGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

enum Action {
    Fresh(Input),
    Resume { interruption: Box<RunInterruption>, decisions: Decisions },
}

enum Outcome {
    None,
    Completed(Value),
    Paused(Value),
    Cancelled,
}

struct Begun {
    first: Task,
    rx: UnboundedReceiver<StreamResponse>,
    immediate: bool,
    history_length: Option<usize>,
    task_id: String,
}

struct Inner {
    agent: Agent,
    runner: Runner,
    card: Value,
    cfg: Cfg,
    store: Arc<dyn TaskStore>,
    sessions: DynSessionStore,
    deps: Option<Arc<dyn Any + Send + Sync>>,
    txn: tokio::sync::Mutex<()>,
    live: Mutex<HashMap<String, Arc<Live>>>,
    ctx_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// Configures an [`A2aServer`].
pub struct A2aServerBuilder {
    agent: Agent,
    url: String,
    runner: Option<Runner>,
    name: Option<String>,
    description: Option<String>,
    version: String,
    skills: Vec<AgentSkill>,
    deps: Option<Arc<dyn Any + Send + Sync>>,
    signing: Option<(ed25519_dalek::SigningKey, String, Option<String>)>,
    token: Option<String>,
    allowed_origins: Vec<String>,
    max_body_bytes: usize,
    path: String,
    allow_remote: bool,
    store: Option<Arc<dyn TaskStore>>,
    max_tasks: usize,
    ttl: Duration,
    sessions: Option<DynSessionStore>,
}

impl A2aServerBuilder {
    /// Runner used for runs (limits, hooks, approval signing); default `Runner::new()`.
    pub fn runner(mut self, r: Runner) -> Self {
        self.runner = Some(r);
        self
    }
    /// Card name (default: the agent's name).
    pub fn name(mut self, n: impl Into<String>) -> Self {
        self.name = Some(n.into());
        self
    }
    /// Card description (default: the agent's description).
    pub fn description(mut self, d: impl Into<String>) -> Self {
        self.description = Some(d.into());
        self
    }
    /// The agent's own version shown in the card (default `1.0.0`).
    pub fn version(mut self, v: impl Into<String>) -> Self {
        self.version = v.into();
        self
    }
    /// Add a card skill (default: one skill describing the agent).
    pub fn skill(mut self, s: AgentSkill) -> Self {
        self.skills.push(s);
        self
    }
    /// Application dependencies handed to every run (`RunContext::deps`).
    pub fn deps<T: Any + Send + Sync>(mut self, d: T) -> Self {
        self.deps = Some(Arc::new(d));
        self
    }
    /// Sign the served card with an Ed25519 key (`kid` goes in the JWS header).
    pub fn signing_key(mut self, key: ed25519_dalek::SigningKey, kid: impl Into<String>) -> Self {
        self.signing = Some((key, kid.into(), None));
        self
    }
    /// Advertise a JWK Set URL in the signature header (never fetched by this crate).
    pub fn signing_jku(mut self, jku: impl Into<String>) -> Self {
        if let Some(s) = self.signing.as_mut() {
            s.2 = Some(jku.into());
        }
        self
    }
    /// Require `Authorization: Bearer <token>` on the JSON-RPC endpoint; the card advertises it.
    pub fn bearer_token(mut self, t: impl Into<String>) -> Self {
        self.token = Some(t.into());
        self
    }
    /// Browser `Origin` values allowed to call the endpoint (default none).
    pub fn allowed_origin(mut self, o: impl Into<String>) -> Self {
        self.allowed_origins.push(o.into());
        self
    }
    /// Request body limit in bytes (default 4 MiB).
    pub fn max_body_bytes(mut self, n: usize) -> Self {
        self.max_body_bytes = n;
        self
    }
    /// JSON-RPC path (default `/`).
    pub fn path(mut self, p: impl Into<String>) -> Self {
        self.path = p.into();
        self
    }
    /// Permit [`A2aServer::serve`] on a non-loopback address without a bearer token.
    pub fn allow_remote(mut self, yes: bool) -> Self {
        self.allow_remote = yes;
        self
    }
    /// Use a custom task store (the `max_tasks` / `task_ttl` options then do not apply).
    pub fn task_store(mut self, s: Arc<dyn TaskStore>) -> Self {
        self.store = Some(s);
        self
    }
    /// Capacity of the default in-memory store (default 1000).
    pub fn max_tasks(mut self, n: usize) -> Self {
        self.max_tasks = n;
        self
    }
    /// Idle expiry of the default in-memory store (default 1 hour).
    pub fn task_ttl(mut self, d: Duration) -> Self {
        self.ttl = d;
        self
    }
    /// Session store keeping each context's conversation (default: in memory, unbounded).
    pub fn session_store(mut self, s: DynSessionStore) -> Self {
        self.sessions = Some(s);
        self
    }

    /// Validate and build the server (and sign the card when a key was given).
    pub fn build(self) -> Result<A2aServer, A2aError> {
        if !(self.url.starts_with("http://") || self.url.starts_with("https://")) {
            return Err(A2aError::invalid_params("The server url must be the public http(s) URL of the agent."));
        }
        if !self.path.starts_with('/') {
            return Err(A2aError::invalid_params("path must start with '/'."));
        }
        let name = self.name.clone().unwrap_or_else(|| self.agent.name()).trim().to_string();
        let description = self.description.clone().unwrap_or_else(|| {
            let d = self.agent.description();
            if d.is_empty() { format!("Nexura agent {name}.") } else { d }
        });
        let skills = if self.skills.is_empty() {
            let id: String = self.agent.name().to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
            vec![AgentSkill::new(id, self.agent.name(), description.clone(), vec!["agent".into()])]
        } else {
            self.skills.clone()
        };
        let modes = vec!["text/plain".to_string(), "application/json".to_string()];
        let mut card = AgentCard {
            name,
            description,
            version: self.version.clone(),
            supported_interfaces: vec![AgentInterface::jsonrpc(self.url.clone())],
            documentation_url: None,
            capabilities: AgentCapabilities { streaming: Some(true), push_notifications: Some(false), extended_agent_card: Some(false), extensions: vec![] },
            security_schemes: Map::new(),
            security_requirements: vec![],
            default_input_modes: modes.clone(),
            default_output_modes: modes,
            skills,
            signatures: vec![],
            extra: Map::new(),
        };
        if self.token.is_some() {
            let (s, r) = AgentCard::bearer_security();
            card.security_schemes = s;
            card.security_requirements = r;
        }
        if let Some((key, kid, jku)) = &self.signing {
            card = sign_agent_card(&card, key, kid, jku.as_deref())?;
        }
        let card = serde_json::to_value(&card).map_err(|e| A2aError::internal(e.to_string()))?;
        let store: Arc<dyn TaskStore> = self.store.unwrap_or_else(|| Arc::new(InMemoryTaskStore::new(self.max_tasks, self.ttl)));
        let sessions: DynSessionStore = self.sessions.unwrap_or_else(|| Arc::new(InMemorySessionStore::new()));
        Ok(A2aServer {
            inner: Arc::new(Inner {
                agent: self.agent,
                runner: self.runner.unwrap_or_default(),
                card,
                cfg: Cfg { token: self.token, allowed_origins: self.allowed_origins, max_body_bytes: self.max_body_bytes, path: self.path, allow_remote: self.allow_remote },
                store,
                sessions,
                deps: self.deps,
                txn: tokio::sync::Mutex::new(()),
                live: Mutex::new(HashMap::new()),
                ctx_locks: Mutex::new(HashMap::new()),
            }),
        })
    }
}

/// Serves one Nexura agent as an A2A agent. Cheap to clone.
#[derive(Clone)]
pub struct A2aServer {
    inner: Arc<Inner>,
}

impl A2aServer {
    /// Start configuring a server for `agent`, reachable at the public `url` of its JSON-RPC
    /// endpoint (written into the card).
    pub fn builder(agent: Agent, url: impl Into<String>) -> A2aServerBuilder {
        A2aServerBuilder {
            agent,
            url: url.into(),
            runner: None,
            name: None,
            description: None,
            version: "1.0.0".into(),
            skills: vec![],
            deps: None,
            signing: None,
            token: None,
            allowed_origins: vec![],
            max_body_bytes: 4 * 1024 * 1024,
            path: "/".into(),
            allow_remote: false,
            store: None,
            max_tasks: 1000,
            ttl: Duration::from_secs(3600),
            sessions: None,
        }
    }

    /// The served agent card as JSON (signed when a key was configured).
    pub fn card(&self) -> &Value {
        &self.inner.card
    }

    /// The axum router: the card route and the JSON-RPC route.
    pub fn router(&self) -> Router {
        Router::new()
            .route(CARD_PATH, get(card_handler))
            .route(&self.inner.cfg.path, post(rpc_handler))
            .with_state(self.inner.clone())
    }

    /// Check that binding `addr` is allowed: loopback always; anything else needs a bearer
    /// token or `allow_remote(true)`.
    pub fn check_bind(&self, addr: &SocketAddr) -> Result<(), A2aError> {
        if addr.ip().is_loopback() || self.inner.cfg.token.is_some() || self.inner.cfg.allow_remote {
            Ok(())
        } else {
            Err(A2aError::invalid_params(format!(
                "Refusing to bind {addr}: it is not a loopback address. Set a bearer token or allow_remote(true)."
            )))
        }
    }

    /// Bind `addr` (see [`check_bind`](Self::check_bind)) and serve until the process ends.
    pub async fn serve(&self, addr: SocketAddr) -> Result<(), A2aError> {
        self.check_bind(&addr)?;
        let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| A2aError::internal(format!("bind failed: {e}")))?;
        axum::serve(listener, self.router()).await.map_err(|e| A2aError::internal(format!("server failed: {e}")))
    }
}

// ---------------------------------------------------------------- helpers

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

fn version_supported(v: &str) -> bool {
    let nums: Option<Vec<u32>> = v.trim().split('.').map(|x| x.parse().ok()).collect();
    match nums.as_deref() {
        Some([1, ..]) if nums.as_ref().is_some_and(|n| n.len() <= 3) => true,
        Some([0, 3, ..]) if nums.as_ref().is_some_and(|n| n.len() <= 3) => true,
        _ => false,
    }
}

fn map_store(e: StoreError) -> A2aError {
    match e {
        StoreError::Full => A2aError::internal("Server busy: too many running tasks."),
        StoreError::Backend(_) => A2aError::internal("Internal error"),
    }
}

fn envelope_ok(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn envelope_err(id: &Value, e: &A2aError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": e.to_value()})
}

fn json_response(status: StatusCode, body: &Value, extra: &[(&'static str, &'static str)]) -> Response {
    let mut r = (status, body.to_string()).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    for (k, v) in extra {
        r.headers_mut().insert(*k, HeaderValue::from_static(v));
    }
    r
}

fn snapshot(rec: &TaskRecord, history_length: Option<usize>) -> Task {
    let mut t = rec.task.clone();
    if let Some(n) = history_length {
        let len = t.history.len();
        t.history = t.history.split_off(len.saturating_sub(n));
    }
    t
}

fn status_event(t: &Task) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent { task_id: t.id.clone(), context_id: t.context_id.clone(), status: t.status.clone(), metadata: None })
}

fn set_state(rec: &mut TaskRecord, state: TaskState, message: Option<Message>) -> StreamResponse {
    rec.task.status = TaskStatus::new(state, message);
    status_event(&rec.task)
}

fn output_parts(v: &Value) -> Vec<Part> {
    match v {
        Value::String(s) => vec![Part::text(s.clone())],
        Value::Null => vec![Part::text("")],
        Value::Object(_) | Value::Array(_) => vec![Part::data(v.clone())],
        other => vec![Part::text(other.to_string())],
    }
}

fn input_from(msg: &Message) -> Result<Input, A2aError> {
    let mut texts = vec![];
    let mut atts = vec![];
    for p in &msg.parts {
        if let Some(t) = &p.text {
            texts.push(t.clone());
        } else if let Some(d) = &p.data {
            texts.push(d.to_string());
        } else if let Some(raw) = &p.raw {
            p.decode_raw()?;
            let mut a = Attachment::base64(p.media_type.clone().unwrap_or_else(|| "application/octet-stream".into()), raw.clone());
            a.name = p.filename.clone();
            atts.push(InputPart::Attachment(a));
        } else if let Some(u) = &p.url {
            let mut a = Attachment::url(p.media_type.clone().unwrap_or_else(|| "application/octet-stream".into()), u.clone());
            a.name = p.filename.clone();
            atts.push(InputPart::Attachment(a));
        }
    }
    let mut parts = vec![];
    if !texts.is_empty() {
        parts.push(InputPart::Text(texts.join("\n\n")));
    }
    parts.extend(atts);
    Ok(Input::Parts(parts))
}

fn redact(msg: &Message, ctx: &str, task: &str) -> Message {
    let mut m = msg.clone();
    for p in &mut m.parts {
        if p.raw.is_some() {
            *p = Part::text(format!("[attachment {} omitted]", p.filename.clone().or(p.media_type.clone()).unwrap_or_default()));
        }
    }
    m.context_id = Some(ctx.to_string());
    m.task_id = Some(task.to_string());
    m
}

fn pending_list(i: &RunInterruption) -> Result<Vec<Value>, NexuraError> {
    let digests = i.pending_digests()?;
    let questions: HashMap<String, String> = i.questions().into_iter().collect();
    Ok(i.pending
        .iter()
        .map(|c| {
            let mut o = json!({"key": c.id, "tool": c.name, "arguments": c.arguments, "digest": digests[&c.id]});
            match questions.get(&c.id) {
                Some(q) => {
                    o["kind"] = "question".into();
                    o["question"] = q.clone().into();
                }
                None => o["kind"] = "approval".into(),
            }
            o
        })
        .collect())
}

fn approval_message(rec: &TaskRecord, i: &RunInterruption) -> Result<Message, NexuraError> {
    let pending = pending_list(i)?;
    let mut text = String::new();
    let approvals: Vec<String> =
        pending.iter().filter(|c| c["kind"] == "approval").map(|c| format!("{}: {}({})", c["key"].as_str().unwrap_or(""), c["tool"].as_str().unwrap_or(""), c["arguments"])).collect();
    if !approvals.is_empty() {
        text.push_str(&format!(
            "Approval needed before running: {}. Reply on this task with a data part {{\"approve\": [keys] | true, \"reject\": {{key: reason}}}}; every call needs a decision.",
            approvals.join("; ")
        ));
    }
    for c in pending.iter().filter(|c| c["kind"] == "question") {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&format!(
            "The agent asks ({}): {} Answer with a data part {{\"answers\": {{\"{}\": \"...\"}}}}, or reply with plain text when it is the only pending call.",
            c["key"].as_str().unwrap_or(""),
            c["question"].as_str().unwrap_or(""),
            c["key"].as_str().unwrap_or("")
        ));
    }
    Ok(Message::agent(vec![Part::text(text), Part::data(json!({"pendingApprovals": pending}))], &rec.task.context_id, &rec.task.id))
}

fn str_map(v: Option<&Value>, what: &str) -> Result<BTreeMap<String, String>, A2aError> {
    match v {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(m)) => m
            .iter()
            .map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())).ok_or_else(|| A2aError::invalid_params(format!("'{what}' must map each key to a string."))))
            .collect(),
        _ => Err(A2aError::invalid_params(format!("'{what}' must map each key to a string."))),
    }
}

/// Turn an approval message into runner decisions bound to the stored pause.
fn parse_decisions(interruption: &RunInterruption, msg: &Message) -> Result<Decisions, A2aError> {
    let digests = interruption.pending_digests().map_err(|_| A2aError::internal("Internal error"))?;
    let questions: HashSet<String> = interruption.questions().into_iter().map(|(k, _)| k).collect();
    let raw = msg.parts.iter().filter_map(|p| p.data.as_ref()).find(|d| d.as_object().is_some_and(|o| ["approve", "reject", "answers"].iter().any(|k| o.contains_key(*k))));
    let Some(raw) = raw else {
        // A plain-text reply answers a lone pending question.
        let text = msg.text();
        if digests.len() == 1 && questions.len() == 1 && !text.is_empty() {
            let id = digests.keys().next().cloned().unwrap_or_default();
            return Ok(Decisions::new().answer(id, text).actor("a2a"));
        }
        return Err(A2aError::invalid_params("This task is waiting for input; send a data part with 'approve', 'reject' and/or 'answers'."));
    };
    let reject = str_map(raw.get("reject"), "reject")?;
    let answers = str_map(raw.get("answers"), "answers")?;
    if answers.keys().any(|k| !questions.contains(k)) {
        return Err(A2aError::invalid_params("'answers' names a call that is not a pending question."));
    }
    if reject.keys().any(|k| !digests.contains_key(k)) {
        return Err(A2aError::invalid_params("'reject' names a call that is not pending."));
    }
    let chosen: BTreeMap<String, String> = match raw.get("approve") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(Value::Bool(true)) => digests.iter().filter(|(k, _)| !reject.contains_key(*k) && !answers.contains_key(*k) && !questions.contains(*k)).map(|(k, d)| (k.clone(), d.clone())).collect(),
        Some(Value::Bool(false)) => BTreeMap::new(),
        Some(Value::Array(keys)) => {
            let mut m = BTreeMap::new();
            for k in keys {
                let k = k.as_str().ok_or_else(|| A2aError::invalid_params("'approve' must be true, a list of keys or {key: digest}."))?;
                match digests.get(k) {
                    Some(d) if !questions.contains(k) => m.insert(k.to_string(), d.clone()),
                    _ => return Err(A2aError::invalid_params("'approve' names a call that is not pending or cannot be approved.")),
                };
            }
            m
        }
        Some(Value::Object(map)) => {
            let mut m = BTreeMap::new();
            for (k, d) in map {
                let d = d.as_str().ok_or_else(|| A2aError::invalid_params("'approve' must be true, a list of keys or {key: digest}."))?;
                match digests.get(k) {
                    Some(want) if ct_eq(d.as_bytes(), want.as_bytes()) => m.insert(k.clone(), want.clone()),
                    _ => return Err(A2aError::invalid_params(format!("Approval for '{k}' does not match the pending action; the arguments changed after review."))),
                };
            }
            m
        }
        Some(_) => return Err(A2aError::invalid_params("'approve' must be true, a list of keys or {key: digest}.")),
    };
    let mut decided: Vec<&String> = chosen.keys().chain(reject.keys()).chain(answers.keys()).collect();
    decided.sort();
    let unique: HashSet<&String> = decided.iter().copied().collect();
    if unique.len() != decided.len() || unique.len() != digests.len() {
        let pending: Vec<&String> = digests.keys().collect();
        return Err(A2aError::invalid_params(format!("Decide every pending call exactly once (approve, reject or answer). Pending: {pending:?}; decided: {decided:?}.")));
    }
    let mut d = Decisions::new().actor("a2a");
    for (k, dig) in chosen {
        d = d.approve(k, dig);
    }
    for (k, r) in reject {
        d = d.reject(k, r);
    }
    for (k, a) in answers {
        d = d.answer(k, a);
    }
    Ok(d)
}

// ---------------------------------------------------------------- core logic

impl Inner {
    fn live_for(&self, id: &str) -> Arc<Live> {
        self.live.lock().entry(id.to_string()).or_insert_with(|| Arc::new(Live::new())).clone()
    }

    fn ctx_lock(&self, ctx: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut g = self.ctx_locks.lock();
        g.retain(|_, l| Arc::strong_count(l) > 1);
        g.entry(ctx.to_string()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone()
    }

    /// Read-modify-write one task under the transaction lock, emitting the returned events in
    /// order. Terminal tasks are never modified (returns `false`).
    async fn transition<F>(&self, id: &str, f: F) -> bool
    where
        F: FnOnce(&mut TaskRecord) -> Vec<StreamResponse>,
    {
        let _g = self.txn.lock().await;
        let Ok(Some(mut rec)) = self.store.get(id).await else { return false };
        if rec.task.status.state.is_terminal() {
            return false;
        }
        let events = f(&mut rec);
        let terminal = rec.task.status.state.is_terminal();
        if self.store.put(rec).await.is_err() {
            return false;
        }
        if let Some(live) = self.live.lock().get(id).cloned() {
            for e in &events {
                live.emit(e);
            }
        }
        if terminal {
            self.live.lock().remove(id);
        }
        true
    }

    async fn begin(self: &Arc<Self>, params: &Value, v03: bool) -> Result<Begun, A2aError> {
        let params = params.as_object().ok_or_else(|| A2aError::invalid_params("params must be an object."))?;
        let msg = Message::from_wire_client(params.get("message").unwrap_or(&Value::Null), v03)?;
        let config = match params.get("configuration") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(o)) => o.clone(),
            Some(_) => return Err(A2aError::invalid_params("'configuration' must be an object.")),
        };
        let history_length = match config.get("historyLength") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_u64().ok_or_else(|| A2aError::invalid_params("historyLength must be a non-negative integer."))? as usize),
        };
        let mut immediate = config.get("returnImmediately").and_then(Value::as_bool).unwrap_or(false);
        if v03 {
            if let Some(b) = config.get("blocking").and_then(Value::as_bool) {
                immediate = !b;
            }
        }
        let _g = self.txn.lock().await;
        let (task_id, ctx_id, action, first) = if let Some(task_id) = msg.task_id.clone() {
            let mut rec = self.store.get(&task_id).await.map_err(map_store)?.ok_or_else(A2aError::task_not_found)?;
            if msg.context_id.as_ref().is_some_and(|c| *c != rec.task.context_id) {
                return Err(A2aError::invalid_params("contextId does not match the task."));
            }
            let interruption = match (&rec.task.status.state, &rec.interruption) {
                (TaskState::InputRequired, Some(i)) => i.clone(),
                _ => {
                    return Err(A2aError::invalid_params(format!(
                        "Task is {} and cannot take new messages; start a new task in the same contextId.",
                        rec.task.status.state
                    )))
                }
            };
            let decisions = parse_decisions(&interruption, &msg)?;
            rec.task.history.push(msg.clone());
            rec.task.status = TaskStatus::new(TaskState::Working, None);
            let first = snapshot(&rec, None);
            self.store.put(rec.clone()).await.map_err(map_store)?;
            (task_id, rec.task.context_id.clone(), Action::Resume { interruption: Box::new(interruption), decisions }, first)
        } else {
            let input = input_from(&msg)?;
            let ctx_id = msg.context_id.clone().unwrap_or_else(new_id);
            let task_id = new_id();
            let task = Task {
                id: task_id.clone(),
                context_id: ctx_id.clone(),
                status: TaskStatus::new(TaskState::Submitted, None),
                artifacts: vec![],
                history: vec![redact(&msg, &ctx_id, &task_id)],
                metadata: None,
            };
            let rec = TaskRecord { task, interruption: None };
            let first = snapshot(&rec, None);
            self.store.put(rec).await.map_err(map_store)?;
            (task_id, ctx_id, Action::Fresh(input), first)
        };
        let live = self.live_for(&task_id);
        let rx = live.subscribe();
        let cancel = CancellationToken::new();
        *live.cancel.lock() = Some(cancel.clone());
        let me = self.clone();
        let (tid, l2) = (task_id.clone(), live.clone());
        let handle = tokio::spawn(async move { me.run(tid, ctx_id, action, l2, cancel).await });
        *live.join.lock() = Some(handle);
        Ok(Begun { first, rx, immediate, history_length, task_id })
    }

    async fn run(self: Arc<Self>, id: String, ctx_id: String, action: Action, live: Arc<Live>, cancel: CancellationToken) {
        let _close = CloseGuard(live.clone());
        // Runs in one context are serialized so none overwrites another's session.
        let lock = self.ctx_lock(&ctx_id);
        let _ctx = lock.lock().await;
        if matches!(action, Action::Fresh(_)) && !self.transition(&id, |rec| vec![set_state(rec, TaskState::Working, None)]).await {
            return;
        }
        let mut exec = ExecutionContext::new();
        exec.cancel = cancel;
        exec.agent_name = Some(self.agent.name());
        let mut cfg = RunConfig::default().with_session(ctx_id.clone()).with_session_store(self.sessions.clone()).with_exec(exec);
        cfg.deps = self.deps.clone();
        let mut stream: BoxStream<'static, nexura_core::Result<nexura_agents::RunEvent>> = match action {
            Action::Fresh(input) => self.runner.run_streamed_with(&self.agent, input, cfg),
            Action::Resume { interruption, decisions } => self.runner.resume_streamed(&self.agent, &interruption, decisions, cfg),
        };
        let mut outcome = Outcome::None;
        let mut error: Option<NexuraError> = None;
        let mut run_id: Option<String> = None;
        while let Some(item) = stream.next().await {
            match item {
                Err(e) => error = Some(e),
                Ok(ev) => {
                    let rid = run_id.get_or_insert_with(|| ev.run_id.clone()).clone();
                    match ev.kind {
                        RunEventType::ToolStarted => {
                            let name = ev.data.get("tool_name").and_then(Value::as_str).unwrap_or("tool").to_string();
                            let (c, i) = (ctx_id.clone(), id.clone());
                            self.transition(&id, move |rec| {
                                let m = Message::agent(vec![Part::text(format!("Running tool '{name}'."))], &c, &i);
                                vec![set_state(rec, TaskState::Working, Some(m))]
                            })
                            .await;
                        }
                        RunEventType::RunPaused if ev.is_terminal() && ev.run_id == rid => {
                            outcome = Outcome::Paused(ev.data.get("interruption").cloned().unwrap_or(Value::Null));
                        }
                        RunEventType::RunCompleted if ev.is_terminal() && ev.run_id == rid => {
                            outcome = Outcome::Completed(ev.data.get("output_value").cloned().unwrap_or(Value::Null));
                        }
                        RunEventType::RunCancelled if ev.is_terminal() && ev.run_id == rid => outcome = Outcome::Cancelled,
                        _ => {}
                    }
                }
            }
        }
        self.finish(&id, &ctx_id, outcome, error).await;
    }

    async fn finish(&self, id: &str, ctx_id: &str, outcome: Outcome, error: Option<NexuraError>) {
        let failed = |rec: &mut TaskRecord| {
            rec.interruption = None;
            let m = Message::agent(vec![Part::text(FAILED_TEXT)], &rec.task.context_id, &rec.task.id);
            rec.task.history.push(m.clone());
            vec![set_state(rec, TaskState::Failed, Some(m))]
        };
        if let Some(e) = error {
            match e {
                NexuraError::ApprovalDecision(msg) => {
                    // The decisions did not fit the stored pause; it stays open for a retry.
                    let text = format!("The decision was refused: {}", nexura_core::http::safe_error_snippet(&msg, &[]));
                    self.transition(id, |rec| {
                        let m = Message::agent(vec![Part::text(text)], &rec.task.context_id, &rec.task.id);
                        rec.task.history.push(m.clone());
                        vec![set_state(rec, TaskState::InputRequired, Some(m))]
                    })
                    .await;
                }
                NexuraError::Cancelled => {
                    self.transition(id, |rec| {
                        rec.interruption = None;
                        vec![set_state(rec, TaskState::Canceled, None)]
                    })
                    .await;
                }
                other => {
                    tracing::warn!(task = id, context = ctx_id, code = other.code(), "A2A run failed");
                    self.transition(id, failed).await;
                }
            }
            return;
        }
        match outcome {
            Outcome::Completed(v) => {
                self.transition(id, |rec| {
                    let artifact = Artifact { artifact_id: new_id(), name: Some("output".into()), description: None, parts: output_parts(&v), metadata: None };
                    rec.task.artifacts.push(artifact.clone());
                    rec.interruption = None;
                    let upd = StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                        task_id: rec.task.id.clone(),
                        context_id: rec.task.context_id.clone(),
                        artifact,
                        append: false,
                        last_chunk: true,
                        metadata: None,
                    });
                    vec![upd, set_state(rec, TaskState::Completed, None)]
                })
                .await;
            }
            Outcome::Paused(v) => match RunInterruption::from_value(&v) {
                Ok(i) => {
                    self.transition(id, |rec| match approval_message(rec, &i) {
                        Ok(m) => {
                            rec.task.history.push(m.clone());
                            rec.interruption = Some(i);
                            vec![set_state(rec, TaskState::InputRequired, Some(m))]
                        }
                        Err(_) => failed(rec),
                    })
                    .await;
                }
                Err(_) => {
                    self.transition(id, failed).await;
                }
            },
            Outcome::Cancelled => {
                self.transition(id, |rec| {
                    rec.interruption = None;
                    vec![set_state(rec, TaskState::Canceled, None)]
                })
                .await;
            }
            Outcome::None => {
                self.transition(id, failed).await;
            }
        }
    }

    async fn send(self: &Arc<Self>, params: &Value, v03: bool) -> Result<Task, A2aError> {
        let mut b = self.begin(params, v03).await?;
        if !b.immediate {
            // A dropped client does not cancel the run: it is its own task.
            while b.rx.recv().await.is_some() {}
        }
        let _g = self.txn.lock().await;
        let rec = self.store.get(&b.task_id).await.map_err(map_store)?.ok_or_else(A2aError::task_not_found)?;
        Ok(snapshot(&rec, b.history_length))
    }

    async fn get_task(&self, params: &Value) -> Result<Task, A2aError> {
        let p = params.as_object().ok_or_else(|| A2aError::invalid_params("params must be an object."))?;
        let id = check_id(p.get("id").unwrap_or(&Value::Null), "id")?;
        let hl = history_length(p)?;
        let _g = self.txn.lock().await;
        let rec = self.store.get(&id).await.map_err(map_store)?.ok_or_else(A2aError::task_not_found)?;
        Ok(snapshot(&rec, hl))
    }

    async fn list_tasks(&self, params: &Value) -> Result<Value, A2aError> {
        let p = params.as_object().ok_or_else(|| A2aError::invalid_params("params must be an object."))?;
        let page_size = match p.get("pageSize") {
            None | Some(Value::Null) => 50,
            Some(v) => match v.as_u64() {
                Some(n) if (1..=100).contains(&n) => n as usize,
                _ => return Err(A2aError::invalid_params("pageSize must be between 1 and 100.")),
            },
        };
        let offset: usize = match p.get("pageToken") {
            None | Some(Value::Null) => 0,
            Some(Value::String(s)) if s.is_empty() => 0,
            Some(Value::String(s)) => s.parse().map_err(|_| A2aError::invalid_params("Invalid pageToken."))?,
            Some(_) => return Err(A2aError::invalid_params("Invalid pageToken.")),
        };
        let hl = history_length(p)?;
        let mut filter = TaskFilter::default();
        match p.get("contextId") {
            None | Some(Value::Null) => {}
            Some(v) => filter.context_id = Some(check_id(v, "contextId")?),
        }
        match p.get("status") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => {
                let st = TaskState::from_wire(s);
                if st == TaskState::Unspecified {
                    return Err(A2aError::invalid_params("Unknown task state."));
                }
                filter.state = Some(st);
            }
            Some(_) => return Err(A2aError::invalid_params("status must be a task state.")),
        }
        let after = match p.get("statusTimestampAfter") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(chrono::DateTime::parse_from_rfc3339(s).map_err(|_| A2aError::invalid_params("statusTimestampAfter must be an ISO 8601 timestamp."))?),
            Some(_) => return Err(A2aError::invalid_params("statusTimestampAfter must be an ISO 8601 timestamp.")),
        };
        let include_artifacts = p.get("includeArtifacts").and_then(Value::as_bool).unwrap_or(false);
        let _g = self.txn.lock().await;
        let mut recs = self.store.list(&filter).await.map_err(map_store)?;
        if let Some(after) = after {
            recs.retain(|r| r.task.status.timestamp.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).is_some_and(|t| t > after));
        }
        let total = recs.len();
        let page: Vec<Value> = recs
            .iter()
            .skip(offset)
            .take(page_size)
            .map(|r| {
                let mut t = snapshot(r, hl.or(Some(0)));
                if hl.is_none() {
                    t.history.clear();
                }
                if !include_artifacts {
                    t.artifacts.clear();
                }
                serde_json::to_value(t).unwrap_or(Value::Null)
            })
            .collect();
        let next = if offset + page.len() < total { (offset + page.len()).to_string() } else { String::new() };
        Ok(json!({"tasks": page, "nextPageToken": next, "pageSize": page.len(), "totalSize": total}))
    }

    async fn cancel_task(&self, params: &Value) -> Result<Task, A2aError> {
        let p = params.as_object().ok_or_else(|| A2aError::invalid_params("params must be an object."))?;
        let id = check_id(p.get("id").unwrap_or(&Value::Null), "id")?;
        let live = {
            let _g = self.txn.lock().await;
            let mut rec = self.store.get(&id).await.map_err(map_store)?.ok_or_else(A2aError::task_not_found)?;
            if rec.task.status.state.is_terminal() {
                return Err(A2aError::new(code::TASK_NOT_CANCELABLE, "Task cannot be canceled"));
            }
            rec.interruption = None;
            let ev = set_state(&mut rec, TaskState::Canceled, None);
            self.store.put(rec).await.map_err(map_store)?;
            let live = self.live.lock().remove(&id);
            if let Some(l) = &live {
                l.emit(&ev);
            }
            live
        };
        if let Some(live) = live {
            if let Some(c) = live.cancel.lock().take() {
                c.cancel();
            }
            let join = live.join.lock().take();
            if let Some(j) = join {
                let _ = tokio::time::timeout(Duration::from_secs(5), j).await;
            }
            live.close();
        }
        let _g = self.txn.lock().await;
        let rec = self.store.get(&id).await.map_err(map_store)?.ok_or_else(A2aError::task_not_found)?;
        Ok(snapshot(&rec, None))
    }

    async fn subscribe(&self, params: &Value) -> Result<(Task, Option<UnboundedReceiver<StreamResponse>>), A2aError> {
        let p = params.as_object().ok_or_else(|| A2aError::invalid_params("params must be an object."))?;
        let id = check_id(p.get("id").unwrap_or(&Value::Null), "id")?;
        let _g = self.txn.lock().await;
        let rec = self.store.get(&id).await.map_err(map_store)?.ok_or_else(A2aError::task_not_found)?;
        let st = rec.task.status.state;
        if st.is_terminal() {
            return Err(A2aError::unsupported("The task is in a terminal state and cannot be subscribed to."));
        }
        let rx = if matches!(st, TaskState::Working | TaskState::Submitted) { Some(self.live_for(&id).subscribe()) } else { None };
        Ok((snapshot(&rec, None), rx))
    }
}

fn history_length(p: &Map<String, Value>) -> Result<Option<usize>, A2aError> {
    match p.get("historyLength") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(|n| Some(n as usize)).ok_or_else(|| A2aError::invalid_params("historyLength must be a non-negative integer.")),
    }
}

// ---------------------------------------------------------------- HTTP

async fn card_handler(State(s): State<Arc<Inner>>) -> Response {
    json_response(StatusCode::OK, &s.card, &[("cache-control", "no-cache")])
}

fn sse_response(id: Value, v03: bool, first: StreamResponse, rx: Option<UnboundedReceiver<StreamResponse>>) -> Response {
    let rest = futures::stream::unfold(rx, |rx| async move {
        let mut rx = rx?;
        rx.recv().await.map(|e| (e, Some(rx)))
    });
    let stream = futures::stream::once(async move { first }).chain(rest).map(move |ev| {
        let result = if v03 { ev.to_v03() } else { serde_json::to_value(&ev).unwrap_or(Value::Null) };
        Ok::<Event, Infallible>(Event::default().data(envelope_ok(&id, result).to_string()))
    });
    Sse::new(stream).into_response()
}

async fn rpc_handler(State(s): State<Arc<Inner>>, headers: HeaderMap, body: Body) -> Response {
    let null = Value::Null;
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if !s.cfg.allowed_origins.iter().any(|o| o == origin) {
            return json_response(StatusCode::FORBIDDEN, &envelope_err(&null, &A2aError::new(code::INVALID_REQUEST, "Origin not allowed")), &[]);
        }
    }
    if let Some(token) = &s.cfg.token {
        let supplied = headers.get(header::AUTHORIZATION).map(|v| v.as_bytes()).unwrap_or_default();
        if !ct_eq(supplied, format!("Bearer {token}").as_bytes()) {
            return json_response(StatusCode::UNAUTHORIZED, &envelope_err(&null, &A2aError::new(code::INVALID_REQUEST, "Unauthorized")), &[("www-authenticate", "Bearer")]);
        }
    }
    let bytes = match axum::body::to_bytes(body, s.cfg.max_body_bytes).await {
        Ok(b) => b,
        Err(_) => return json_response(StatusCode::PAYLOAD_TOO_LARGE, &envelope_err(&null, &A2aError::new(code::INVALID_REQUEST, "Payload too large")), &[]),
    };
    let msg: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return json_response(StatusCode::OK, &envelope_err(&null, &A2aError::new(code::PARSE_ERROR, "Invalid JSON payload")), &[]),
    };
    let version = headers.get(VERSION_HEADER).and_then(|v| v.to_str().ok()).map(str::to_string);
    dispatch(s, msg, version).await
}

async fn dispatch(s: Arc<Inner>, msg: Value, version: Option<String>) -> Response {
    let ok = |id: &Value, r: Value| json_response(StatusCode::OK, &envelope_ok(id, r), &[]);
    let fail = |id: &Value, e: &A2aError| json_response(StatusCode::OK, &envelope_err(id, e), &[]);
    let Some(obj) = msg.as_object() else {
        return fail(&Value::Null, &A2aError::new(code::INVALID_REQUEST, "Batch and non-object requests are not supported"));
    };
    let id = match obj.get("id") {
        Some(v @ (Value::String(_) | Value::Number(_))) => v.clone(),
        _ => Value::Null,
    };
    let method = obj.get("method").and_then(Value::as_str);
    let params_ok = obj.get("params").is_none_or(Value::is_object);
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_none() || !obj.contains_key("id") || !params_ok {
        return fail(&id, &A2aError::new(code::INVALID_REQUEST, "Invalid request"));
    }
    let method = method.unwrap_or_default();
    if let Some(v) = &version {
        if !version_supported(v) {
            return fail(&id, &A2aError::new(code::VERSION_NOT_SUPPORTED, "Version not supported").with_data(json!({"supported": [PROTOCOL_VERSION, LEGACY_PROTOCOL_VERSION]})));
        }
    }
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
    let Some((m, v03)) = RpcMethod::parse(method) else {
        let e = if PUSH_METHODS.contains(&method) {
            A2aError::new(code::PUSH_NOT_SUPPORTED, "Push Notification is not supported")
        } else if EXTENDED_CARD_METHODS.contains(&method) {
            A2aError::new(code::EXTENDED_CARD_NOT_CONFIGURED, "Authenticated Extended Card is not configured")
        } else {
            A2aError::new(code::METHOD_NOT_FOUND, "Method not found")
        };
        return fail(&id, &e);
    };
    let task_result = |t: Task, wrap: bool| -> Value {
        if v03 {
            t.to_v03()
        } else if wrap {
            json!({"task": t})
        } else {
            serde_json::to_value(t).unwrap_or(Value::Null)
        }
    };
    match m {
        RpcMethod::SendMessage => match s.send(&params, v03).await {
            Ok(t) => ok(&id, task_result(t, true)),
            Err(e) => fail(&id, &e),
        },
        RpcMethod::SendStreamingMessage => match s.begin(&params, v03).await {
            Ok(b) => sse_response(id, v03, StreamResponse::Task(b.first), Some(b.rx)),
            Err(e) => fail(&id, &e),
        },
        RpcMethod::GetTask => match s.get_task(&params).await {
            Ok(t) => ok(&id, task_result(t, false)),
            Err(e) => fail(&id, &e),
        },
        RpcMethod::CancelTask => match s.cancel_task(&params).await {
            Ok(t) => ok(&id, task_result(t, false)),
            Err(e) => fail(&id, &e),
        },
        RpcMethod::ListTasks => match s.list_tasks(&params).await {
            Ok(r) => ok(&id, r),
            Err(e) => fail(&id, &e),
        },
        RpcMethod::SubscribeToTask => match s.subscribe(&params).await {
            Ok((t, rx)) => sse_response(id, v03, StreamResponse::Task(t), rx),
            Err(e) => fail(&id, &e),
        },
    }
}
