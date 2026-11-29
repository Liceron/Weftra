//! A2A client over `nexura_core::http::HttpTransport`.
//!
//! The client speaks 1.0 when the card offers a 1.0 JSON-RPC interface and falls back to the
//! 0.3 method names and shapes for older cards. Responses are capped at [`MAX_RESPONSE_BYTES`].
//! A card that points at another origin than the configured URL is refused unless the host was
//! allowed with [`A2aClientBuilder::allow_host`]; an `https` URL never downgrades to `http`.
//! When card keys are configured, an unsigned or badly signed card is never cached or used.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use nexura_core::http::{safe_error_snippet, sse_stream, DynTransport, HttpRequest};
use nexura_core::{NexuraError, Tool, ToolContext, ToolOutput, ToolSpec};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use crate::card::AgentCard;
use crate::protocol::*;
use crate::signing::{default_algorithms, verify_agent_card, TrustedKeys};

/// Maximum accepted response (and stream event) size: 8 MiB.
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const ERROR_TEXT_LIMIT: usize = 2000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wire {
    V1,
    V03,
}

/// A pending approval or question from an `input-required` task.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingApproval {
    /// Key to use in decisions (the tool call id).
    pub key: String,
    /// Tool the agent wants to run.
    pub tool: String,
    /// Arguments of the call.
    pub arguments: Value,
    /// Digest binding an approval to this exact action.
    pub digest: String,
    /// Question text when this is an `ask_user` question.
    pub question: Option<String>,
}

impl PendingApproval {
    fn from_value(v: &Value) -> Option<Self> {
        Some(Self {
            key: v.get("key")?.as_str()?.to_string(),
            tool: v.get("tool").and_then(Value::as_str).unwrap_or_default().to_string(),
            arguments: v.get("arguments").cloned().unwrap_or(Value::Null),
            digest: v.get("digest").and_then(Value::as_str).unwrap_or_default().to_string(),
            question: v.get("question").and_then(Value::as_str).map(str::to_string),
        })
    }
}

fn values(parts: Option<&Value>) -> (Vec<String>, Vec<Value>) {
    let (mut texts, mut datas) = (vec![], vec![]);
    for p in parts.and_then(Value::as_array).into_iter().flatten() {
        if let Some(t) = p.get("text").and_then(Value::as_str) {
            texts.push(t.to_string());
        } else if let Some(d) = p.get("data") {
            datas.push(d.clone());
        }
    }
    (texts, datas)
}

/// A remote task (or a direct message reply) in a protocol-version-neutral form.
#[derive(Debug, Clone, PartialEq)]
pub struct A2aTask {
    /// Task id (`None` for a plain message reply).
    pub id: Option<String>,
    /// Context id.
    pub context_id: Option<String>,
    /// State (a plain message reply is `Completed`).
    pub state: TaskState,
    /// Text parts of the artifacts, joined with newlines.
    pub text: String,
    /// First structured (data) part of the artifacts.
    pub data: Option<Value>,
    /// Text of the status message.
    pub status_text: String,
    /// Pending approvals / questions when `input-required`.
    pub pending_approvals: Vec<PendingApproval>,
    /// Raw artifacts.
    pub artifacts: Vec<Value>,
    /// The raw task or message object.
    pub raw: Value,
}

impl A2aTask {
    /// `data` when there is no text, else `text`.
    pub fn output(&self) -> Value {
        match &self.data {
            Some(d) if self.text.is_empty() => d.clone(),
            _ => Value::String(self.text.clone()),
        }
    }
    /// Is the task waiting for input or approval?
    pub fn is_input_required(&self) -> bool {
        self.state == TaskState::InputRequired
    }
    /// Is the task completed?
    pub fn is_completed(&self) -> bool {
        self.state == TaskState::Completed
    }

