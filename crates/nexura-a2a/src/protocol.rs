//! A2A wire format: constants, error codes and the part / message / task / event types.
//!
//! Implements A2A protocol 1.0 (JSON-RPC binding, proto3-JSON field names) with the 0.3 method
//! names and payload shapes converted at the edge. Field names, enum spellings and error codes
//! were confirmed against the specification at <https://a2a-protocol.org/latest/specification/>
//! (section 4 data model, section 5.4 error codes, section 9 JSON-RPC binding).

use std::fmt;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Protocol version this crate speaks.
pub const PROTOCOL_VERSION: &str = "1.0";
/// Older protocol version accepted for method names and shapes.
pub const LEGACY_PROTOCOL_VERSION: &str = "0.3";
/// HTTP header carrying the protocol version.
pub const VERSION_HEADER: &str = "A2A-Version";
/// Well-known path of the agent card.
pub const CARD_PATH: &str = "/.well-known/agent-card.json";
/// The only protocol binding implemented.
pub const BINDING: &str = "JSONRPC";

/// Standard JSON-RPC and A2A error codes (spec section 5.4).
pub mod code {
    /// Invalid JSON was received.
    pub const PARSE_ERROR: i64 = -32700;
    /// The request is not a valid JSON-RPC request.
    pub const INVALID_REQUEST: i64 = -32600;
    /// Unknown method.
    pub const METHOD_NOT_FOUND: i64 = -32601;
    /// Invalid method parameters.
    pub const INVALID_PARAMS: i64 = -32602;
    /// Internal error.
    pub const INTERNAL_ERROR: i64 = -32603;
    /// Task not found.
    pub const TASK_NOT_FOUND: i64 = -32001;
    /// Task cannot be canceled.
    pub const TASK_NOT_CANCELABLE: i64 = -32002;
    /// Push notifications are not supported.
    pub const PUSH_NOT_SUPPORTED: i64 = -32003;
    /// Operation not supported.
    pub const UNSUPPORTED_OPERATION: i64 = -32004;
    /// Content type not supported.
    pub const CONTENT_TYPE_NOT_SUPPORTED: i64 = -32005;
    /// Invalid agent response (also used for an invalid card signature).
    pub const INVALID_AGENT_RESPONSE: i64 = -32006;
    /// Extended agent card not configured.
    pub const EXTENDED_CARD_NOT_CONFIGURED: i64 = -32007;
    /// Extension support required.
    pub const EXTENSION_SUPPORT_REQUIRED: i64 = -32008;
    /// Protocol version not supported.
    pub const VERSION_NOT_SUPPORTED: i64 = -32009;
    /// Transport-level failure on the client side (not a wire code).
    pub const TRANSPORT: i64 = -32000;
}

/// An error answered by, or received from, an A2A peer.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("A2A error {code}: {message}")]
pub struct A2aError {
    /// JSON-RPC error code.
    pub code: i64,
    /// Human-readable message (never contains internals or secrets).
    pub message: String,
    /// Optional structured details.
    pub data: Option<Value>,
}

impl A2aError {
    /// Build an error.
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }
    /// Attach structured data.
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
    /// `-32602`.
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(code::INVALID_PARAMS, message)
    }
    /// `-32603`.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(code::INTERNAL_ERROR, message)
    }
    /// `-32001`.
    pub fn task_not_found() -> Self {
        Self::new(code::TASK_NOT_FOUND, "Task not found")
    }
    /// `-32006`.
    pub fn invalid_agent_response(message: impl Into<String>) -> Self {
        Self::new(code::INVALID_AGENT_RESPONSE, message)
    }
    /// `-32004`.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(code::UNSUPPORTED_OPERATION, message)
    }
    /// The JSON-RPC `error` object.
    pub fn to_value(&self) -> Value {
        let mut o = json!({"code": self.code, "message": self.message});
        if let Some(d) = &self.data {
            o["data"] = d.clone();
        }
        o
    }
}

/// JSON-RPC methods. 1.0 names are PascalCase; 0.3 names are `category/action`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcMethod {
    /// `SendMessage` / `message/send`.
    SendMessage,
    /// `SendStreamingMessage` / `message/stream`.
    SendStreamingMessage,
    /// `GetTask` / `tasks/get`.
    GetTask,
    /// `ListTasks` (1.0 only).
    ListTasks,
    /// `CancelTask` / `tasks/cancel`.
    CancelTask,
    /// `SubscribeToTask` / `tasks/resubscribe`.
    SubscribeToTask,
}