    /// Parse a Task or Message object in the 1.0 or 0.3 JSON shape.
    pub fn from_wire(obj: &Value) -> Result<Self, A2aError> {
        let o = obj.as_object().ok_or_else(|| A2aError::invalid_agent_response("Remote agent returned an invalid task."))?;
        let is_message = !o.contains_key("status") && (o.contains_key("parts") || o.get("kind").and_then(Value::as_str) == Some("message"));
        if is_message {
            let (texts, datas) = values(o.get("parts"));
            return Ok(Self {
                id: o.get("taskId").and_then(Value::as_str).map(str::to_string),
                context_id: o.get("contextId").and_then(Value::as_str).map(str::to_string),
                state: TaskState::Completed,
                text: texts.join("\n"),
                data: datas.into_iter().next(),
                status_text: String::new(),
                pending_approvals: vec![],
                artifacts: vec![],
                raw: obj.clone(),
            });
        }
        let status = o.get("status").and_then(Value::as_object);
        let id = o.get("id").and_then(Value::as_str);
        let (Some(status), Some(id)) = (status, id) else {
            return Err(A2aError::invalid_agent_response("Remote agent returned an invalid task."));
        };
        let state = TaskState::from_wire(status.get("state").and_then(Value::as_str).unwrap_or_default());
        let artifacts: Vec<Value> = o.get("artifacts").and_then(Value::as_array).map(|a| a.iter().filter(|x| x.is_object()).cloned().collect()).unwrap_or_default();
        let (mut texts, mut datas) = (vec![], vec![]);
        for a in &artifacts {
            let (t, d) = values(a.get("parts"));
            texts.extend(t);
            datas.extend(d);
        }
        let (status_texts, status_datas) = values(status.get("message").and_then(|m| m.get("parts")));
        let mut pending = vec![];
        for d in &status_datas {
            if let Some(list) = d.get("pendingApprovals").and_then(Value::as_array) {
                pending = list.iter().filter_map(PendingApproval::from_value).collect();
            }
        }
        Ok(Self {
            id: Some(id.to_string()),
            context_id: o.get("contextId").and_then(Value::as_str).map(str::to_string),
            state,
            text: texts.join("\n"),
            data: datas.into_iter().next(),
            status_text: status_texts.join("\n"),
            pending_approvals: pending,
            artifacts,
            raw: obj.clone(),
        })
    }
}

/// What kind of stream event arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    /// A task snapshot.
    Task,
    /// A direct message.
    Message,
    /// A status update.
    Status,
    /// An artifact update.
    Artifact,
}

/// One streamed update.
#[derive(Debug, Clone, PartialEq)]
pub struct A2aEvent {
    /// Event kind.
    pub kind: EventKind,
    /// Task id.
    pub task_id: Option<String>,
    /// Context id.
    pub context_id: Option<String>,
    /// State (task and status events).
    pub state: Option<TaskState>,
    /// Text of the message / artifact.
    pub text: String,
    /// First data part.
    pub data: Option<Value>,
    /// The task (for `Task` and `Message` events).
    pub task: Option<A2aTask>,
    /// Whether this was the last chunk of an artifact (artifact events).
    pub last_chunk: bool,
    /// The raw result object.
    pub raw: Value,
}

impl A2aEvent {
    /// Does this event announce `input-required`?
    pub fn is_input_required(&self) -> bool {
        self.state == Some(TaskState::InputRequired)
    }

    fn parse(result: &Value) -> Result<Self, A2aError> {
        let bad = || A2aError::invalid_agent_response("Remote agent sent an unknown stream event.");
        let o = result.as_object().ok_or_else(bad)?;
        let kind = o.get("kind").and_then(Value::as_str);
        let field = |wrapper: &str, k: &str| -> Option<Value> { o.get(wrapper).cloned().or_else(|| (kind == Some(k)).then(|| result.clone())) };
        if let Some(t) = field("task", "task") {
            let task = A2aTask::from_wire(&t)?;
            return Ok(Self { kind: EventKind::Task, task_id: task.id.clone(), context_id: task.context_id.clone(), state: Some(task.state), text: task.text.clone(), data: task.data.clone(), task: Some(task), last_chunk: false, raw: result.clone() });
        }
        if let Some(m) = field("message", "message") {
            let task = A2aTask::from_wire(&m)?;
            return Ok(Self { kind: EventKind::Message, task_id: task.id.clone(), context_id: task.context_id.clone(), state: None, text: task.text.clone(), data: task.data.clone(), task: Some(task), last_chunk: false, raw: result.clone() });
        }
        if let Some(u) = field("statusUpdate", "status-update") {
            let st = u.get("status").filter(|s| s.is_object()).ok_or_else(bad)?;
            let (texts, datas) = values(st.get("message").and_then(|m| m.get("parts")));
            return Ok(Self {
                kind: EventKind::Status,
                task_id: u.get("taskId").and_then(Value::as_str).map(str::to_string),
                context_id: u.get("contextId").and_then(Value::as_str).map(str::to_string),
                state: Some(TaskState::from_wire(st.get("state").and_then(Value::as_str).unwrap_or_default())),
                text: texts.join("\n"),
                data: datas.into_iter().next(),
                task: None,
                last_chunk: false,
                raw: result.clone(),
            });
        }
        if let Some(u) = field("artifactUpdate", "artifact-update") {
            let a = u.get("artifact").filter(|s| s.is_object()).ok_or_else(bad)?;
            let (texts, datas) = values(a.get("parts"));
            return Ok(Self {
                kind: EventKind::Artifact,
                task_id: u.get("taskId").and_then(Value::as_str).map(str::to_string),
                context_id: u.get("contextId").and_then(Value::as_str).map(str::to_string),
                state: None,
                text: texts.join("\n"),
                data: datas.into_iter().next(),
                task: None,
                last_chunk: u.get("lastChunk").and_then(Value::as_bool).unwrap_or(false),
                raw: result.clone(),
            });
        }
        Err(bad())
    }
}

/// Options of `send` / `stream`.
#[derive(Debug, Clone, Default)]
pub struct SendOptions {
    /// Continue this task (it must be `input-required`).
    pub task_id: Option<String>,
    /// Continue this conversation context.
    pub context_id: Option<String>,
    /// Limit the returned history to the last N messages.
    pub history_length: Option<u32>,
    /// Return right after the task is accepted instead of waiting for it to finish or pause.
    pub return_immediately: bool,
}

impl SendOptions {
    /// Continue task `id`.
    pub fn task(mut self, id: impl Into<String>) -> Self {
        self.task_id = Some(id.into());
        self
    }
    /// Continue context `id`.
    pub fn context(mut self, id: impl Into<String>) -> Self {
        self.context_id = Some(id.into());
        self
    }
}

/// How to approve pending calls.
#[derive(Debug, Clone, PartialEq)]
pub enum ApproveChoice {
    /// Approve every pending call that is not rejected or answered.
    All,
    /// Approve these keys.
    Keys(Vec<String>),
    /// Approve by reviewed digest (binds the approval to the exact action).
    Digests(BTreeMap<String, String>),
}

/// A reply to an `input-required` pause.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClientDecision {
    /// Approvals.
    pub approve: Option<ApproveChoice>,
    /// `{key: reason}`.
    pub reject: BTreeMap<String, String>,
    /// `{key: answer}` for `ask_user` questions.
    pub answers: BTreeMap<String, String>,
}

impl ClientDecision {
    /// Approve every pending approval of `task` by its digest (answer nothing).
    pub fn approve_reviewed(task: &A2aTask) -> Self {
        let m = task.pending_approvals.iter().filter(|p| p.question.is_none()).map(|p| (p.key.clone(), p.digest.clone())).collect();
        Self { approve: Some(ApproveChoice::Digests(m)), ..Default::default() }
    }
    /// Reject `key`.
    pub fn reject(mut self, key: impl Into<String>, reason: impl Into<String>) -> Self {
        self.reject.insert(key.into(), reason.into());
        self
    }
    /// Answer question `key`.
    pub fn answer(mut self, key: impl Into<String>, text: impl Into<String>) -> Self {
        self.answers.insert(key.into(), text.into());
        self
    }
    /// The data part the server expects.
    pub fn to_part(&self) -> Part {
        let mut o = Map::new();
        match &self.approve {
            Some(ApproveChoice::All) => {
                o.insert("approve".into(), true.into());
            }
            Some(ApproveChoice::Keys(k)) => {
                o.insert("approve".into(), json!(k));
            }
            Some(ApproveChoice::Digests(d)) => {
                o.insert("approve".into(), json!(d));
            }
            None => {}
        }
        if !self.reject.is_empty() {
            o.insert("reject".into(), json!(self.reject));
        }
        if !self.answers.is_empty() {
            o.insert("answers".into(), json!(self.answers));
        }
        Part::data(Value::Object(o))
    }
}

/// Parameters of `ListTasks` (1.0 only).
#[derive(Debug, Clone, Default)]
pub struct ListTasksParams {
    /// Only this context.
    pub context_id: Option<String>,
    /// Only this state.
    pub status: Option<TaskState>,
    /// Page size (1-100, default 50 on the server).
    pub page_size: Option<u32>,
    /// Cursor from a previous page.
    pub page_token: Option<String>,
    /// History length per task.
    pub history_length: Option<u32>,
    /// Include artifacts.
    pub include_artifacts: bool,
}