impl RpcMethod {
    /// The 1.0 wire name.
    pub fn name(self) -> &'static str {
        match self {
            Self::SendMessage => "SendMessage",
            Self::SendStreamingMessage => "SendStreamingMessage",
            Self::GetTask => "GetTask",
            Self::ListTasks => "ListTasks",
            Self::CancelTask => "CancelTask",
            Self::SubscribeToTask => "SubscribeToTask",
        }
    }
    /// The 0.3 wire name, when 0.3 has the method.
    pub fn name_v03(self) -> Option<&'static str> {
        match self {
            Self::SendMessage => Some("message/send"),
            Self::SendStreamingMessage => Some("message/stream"),
            Self::GetTask => Some("tasks/get"),
            Self::ListTasks => None,
            Self::CancelTask => Some("tasks/cancel"),
            Self::SubscribeToTask => Some("tasks/resubscribe"),
        }
    }
    /// Parse a wire name; the flag is true for a 0.3 spelling.
    pub fn parse(name: &str) -> Option<(Self, bool)> {
        const ALL: [RpcMethod; 6] = [
            RpcMethod::SendMessage,
            RpcMethod::SendStreamingMessage,
            RpcMethod::GetTask,
            RpcMethod::ListTasks,
            RpcMethod::CancelTask,
            RpcMethod::SubscribeToTask,
        ];
        ALL.iter().find_map(|m| {
            if m.name() == name {
                Some((*m, false))
            } else if m.name_v03() == Some(name) {
                Some((*m, true))
            } else {
                None
            }
        })
    }
}

/// Push-notification method names (1.0 and 0.3): answered with `-32003`.
pub const PUSH_METHODS: &[&str] = &[
    "CreateTaskPushNotificationConfig",
    "GetTaskPushNotificationConfig",
    "ListTaskPushNotificationConfigs",
    "DeleteTaskPushNotificationConfig",
    "tasks/pushNotificationConfig/set",
    "tasks/pushNotificationConfig/get",
    "tasks/pushNotificationConfig/list",
    "tasks/pushNotificationConfig/delete",
];
/// Extended-card method names: answered with `-32007`.
pub const EXTENDED_CARD_METHODS: &[&str] = &["GetExtendedAgentCard", "agent/getAuthenticatedExtendedCard"];

/// Task lifecycle state (proto enum names on the 1.0 wire, lowercase-hyphen in 0.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TaskState {
    /// Accepted, not started.
    #[serde(rename = "TASK_STATE_SUBMITTED", alias = "submitted")]
    Submitted,
    /// Running.
    #[serde(rename = "TASK_STATE_WORKING", alias = "working")]
    Working,
    /// Finished successfully.
    #[serde(rename = "TASK_STATE_COMPLETED", alias = "completed")]
    Completed,
    /// Finished with an error.
    #[serde(rename = "TASK_STATE_FAILED", alias = "failed")]
    Failed,
    /// Canceled.
    #[serde(rename = "TASK_STATE_CANCELED", alias = "canceled")]
    Canceled,
    /// Waiting for client input (approvals, answers).
    #[serde(rename = "TASK_STATE_INPUT_REQUIRED", alias = "input-required")]
    InputRequired,
    /// Refused by the agent.
    #[serde(rename = "TASK_STATE_REJECTED", alias = "rejected")]
    Rejected,
    /// Waiting for authentication.
    #[serde(rename = "TASK_STATE_AUTH_REQUIRED", alias = "auth-required")]
    AuthRequired,
    /// Unknown or unspecified state.
    #[serde(rename = "TASK_STATE_UNSPECIFIED", other)]
    Unspecified,
}

impl TaskState {
    /// Completed, failed, canceled or rejected.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled | Self::Rejected)
    }
    /// Input required or auth required.
    pub fn is_interrupted(self) -> bool {
        matches!(self, Self::InputRequired | Self::AuthRequired)
    }
    /// The 1.0 wire spelling.
    pub fn wire(self) -> &'static str {
        match self {
            Self::Submitted => "TASK_STATE_SUBMITTED",
            Self::Working => "TASK_STATE_WORKING",
            Self::Completed => "TASK_STATE_COMPLETED",
            Self::Failed => "TASK_STATE_FAILED",
            Self::Canceled => "TASK_STATE_CANCELED",
            Self::InputRequired => "TASK_STATE_INPUT_REQUIRED",
            Self::Rejected => "TASK_STATE_REJECTED",
            Self::AuthRequired => "TASK_STATE_AUTH_REQUIRED",
            Self::Unspecified => "TASK_STATE_UNSPECIFIED",
        }
    }
    /// The 0.3 spelling (`input-required`).
    pub fn short(self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::Working => "working",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
            Self::InputRequired => "input-required",
            Self::Rejected => "rejected",
            Self::AuthRequired => "auth-required",
            Self::Unspecified => "unknown",
        }
    }
    /// Parse either spelling.
    pub fn from_wire(v: &str) -> Self {
        serde_json::from_value(Value::String(v.to_string())).unwrap_or(Self::Unspecified)
    }
}

impl fmt::Display for TaskState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.short())
    }
}

/// Message author.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    /// The client side.
    #[serde(rename = "ROLE_USER", alias = "user")]
    User,
    /// The agent side.
    #[serde(rename = "ROLE_AGENT", alias = "agent")]
    Agent,
    /// Unknown role.
    #[serde(rename = "ROLE_UNSPECIFIED", other)]
    Unspecified,
}

/// Ids are printable ASCII (0x21-0x7e), 1 to 128 characters.
pub fn check_id(value: &Value, what: &str) -> Result<String, A2aError> {
    match value.as_str() {
        Some(s) if (1..=128).contains(&s.len()) && s.bytes().all(|b| (0x21..=0x7e).contains(&b)) => Ok(s.to_string()),
        _ => Err(A2aError::invalid_params(format!("{what} must be a string of 1-128 printable characters."))),
    }
}

/// Current time as ISO 8601 UTC with millisecond precision.
pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// One content part: exactly one of `text`, `raw` (base64), `url` or `data`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    /// Text content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Inline file bytes, base64.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    /// File reference.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Structured data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// Media type of file content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    /// File name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Free-form metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

impl Part {
    /// A text part.
    pub fn text(t: impl Into<String>) -> Self {
        Self { text: Some(t.into()), ..Default::default() }
    }
    /// A structured-data part.
    pub fn data(v: Value) -> Self {
        Self { data: Some(v), ..Default::default() }
    }
    /// An inline file part (bytes are base64-encoded).
    pub fn file_bytes(bytes: &[u8], media_type: impl Into<String>, filename: Option<String>) -> Self {
        Self {
            raw: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            media_type: Some(media_type.into()),
            filename,
            ..Default::default()
        }
    }
    /// A file part by URL.
    pub fn file_url(url: impl Into<String>, media_type: Option<String>) -> Self {
        Self { url: Some(url.into()), media_type, ..Default::default() }
    }

    /// Decode `raw`; `invalid params` when it is not base64.
    pub fn decode_raw(&self) -> Result<Vec<u8>, A2aError> {
        let raw = self.raw.as_deref().unwrap_or_default();
        base64::engine::general_purpose::STANDARD
            .decode(raw)
            .map_err(|_| A2aError::invalid_params("Part 'raw' is not valid base64."))
    }

    /// Validate one incoming part (either wire version) and return it in the 1.0 shape.
    pub fn from_wire(raw: &Value, v03: bool) -> Result<Self, A2aError> {
        let mut obj = raw.as_object().cloned().ok_or_else(|| A2aError::invalid_params("Each part must be an object."))?;
        if v03 {
            let kind = obj.get("kind").and_then(Value::as_str).unwrap_or_default().to_string();
            let mut n = Map::new();
            match kind.as_str() {
                "text" => {
                    n.insert("text".into(), obj.get("text").cloned().unwrap_or(Value::Null));
                }
                "data" => {
                    n.insert("data".into(), obj.get("data").cloned().unwrap_or(Value::Null));
                }
                "file" if obj.get("file").is_some_and(Value::is_object) => {
                    let f = obj["file"].as_object().cloned().unwrap_or_default();
                    if let Some(b) = f.get("bytes") {
                        n.insert("raw".into(), b.clone());
                    } else {
                        n.insert("url".into(), f.get("uri").cloned().unwrap_or(Value::Null));
                    }
                    if let Some(m) = f.get("mimeType") {
                        n.insert("mediaType".into(), m.clone());
                    }
                    if let Some(m) = f.get("name") {
                        n.insert("filename".into(), m.clone());
                    }
                }
                _ => return Err(A2aError::invalid_params("Part kind must be 'text', 'data' or 'file'.")),
            }
            obj = n;
        }
        let present: Vec<&str> = ["text", "raw", "url", "data"].into_iter().filter(|k| obj.contains_key(*k)).collect();
        if present.len() != 1 {
            return Err(A2aError::invalid_params("A part needs exactly one of text, raw, url or data."));
        }
        let mut out = Part::default();
        match present[0] {
            "text" => {
                out.text = Some(obj["text"].as_str().ok_or_else(|| A2aError::invalid_params("Part 'text' must be a string."))?.to_string());
            }
            "data" => out.data = Some(obj["data"].clone()),
            "raw" => {
                out.raw = Some(obj["raw"].as_str().ok_or_else(|| A2aError::invalid_params("Part 'raw' must be a base64 string."))?.to_string());
            }
            _ => {
                let u = obj["url"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| A2aError::invalid_params("Part 'url' must be a non-empty string."))?;
                out.url = Some(u.to_string());
            }
        }
        for field in ["mediaType", "filename"] {
            match obj.get(field) {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) if s.is_empty() => {}
                Some(Value::String(s)) => {
                    if field == "mediaType" {
                        out.media_type = Some(s.clone());
                    } else {
                        out.filename = Some(s.clone());
                    }
                }
                Some(_) => return Err(A2aError::invalid_params(format!("Part field '{field}' must be a string."))),
            }
        }
        Ok(out)
    }

    /// The 0.3 shape (`kind` discriminator; non-object data is wrapped as `{"value": ..}`).
    pub fn to_v03(&self) -> Value {
        if let Some(t) = &self.text {
            return json!({"kind": "text", "text": t});
        }
        if let Some(d) = &self.data {
            let data = if d.is_object() { d.clone() } else { json!({"value": d}) };
            return json!({"kind": "data", "data": data});
        }
        let mut file = Map::new();
        match (&self.raw, &self.url) {
            (Some(r), _) => file.insert("bytes".into(), r.clone().into()),
            (None, u) => file.insert("uri".into(), u.clone().into()),
        };
        if let Some(m) = &self.media_type {
            file.insert("mimeType".into(), m.clone().into());
        }
        if let Some(n) = &self.filename {
            file.insert("name".into(), n.clone().into());
        }
        json!({"kind": "file", "file": file})
    }
}