/// Result of `ListTasks`.
#[derive(Debug, Clone, PartialEq)]
pub struct ListTasksResult {
    /// The page of tasks.
    pub tasks: Vec<A2aTask>,
    /// Cursor of the next page, empty on the last page.
    pub next_page_token: String,
    /// Number of tasks on this page.
    pub page_size: u64,
    /// Total matching tasks.
    pub total_size: u64,
}

#[derive(Default)]
struct State {
    card: Option<AgentCard>,
    verified_kid: Option<String>,
    endpoint: Option<(String, Wire)>,
}

struct Inner {
    url: String,
    headers: Vec<(String, String)>,
    timeout: Option<Duration>,
    transport: DynTransport,
    card_keys: Option<TrustedKeys>,
    card_algorithms: Vec<String>,
    allowed_hosts: Vec<String>,
    state: Mutex<State>,
}

/// Configures an [`A2aClient`].
pub struct A2aClientBuilder {
    url: String,
    transport: DynTransport,
    headers: Vec<(String, String)>,
    timeout: Option<Duration>,
    card_keys: Option<TrustedKeys>,
    card_algorithms: Vec<String>,
    allowed_hosts: Vec<String>,
}

impl A2aClientBuilder {
    /// Send a header with every request.
    pub fn header(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
    /// Send `Authorization: Bearer <token>`.
    pub fn bearer(self, token: &str) -> Self {
        self.header("Authorization", format!("Bearer {token}"))
    }
    /// Per-request timeout (default 60 s).
    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }
    /// Require a card signature that verifies with one of these keys (by `kid`).
    pub fn card_keys(mut self, keys: TrustedKeys) -> Self {
        self.card_keys = Some(keys);
        self
    }
    /// JWS algorithms accepted for card signatures (default `EdDSA`).
    pub fn card_algorithms(mut self, algs: Vec<String>) -> Self {
        self.card_algorithms = algs;
        self
    }
    /// Allow an agent card to point at this host (another origin than the configured URL).
    pub fn allow_host(mut self, host: impl Into<String>) -> Self {
        self.allowed_hosts.push(host.into().to_lowercase());
        self
    }
    /// Validate and build.
    pub fn build(self) -> Result<A2aClient, A2aError> {
        let u = url::Url::parse(&self.url).map_err(|_| A2aError::invalid_params("A2aClient url must be an http(s) URL."))?;
        if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
            return Err(A2aError::invalid_params("A2aClient url must be an http(s) URL."));
        }
        Ok(A2aClient {
            inner: Arc::new(Inner {
                url: self.url,
                headers: self.headers,
                timeout: self.timeout,
                transport: self.transport,
                card_keys: self.card_keys,
                card_algorithms: self.card_algorithms,
                allowed_hosts: self.allowed_hosts,
                state: Mutex::new(State::default()),
            }),
        })
    }
}

fn origin(u: &str) -> Option<(String, String, u16)> {
    let p = url::Url::parse(u).ok()?;
    Some((p.scheme().to_string(), p.host_str()?.to_lowercase(), p.port_or_known_default()?))
}

fn clip(s: &str) -> String {
    if s.chars().count() <= ERROR_TEXT_LIMIT { s.to_string() } else { format!("{}...", s.chars().take(ERROR_TEXT_LIMIT).collect::<String>()) }
}

/// Client for one remote A2A agent. Cheap to clone; keeps no connection between calls.
#[derive(Clone)]
pub struct A2aClient {
    inner: Arc<Inner>,
}

impl A2aClient {
    /// Start configuring a client for the agent at `url` (its card is at
    /// `<url>/.well-known/agent-card.json`) using `transport`.
    pub fn builder(url: impl Into<String>, transport: DynTransport) -> A2aClientBuilder {
        A2aClientBuilder { url: url.into(), transport, headers: vec![], timeout: Some(Duration::from_secs(60)), card_keys: None, card_algorithms: default_algorithms(), allowed_hosts: vec![] }
    }

    /// The configured URL.
    pub fn url(&self) -> &str {
        &self.inner.url
    }

    /// The cached card, if fetched.
    pub fn cached_card(&self) -> Option<AgentCard> {
        self.inner.state.lock().card.clone()
    }

    /// `kid` of the signature that verified the cached card (`None` when unchecked).
    pub fn card_verified_kid(&self) -> Option<String> {
        self.inner.state.lock().verified_kid.clone()
    }

    fn card_url(&self) -> String {
        let base = self.inner.url.split('?').next().unwrap_or_default().trim_end_matches('/').to_string();
        if base.ends_with(CARD_PATH) { base } else { format!("{base}{CARD_PATH}") }
    }

    fn transport_err(&self, e: &NexuraError) -> A2aError {
        let secrets: Vec<&str> = self.inner.headers.iter().map(|(_, v)| v.as_str()).collect();
        A2aError::new(code::TRANSPORT, format!("A2A request failed: {}", safe_error_snippet(&e.to_string(), &secrets)))
    }

    fn request(&self, mut req: HttpRequest, wire: Option<Wire>, stream: bool) -> HttpRequest {
        for (k, v) in &self.inner.headers {
            req = req.header(k, v);
        }
        req = req.header("Accept", if stream { "text/event-stream" } else { "application/json" }).timeout(self.inner.timeout);
        if let Some(w) = wire {
            req = req.header(VERSION_HEADER, if w == Wire::V1 { PROTOCOL_VERSION } else { LEGACY_PROTOCOL_VERSION });
        }
        req
    }