/// A message between client and agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    /// Message id (1-128 printable ASCII).
    pub message_id: String,
    /// Conversation context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    /// Task this message belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// Author.
    pub role: Role,
    /// Content.
    #[serde(default)]
    pub parts: Vec<Part>,
    /// Free-form metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

impl Message {
    /// A fresh agent message with a random id.
    pub fn agent(parts: Vec<Part>, context_id: &str, task_id: &str) -> Self {
        Self {
            message_id: new_id(),
            context_id: Some(context_id.to_string()),
            task_id: Some(task_id.to_string()),
            role: Role::Agent,
            parts,
            metadata: None,
        }
    }
    /// A fresh user message with a random id.
    pub fn user(parts: Vec<Part>) -> Self {
        Self { message_id: new_id(), context_id: None, task_id: None, role: Role::User, parts, metadata: None }
    }

    /// Validate an incoming client message (either wire version) into the 1.0 shape.
    pub fn from_wire_client(raw: &Value, v03: bool) -> Result<Self, A2aError> {
        let obj = raw.as_object().ok_or_else(|| A2aError::invalid_params("'message' must be an object."))?;
        let message_id = check_id(obj.get("messageId").unwrap_or(&Value::Null), "messageId")?;
        let role_ok = match obj.get("role").and_then(Value::as_str) {
            Some("ROLE_USER") => !v03,
            Some("user") => v03,
            _ => false,
        };
        if !role_ok {
            return Err(A2aError::invalid_params("Messages from a client must have role ROLE_USER."));
        }
        let parts = match obj.get("parts") {
            Some(Value::Array(p)) if !p.is_empty() => p.iter().map(|p| Part::from_wire(p, v03)).collect::<Result<Vec<_>, _>>()?,
            _ => return Err(A2aError::invalid_params("'parts' must be a non-empty list.")),
        };
        let mut m = Message { message_id, context_id: None, task_id: None, role: Role::User, parts, metadata: None };
        for key in ["contextId", "taskId"] {
            match obj.get(key) {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) if s.is_empty() => {}
                Some(v) => {
                    let id = check_id(v, key)?;
                    if key == "contextId" {
                        m.context_id = Some(id);
                    } else {
                        m.task_id = Some(id);
                    }
                }
            }
        }
        Ok(m)
    }

    /// Text parts joined with newlines.
    pub fn text(&self) -> String {
        self.parts.iter().filter_map(|p| p.text.as_deref()).collect::<Vec<_>>().join("\n")
    }

    /// The 0.3 shape.
    pub fn to_v03(&self) -> Value {
        let mut o = Map::new();
        o.insert("messageId".into(), self.message_id.clone().into());
        if let Some(c) = &self.context_id {
            o.insert("contextId".into(), c.clone().into());
        }
        if let Some(t) = &self.task_id {
            o.insert("taskId".into(), t.clone().into());
        }
        o.insert("kind".into(), "message".into());
        o.insert("role".into(), (if self.role == Role::Agent { "agent" } else { "user" }).into());
        o.insert("parts".into(), self.parts.iter().map(Part::to_v03).collect::<Vec<_>>().into());
        Value::Object(o)
    }
}

/// A random printable id.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// A task status.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskStatus {
    /// State.
    pub state: TaskState,
    /// ISO 8601 timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Message explaining the state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
}

impl TaskStatus {
    /// A status stamped with the current time.
    pub fn new(state: TaskState, message: Option<Message>) -> Self {
        Self { state, timestamp: Some(now_iso()), message }
    }
    fn to_v03(&self) -> Value {
        let mut o = Map::new();
        o.insert("state".into(), self.state.short().into());
        if let Some(t) = &self.timestamp {
            o.insert("timestamp".into(), t.clone().into());
        }
        if let Some(m) = &self.message {
            o.insert("message".into(), m.to_v03());
        }
        Value::Object(o)
    }
}

/// An output of a task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    /// Artifact id.
    pub artifact_id: String,
    /// Name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Content.
    #[serde(default)]
    pub parts: Vec<Part>,
    /// Free-form metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

impl Artifact {
    fn to_v03(&self) -> Value {
        let mut o = Map::new();
        o.insert("artifactId".into(), self.artifact_id.clone().into());
        if let Some(n) = &self.name {
            o.insert("name".into(), n.clone().into());
        }
        if let Some(n) = &self.description {
            o.insert("description".into(), n.clone().into());
        }
        o.insert("parts".into(), self.parts.iter().map(Part::to_v03).collect::<Vec<_>>().into());
        Value::Object(o)
    }
}

/// A unit of work with a lifecycle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    /// Task id.
    pub id: String,
    /// Conversation context.
    pub context_id: String,
    /// Current status.
    pub status: TaskStatus,
    /// Outputs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<Artifact>,
    /// Message history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<Message>,
    /// Free-form metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

impl Task {
    /// The 0.3 shape (`kind: "task"`).
    pub fn to_v03(&self) -> Value {
        let mut o = Map::new();
        o.insert("kind".into(), "task".into());
        o.insert("id".into(), self.id.clone().into());
        o.insert("contextId".into(), self.context_id.clone().into());
        o.insert("status".into(), self.status.to_v03());
        if !self.artifacts.is_empty() {
            o.insert("artifacts".into(), self.artifacts.iter().map(Artifact::to_v03).collect::<Vec<_>>().into());
        }
        if !self.history.is_empty() {
            o.insert("history".into(), self.history.iter().map(Message::to_v03).collect::<Vec<_>>().into());
        }
        Value::Object(o)
    }
}

/// Streamed status change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusUpdateEvent {
    /// Task id.
    pub task_id: String,
    /// Context id.
    pub context_id: String,
    /// New status.
    pub status: TaskStatus,
    /// Free-form metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

/// Streamed artifact (chunk).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskArtifactUpdateEvent {
    /// Task id.
    pub task_id: String,
    /// Context id.
    pub context_id: String,
    /// The artifact (or chunk of it).
    pub artifact: Artifact,
    /// Append to an earlier artifact with the same id.
    #[serde(default)]
    pub append: bool,
    /// This is the last chunk.
    #[serde(default)]
    pub last_chunk: bool,
    /// Free-form metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

/// One streamed response: exactly one of the four members.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamResponse {
    /// Task snapshot.
    Task(Task),
    /// Direct message.
    Message(Message),
    /// Status update.
    StatusUpdate(TaskStatusUpdateEvent),
    /// Artifact update.
    ArtifactUpdate(TaskArtifactUpdateEvent),
}

impl StreamResponse {
    /// The 0.3 stream result (`kind` discriminated; status updates carry `final`).
    pub fn to_v03(&self) -> Value {
        match self {
            Self::Task(t) => t.to_v03(),
            Self::Message(m) => m.to_v03(),
            Self::StatusUpdate(u) => json!({
                "kind": "status-update",
                "taskId": u.task_id,
                "contextId": u.context_id,
                "status": u.status.to_v03(),
                "final": u.status.state.is_terminal() || u.status.state.is_interrupted(),
            }),
            Self::ArtifactUpdate(u) => json!({
                "kind": "artifact-update",
                "taskId": u.task_id,
                "contextId": u.context_id,
                "artifact": u.artifact.to_v03(),
                "append": u.append,
                "lastChunk": u.last_chunk,
            }),
        }
    }
}