    async fn read_capped(&self, mut body: nexura_core::http::ByteStream) -> Result<Vec<u8>, A2aError> {
        let mut buf = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|e| self.transport_err(&e))?;
            if buf.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(A2aError::invalid_agent_response("Remote response is too large."));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }

    async fn fetch(&self, req: HttpRequest) -> Result<(u16, Vec<u8>), A2aError> {
        let resp = self.inner.transport.send(req).await.map_err(|e| self.transport_err(&e))?;
        if resp.header("content-length").and_then(|v| v.parse::<usize>().ok()).is_some_and(|n| n > MAX_RESPONSE_BYTES) {
            return Err(A2aError::invalid_agent_response("Remote response is too large."));
        }
        let status = resp.status;
        Ok((status, self.read_capped(resp.body).await?))
    }

    fn raise_for_body(body: &Value, status: u16) -> Result<(), A2aError> {
        if let Some(e) = body.get("error").filter(|e| e.is_object()) {
            let c = e.get("code").and_then(Value::as_i64).unwrap_or(code::INTERNAL_ERROR);
            let mut err = A2aError::new(c, clip(e.get("message").and_then(Value::as_str).unwrap_or("Remote error")));
            err.data = e.get("data").cloned();
            return Err(err);
        }
        if status != 200 {
            return Err(A2aError::new(code::TRANSPORT, format!("The A2A server answered HTTP {status}.")).with_data(json!({"status": status})));
        }
        Ok(())
    }

    /// Fetch (and cache) the agent card. With card keys configured the signature must verify.
    pub async fn get_card(&self, refresh: bool) -> Result<AgentCard, A2aError> {
        if !refresh {
            if let Some(c) = self.cached_card() {
                return Ok(c);
            }
        }
        let (status, raw) = self.fetch(self.request(HttpRequest::get(self.card_url()), None, false)).await?;
        if status != 200 {
            return Err(A2aError::new(code::TRANSPORT, format!("Agent card request answered HTTP {status}.")));
        }
        let value: Value = serde_json::from_slice(&raw).map_err(|_| A2aError::invalid_agent_response("The URL did not return an A2A agent card."))?;
        if !value.get("name").is_some_and(Value::is_string) {
            return Err(A2aError::invalid_agent_response("The URL did not return an A2A agent card."));
        }
        let kid = match &self.inner.card_keys {
            // An unverified card is never cached or used.
            Some(keys) => Some(verify_agent_card(&value, keys, &self.inner.card_algorithms)?),
            None => None,
        };
        let card: AgentCard = serde_json::from_value(value).map_err(|_| A2aError::invalid_agent_response("The agent card is malformed."))?;
        let mut st = self.inner.state.lock();
        st.card = Some(card.clone());
        st.verified_kid = kid;
        st.endpoint = None;
        Ok(card)
    }

    async fn resolve(&self) -> Result<(String, Wire), A2aError> {
        if let Some(e) = self.inner.state.lock().endpoint.clone() {
            return Ok(e);
        }
        let card = self.get_card(false).await?;
        let mut cands: Vec<(String, Wire)> = vec![];
        for i in &card.supported_interfaces {
            if i.protocol_binding.eq_ignore_ascii_case(BINDING) {
                cands.push((i.url.clone(), if i.protocol_version.starts_with("1.") { Wire::V1 } else { Wire::V03 }));
            }
        }
        let legacy = card.extra.get("preferredTransport").and_then(Value::as_str).is_none_or(|t| t.eq_ignore_ascii_case(BINDING));
        if cands.is_empty() && legacy {
            if let Some(u) = card.extra.get("url").and_then(Value::as_str) {
                cands.push((u.to_string(), Wire::V03));
            }
        }
        cands.sort_by_key(|c| c.1 != Wire::V1);
        let (endpoint, wire) = cands.into_iter().next().ok_or_else(|| A2aError::unsupported("The agent offers no JSON-RPC interface."))?;
        let ep = origin(&endpoint).ok_or_else(|| A2aError::unsupported("The agent card has an invalid endpoint URL."))?;
        let base = origin(&self.inner.url).ok_or_else(|| A2aError::unsupported("Invalid base URL."))?;
        if !matches!(ep.0.as_str(), "http" | "https") {
            return Err(A2aError::unsupported("The agent card has an invalid endpoint URL."));
        }
        if base.0 == "https" && ep.0 != "https" {
            return Err(A2aError::unsupported("The agent card points at an insecure http endpoint; refusing to downgrade."));
        }
        if ep != base && !self.inner.allowed_hosts.contains(&ep.1) {
            return Err(A2aError::unsupported(format!(
                "The agent card points at '{}://{}:{}', which is not the configured origin; allow the host to permit it.",
                ep.0, ep.1, ep.2
            )));
        }
        self.inner.state.lock().endpoint = Some((endpoint.clone(), wire));
        Ok((endpoint, wire))
    }

    fn method_name(m: RpcMethod, wire: Wire) -> Result<&'static str, A2aError> {
        match wire {
            Wire::V1 => Ok(m.name()),
            Wire::V03 => m.name_v03().ok_or_else(|| A2aError::unsupported(format!("{} is not available in protocol 0.3.", m.name()))),
        }
    }

    fn payload(method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": new_id(), "method": method, "params": params})
    }

    async fn rpc(&self, m: RpcMethod, params: Value) -> Result<Value, A2aError> {
        let (endpoint, wire) = self.resolve().await?;
        let payload = Self::payload(Self::method_name(m, wire)?, params);
        let (status, raw) = self.fetch(self.request(HttpRequest::post(endpoint).json(&payload), Some(wire), false)).await?;
        let body: Value = serde_json::from_slice(&raw).map_err(|_| A2aError::invalid_agent_response(format!("The A2A server returned invalid JSON (HTTP {status}).")))?;
        Self::raise_for_body(&body, status)?;
        body.get("result").cloned().ok_or_else(|| A2aError::invalid_agent_response("The A2A server sent no result."))
    }

    fn message_value(parts: Vec<Part>, wire: Wire, opts: &SendOptions) -> Result<Value, A2aError> {
        if parts.is_empty() {
            return Err(A2aError::invalid_params("A message needs at least one part."));
        }
        let mut m = Message::user(parts);
        m.task_id = opts.task_id.clone();
        m.context_id = opts.context_id.clone();
        Ok(if wire == Wire::V1 { serde_json::to_value(&m).map_err(|e| A2aError::internal(e.to_string()))? } else { m.to_v03() })
    }

    fn send_params(parts: Vec<Part>, wire: Wire, opts: &SendOptions, streaming: bool) -> Result<Value, A2aError> {
        let mut params = json!({"message": Self::message_value(parts, wire, opts)?});
        let mut cfg = Map::new();
        if let Some(h) = opts.history_length {
            cfg.insert("historyLength".into(), h.into());
        }
        if opts.return_immediately && !streaming {
            cfg.insert(if wire == Wire::V1 { "returnImmediately" } else { "blocking" }.into(), (wire == Wire::V1).into());
        }
        if !cfg.is_empty() {
            params["configuration"] = Value::Object(cfg);
        }
        Ok(params)
    }

    /// Send a message and wait for the task to finish or pause. A remote agent may answer with
    /// a plain message; it is returned as a completed task without an id.
    pub async fn send(&self, parts: Vec<Part>, opts: &SendOptions) -> Result<A2aTask, A2aError> {
        let (_, wire) = self.resolve().await?;
        let result = self.rpc(RpcMethod::SendMessage, Self::send_params(parts, wire, opts, false)?).await?;
        if !result.is_object() {
            return Err(A2aError::invalid_agent_response("Remote agent returned an invalid result."));
        }
        match result.get("task").or_else(|| result.get("message")) {
            Some(inner) => A2aTask::from_wire(inner),
            None => A2aTask::from_wire(&result),
        }
    }

    /// Send a text message.
    pub async fn send_text(&self, text: &str, opts: &SendOptions) -> Result<A2aTask, A2aError> {
        self.send(vec![Part::text(text)], opts).await
    }

    async fn open_stream(&self, m: RpcMethod, params: Value) -> Result<BoxStream<'static, Result<A2aEvent, A2aError>>, A2aError> {
        let (endpoint, wire) = self.resolve().await?;
        let payload = Self::payload(Self::method_name(m, wire)?, params);
        let resp = self.inner.transport.send(self.request(HttpRequest::post(endpoint).json(&payload), Some(wire), true)).await.map_err(|e| self.transport_err(&e))?;
        if !resp.header("content-type").unwrap_or_default().contains("text/event-stream") {
            let status = resp.status;
            let raw = self.read_capped(resp.body).await?;
            let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            Self::raise_for_body(&body, status)?;
            return Err(A2aError::invalid_agent_response("The A2A server did not stream."));
        }
        let this = self.clone();
        let events = sse_stream(resp.body);
        Ok(Box::pin(async_stream::try_stream! {
            let mut events = events;
            while let Some(ev) = events.next().await {
                let ev = ev.map_err(|e| this.transport_err(&e))?;
                if ev.data.is_empty() {
                    continue;
                }
                if ev.data.len() > MAX_RESPONSE_BYTES {
                    Err(A2aError::invalid_agent_response("Stream event is too large."))?;
                }
                let msg: Value = serde_json::from_str(&ev.data).map_err(|_| A2aError::invalid_agent_response("Invalid stream event."))?;
                Self::raise_for_body(&msg, 200)?;
                yield A2aEvent::parse(msg.get("result").unwrap_or(&Value::Null))?;
            }
        }))
    }

    /// Send a message and stream every update (server-sent events) until the stream ends.
    pub async fn stream(&self, parts: Vec<Part>, opts: &SendOptions) -> Result<BoxStream<'static, Result<A2aEvent, A2aError>>, A2aError> {
        let (_, wire) = self.resolve().await?;
        self.open_stream(RpcMethod::SendStreamingMessage, Self::send_params(parts, wire, opts, true)?).await
    }

    /// Re-attach to a running task (`SubscribeToTask` / `tasks/resubscribe`).
    pub async fn subscribe(&self, task_id: &str) -> Result<BoxStream<'static, Result<A2aEvent, A2aError>>, A2aError> {
        self.open_stream(RpcMethod::SubscribeToTask, json!({"id": task_id})).await
    }

    /// Fetch a task's current state, artifacts and (optionally limited) history.
    pub async fn get_task(&self, task_id: &str, history_length: Option<u32>) -> Result<A2aTask, A2aError> {
        let mut p = json!({"id": task_id});
        if let Some(h) = history_length {
            p["historyLength"] = h.into();
        }
        A2aTask::from_wire(&self.rpc(RpcMethod::GetTask, p).await?)
    }

    /// List tasks (protocol 1.0 only).
    pub async fn list_tasks(&self, params: &ListTasksParams) -> Result<ListTasksResult, A2aError> {
        let mut p = Map::new();
        if let Some(c) = &params.context_id {
            p.insert("contextId".into(), c.clone().into());
        }
        if let Some(s) = params.status {
            p.insert("status".into(), s.wire().into());
        }
        if let Some(n) = params.page_size {
            p.insert("pageSize".into(), n.into());
        }
        if let Some(t) = &params.page_token {
            p.insert("pageToken".into(), t.clone().into());
        }
        if let Some(h) = params.history_length {
            p.insert("historyLength".into(), h.into());
        }
        if params.include_artifacts {
            p.insert("includeArtifacts".into(), true.into());
        }
        let r = self.rpc(RpcMethod::ListTasks, Value::Object(p)).await?;
        let tasks = r.get("tasks").and_then(Value::as_array).ok_or_else(|| A2aError::invalid_agent_response("Remote agent returned an invalid task list."))?.iter().map(A2aTask::from_wire).collect::<Result<Vec<_>, _>>()?;
        Ok(ListTasksResult {
            tasks,
            next_page_token: r.get("nextPageToken").and_then(Value::as_str).unwrap_or_default().to_string(),
            page_size: r.get("pageSize").and_then(Value::as_u64).unwrap_or(0),
            total_size: r.get("totalSize").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    /// Cancel a running or paused task; returns the task in its `canceled` state.
    pub async fn cancel(&self, task_id: &str) -> Result<A2aTask, A2aError> {
        A2aTask::from_wire(&self.rpc(RpcMethod::CancelTask, json!({"id": task_id})).await?)
    }

    /// Answer an `input-required` pause on the same task.
    pub async fn decide(&self, task_id: &str, decision: &ClientDecision) -> Result<A2aTask, A2aError> {
        self.send(vec![decision.to_part()], &SendOptions::default().task(task_id)).await
    }

    /// This remote agent as a [`Tool`] taking one `request` string.
    ///
    /// The name and description come from the cached card when [`get_card`](Self::get_card) ran
    /// first; pass `name` / `description` otherwise. Input-required, failed and canceled remote
    /// tasks become tool errors (an approval cannot be given from inside a tool call).
    pub fn as_tool(&self, name: Option<&str>, description: Option<&str>, requires_approval: bool) -> RemoteAgentTool {
        let card = self.cached_card();
        let host = url::Url::parse(&self.inner.url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| "remote".into());
        let remote_name = card.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| host.clone());
        let description = match (description, &card) {
            (Some(d), _) => d.to_string(),
            (None, Some(c)) => {
                let skills: Vec<String> = c.skills.iter().map(|s| format!("{}: {}", s.name, s.description)).collect();
                format!("{} Skills: {}", c.description, skills.join("; ")).trim().to_string()
            }
            (None, None) => format!("Ask the remote A2A agent at {host}."),
        };
        let raw = name.map(str::to_string).unwrap_or_else(|| if card.is_some() { remote_name.clone() } else { "remote_agent".into() });
        let mut tool_name: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).take(64).collect();
        if tool_name.is_empty() {
            tool_name = "remote_agent".into();
        }
        RemoteAgentTool { client: self.clone(), name: tool_name, remote_name, description, requires_approval }
    }
}

/// A remote A2A agent exposed as a `nexura_core` tool; see [`A2aClient::as_tool`].
pub struct RemoteAgentTool {
    client: A2aClient,
    name: String,
    remote_name: String,
    description: String,
    requires_approval: bool,
}

#[async_trait]
impl Tool for RemoteAgentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            self.name.clone(),
            self.description.clone(),
            json!({"type": "object", "properties": {"request": {"type": "string", "description": "What to ask the remote agent."}}, "required": ["request"]}),
        )
    }

    fn requires_approval(&self) -> bool {
        self.requires_approval
    }

    fn tags(&self) -> Vec<String> {
        let host = url::Url::parse(self.client.url()).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
        vec![format!("a2a:{host}")]
    }

    async fn call(&self, arguments: Value, _ctx: &ToolContext) -> nexura_core::Result<ToolOutput> {
        let fail = |m: String| NexuraError::ToolExecution { tool: self.name.clone(), message: m };
        let request = arguments.get("request").and_then(Value::as_str).ok_or_else(|| NexuraError::ToolValidation { tool: self.name.clone(), message: "'request' must be a string".into() })?;
        let task = self.client.send_text(request, &SendOptions::default()).await.map_err(|e| fail(format!("Remote agent '{}' returned an error: {}", self.remote_name, clip(&e.message))))?;
        if task.is_completed() {
            return Ok(match task.output() {
                Value::String(s) => ToolOutput::text(s),
                v => ToolOutput::json(v),
            });
        }
        let detail = clip(if task.status_text.is_empty() { &task.text } else { &task.status_text });
        if task.is_input_required() {
            return Err(fail(format!(
                "Remote agent '{}' needs input or approval before it can continue (task {}). It cannot be given from inside a tool call. Remote message: {detail}",
                self.remote_name,
                task.id.clone().unwrap_or_default()
            )));
        }
        Err(fail(format!("Remote agent '{}' ended in state '{}' without a result. Remote message: {detail}", self.remote_name, task.state)))
    }
}
