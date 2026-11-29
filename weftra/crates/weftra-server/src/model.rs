//! Records stored by a [`crate::store::FlowStore`] and the request bodies that create or patch them.
//! Serialised field names follow Langflow's `*Read` models.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

/// Owner id written on flows before users existed (migration 1 databases). Rows carrying it are
/// reassigned to the bootstrap superuser at startup (`FlowStore::backfill_owner`).
pub const LOCAL_USER_ID: &str = "00000000-0000-0000-0000-000000000001";

/// A user account (`user` table). `password` is a bcrypt hash and is never serialised.
#[derive(Debug, Clone, PartialEq)]
pub struct User {
    /// UUID.
    pub id: String,
    /// Unique login name.
    pub username: String,
    /// bcrypt hash (`$2b$...`).
    pub password: String,
    /// Compared with the `session_version` claim of every token; rotating it revokes all tokens.
    pub session_version: String,
    /// Profile picture path (`<folder>/<file>`).
    pub profile_image: Option<String>,
    /// Inactive users cannot log in or use API keys.
    pub is_active: bool,
    /// Administrator flag.
    pub is_superuser: bool,
    /// Creation time (Langflow's `create_at` spelling on the wire).
    pub create_at: String,
    /// Last update.
    pub updated_at: String,
    /// Last successful login.
    pub last_login_at: Option<String>,
    /// UI opt-ins (free-form JSON).
    pub optins: Option<Value>,
}

impl User {
    /// `UserRead` (never contains the password hash).
    pub fn read(&self) -> Value {
        serde_json::json!({
            "id": self.id, "username": self.username, "profile_image": self.profile_image, "store_api_key": null,
            "is_active": self.is_active, "is_superuser": self.is_superuser, "create_at": self.create_at,
            "updated_at": self.updated_at, "last_login_at": self.last_login_at, "optins": self.optins,
        })
    }
}

/// A saved snapshot of a flow graph (`flow_version` table).
#[derive(Debug, Clone, PartialEq)]
pub struct FlowVersion {
    /// UUID.
    pub id: String,
    /// Flow.
    pub flow_id: String,
    /// Who created the snapshot.
    pub user_id: String,
    /// The `{nodes, edges, viewport}` graph.
    pub data: Option<Value>,
    /// 1, 2, ... per flow.
    pub version_number: i64,
    /// Free text.
    pub description: Option<String>,
    /// Retained snapshots are never pruned.
    pub retained: bool,
    /// Why it is retained.
    pub retained_reason: Option<String>,
    /// Creation time.
    pub created_at: String,
}

/// A durable v2 workflow job (`job` table).
#[derive(Debug, Clone, PartialEq)]
pub struct JobRow {
    /// Job id.
    pub job_id: String,
    /// Flow.
    pub flow_id: String,
    /// Owner (the flow owner).
    pub user_id: String,
    /// `queued`, `in_progress`, `completed`, `failed`, `cancelled`, `timed_out`, `suspended`.
    pub status: String,
    /// `workflow` (or `ingestion` later).
    pub kind: String,
    /// Creation time.
    pub created_timestamp: String,
    /// End time.
    pub finished_timestamp: Option<String>,
    /// `idempotency_key` of the request.
    pub dedupe_key: Option<String>,
    /// `{session_id, mode, ...}`.
    pub job_metadata: Option<Value>,
    /// Final `WorkflowExecutionResponse` (outputs included).
    pub result: Option<Value>,
    /// Failure details (`{"type": "worker_lost"}` after a restart).
    pub error: Option<Value>,
    /// Engine checkpoint of a `suspended` job (`weftra_core::hitl::Checkpoint::to_json`).
    pub checkpoint: Option<Value>,
    /// What a resume needs besides the checkpoint (graph snapshot, run inputs, encrypted request
    /// variables). Never returned by the API.
    pub resume_state: Option<Value>,
}

/// A user MCP server configuration (`mcp_server`); `config` is the encrypted JSON config.
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerRow {
    /// UUID.
    pub id: String,
    /// Owner.
    pub user_id: String,
    /// Name (unique per owner).
    pub name: String,
    /// `Crypto::encrypt` of the JSON config (`{command, args, env, url, headers, type}`).
    pub config: String,
    /// Creation time.
    pub created_at: String,
    /// Last update.
    pub updated_at: String,
}

/// A knowledge base (`knowledge_base`). Its documents live in `kb_document`; the searchable index is
/// rebuilt from them (with cached embeddings) when the base is first opened by a process.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KnowledgeBaseRow {
    /// UUID.
    pub id: String,
    /// Owner.
    #[serde(skip)]
    pub user_id: String,
    /// Name (`^[A-Za-z0-9_-]{1,64}$`, unique per owner).
    pub name: String,
    /// Embedding provider label (`OpenAI`, ...).
    pub embedding_provider: String,
    /// Embedding model id.
    pub embedding_model: String,
    /// Chunk size (characters).
    pub chunk_size: i64,
    /// Chunk overlap (characters).
    pub chunk_overlap: i64,
    /// Preferred separator.
    pub separator: Option<String>,
    /// Column configuration of table ingestion.
    pub column_config: Option<Value>,
    /// `sqlite` (local).
    pub backend_type: String,
    /// Chunk count.
    pub chunks: i64,
    /// Word count.
    pub words: i64,
    /// Character count.
    pub characters: i64,
    /// Text bytes.
    pub size_bytes: i64,
    /// Source types seen (`file_upload`, `flow`, `memory`).
    pub source_types: Vec<String>,
    /// `ready`, `ingesting`, `failed`.
    pub status: String,
    /// Last failure.
    pub failure_reason: Option<String>,
    /// Last ingestion job.
    pub last_job_id: Option<String>,
    /// Creation time.
    pub created_at: String,
    /// Last update.
    pub updated_at: String,
}

/// One source document of a knowledge base (`kb_document`).
#[derive(Debug, Clone, PartialEq)]
pub struct KbDocumentRow {
    /// UUID.
    pub id: String,
    /// Knowledge base.
    pub kb_id: String,
    /// Title (unique per base: a re-upload replaces).
    pub title: String,
    /// Full text.
    pub text: String,
    /// Caller metadata.
    pub metadata: Value,
    /// `file_upload`, `flow`, `memory`.
    pub source_type: String,
    /// Ingestion job that wrote it.
    pub job_id: Option<String>,
    /// Creation time.
    pub created_at: String,
}

/// A memory base (`memory_base`): a flow's chat history captured into its own knowledge base.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemoryBaseRow {
    /// UUID.
    pub id: String,
    /// Owner.
    pub user_id: String,
    /// Flow whose messages are captured.
    pub flow_id: String,
    /// Name (unique per owner).
    pub name: String,
    /// Workflow runs of a session before its new messages are ingested.
    pub threshold: i64,
    /// Ingest automatically when the threshold is reached.
    pub auto_capture: bool,
    /// Embedding provider label.
    pub embedding_provider: String,
    /// Embedding model id.
    pub embedding_model: String,
    /// Summarise with a model before ingesting (accepted; see the README).
    pub preprocessing: bool,
    /// Preprocessing model.
    pub preproc_model: Option<String>,
    /// Preprocessing instructions.
    pub preproc_instructions: Option<String>,
    /// Preprocessing kill phrase.
    pub preproc_kill_phrase: Option<String>,
    /// Backing knowledge base name (generated).
    pub kb_name: String,
    /// Creation time.
    pub created_at: String,
}

/// Capture state of one session of a memory base (`memory_base_session`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemorySessionRow {
    /// UUID.
    pub id: String,
    /// Memory base.
    pub memory_base_id: String,
    /// Chat session.
    pub session_id: String,
    /// Timestamp of the last ingested message.
    pub cursor_id: Option<String>,
    /// Messages ingested so far.
    pub total_processed: i64,
    /// Last ingestion time.
    pub last_sync_at: Option<String>,
    /// The session's memories are to be purged.
    pub purge_pending: bool,
    /// Workflow runs not yet ingested.
    pub pending_count: i64,
}

/// One run's trace (`trace`).
#[derive(Debug, Clone, PartialEq)]
pub struct TraceRow {
    /// Trace id (the run / job id).
    pub id: String,
    /// Flow.
    pub flow_id: String,
    /// Session.
    pub session_id: String,
    /// Flow name.
    pub name: String,
    /// `unset`, `ok`, `error`.
    pub status: String,
    /// Start (RFC 3339).
    pub start_time: String,
    /// End.
    pub end_time: Option<String>,
    /// Wall time in ms.
    pub total_latency_ms: i64,
    /// Tokens reported by model components.
    pub total_tokens: i64,
    /// Owner.
    pub user_id: String,
    /// `{input_value}`.
    pub input: Option<Value>,
    /// `{text}` of the last AI message.
    pub output: Option<Value>,
}

/// One vertex build of a trace (`span`).
#[derive(Debug, Clone, PartialEq)]
pub struct SpanRow {
    /// UUID.
    pub id: String,
    /// Trace.
    pub trace_id: String,
    /// Parent span.
    pub parent_span_id: Option<String>,
    /// Vertex display name and id.
    pub name: String,
    /// `chain`, `llm`, `tool`, `retriever`, `embedding`, `parser`.
    pub span_type: String,
    /// `ok` / `error`.
    pub status: String,
    /// Start.
    pub start_time: String,
    /// End.
    pub end_time: Option<String>,
    /// Build time in ms.
    pub latency_ms: i64,
    /// Inputs (vertex parameters).
    pub inputs: Option<Value>,
    /// Outputs.
    pub outputs: Option<Value>,
    /// Error text.
    pub error: Option<String>,
    /// `internal`.
    pub span_kind: String,
    /// `{vertex_id, token_usage, model_name}`.
    pub attributes: Value,
}

/// A refresh-token session row (`refresh_session`).
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshSession {
    /// Hex SHA-256 of `sid || user_id`.
    pub session_digest: String,
    /// Owner.
    pub user_id: String,
    /// Hex SHA-256 of the `jti` of the only refresh token currently valid for this session.
    pub jti_digest: String,
    /// Expiry (RFC 3339).
    pub expires_at: String,
    /// Revoked by logout, password change or token reuse.
    pub revoked: bool,
}

/// Distinguish "key absent" from "key is null" in PATCH bodies.
pub fn double_option<'de, T, D>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

fn default_access() -> String {
    "PRIVATE".into()
}
fn default_flow_type() -> String {
    "workflow".into()
}

/// A project (folder).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Folder {
    /// UUID.
    pub id: String,
    /// Unique name.
    pub name: String,
    /// Description.
    pub description: Option<String>,
    /// Parent folder.
    pub parent_id: Option<String>,
    /// Project auth settings (MCP).
    pub auth_settings: Option<Value>,
    /// True for the auto-created default project.
    #[serde(default)]
    pub is_personal: bool,
    /// Creation time (RFC 3339).
    #[serde(default)]
    pub created_at: String,
    /// Owner.
    #[serde(default)]
    pub user_id: Option<String>,
}

/// Fields of a new folder.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewFolder {
    /// Name.
    pub name: String,
    /// Description.
    #[serde(default)]
    pub description: Option<String>,
    /// Parent.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Auth settings.
    #[serde(default)]
    pub auth_settings: Option<Value>,
}

/// Patch of a folder.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FolderPatch {
    /// New name.
    #[serde(default)]
    pub name: Option<String>,
    /// New description (`null` clears).
    #[serde(default, deserialize_with = "double_option")]
    pub description: Option<Option<String>>,
    /// New parent (`null` clears).
    #[serde(default, deserialize_with = "double_option")]
    pub parent_id: Option<Option<String>>,
    /// New auth settings (`null` clears).
    #[serde(default, deserialize_with = "double_option")]
    pub auth_settings: Option<Option<Value>>,
}

/// A stored flow (`FlowRead`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Flow {
    /// UUID.
    pub id: String,
    /// Unique name.
    pub name: String,
    /// Description.
    pub description: Option<String>,
    /// The `{nodes, edges, viewport}` graph.
    pub data: Option<Value>,
    /// Saved component instead of a flow.
    pub is_component: bool,
    /// Last update (RFC 3339).
    pub updated_at: String,
    /// Callable through `/webhook`.
    pub webhook: bool,
    /// Unique URL alias.
    pub endpoint_name: Option<String>,
    /// Tags.
    pub tags: Vec<String>,
    /// UI lock.
    pub locked: bool,
    /// Exposed as an MCP tool.
    pub mcp_enabled: bool,
    /// `PRIVATE` or `PUBLIC`.
    pub access_type: String,
    /// `workflow` or `agent`.
    pub flow_type: String,
    /// Owner.
    pub user_id: String,
    /// Project.
    pub folder_id: Option<String>,
    /// Rotated on every change of `data`; used for `If-Match`.
    pub version_token: String,
    /// UI icon.
    pub icon: Option<String>,
    /// UI icon background.
    pub icon_bg_color: Option<String>,
    /// UI gradient.
    pub gradient: Option<String>,
    /// MCP tool name override.
    pub action_name: Option<String>,
    /// MCP tool description override.
    pub action_description: Option<String>,
    /// Exposed as an A2A agent (`/api/v1/a2a/{flow_id}/...`).
    #[serde(default)]
    pub a2a_enabled: bool,
    /// Fields merged over the generated A2A agent card.
    #[serde(default)]
    pub a2a_card_overrides: Option<Value>,
}

/// Body of `POST /flows/` and one element of `POST /flows/batch/`.
#[derive(Debug, Clone, Deserialize)]
pub struct NewFlow {
    /// Name.
    pub name: String,
    /// Description.
    #[serde(default)]
    pub description: Option<String>,
    /// Graph.
    #[serde(default)]
    pub data: Option<Value>,
    /// Component flag.
    #[serde(default)]
    pub is_component: Option<bool>,
    /// URL alias.
    #[serde(default)]
    pub endpoint_name: Option<String>,
    /// Tags.
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// Project (default project when absent).
    #[serde(default)]
    pub folder_id: Option<String>,
    /// Webhook flag.
    #[serde(default)]
    pub webhook: Option<bool>,
    /// Lock.
    #[serde(default)]
    pub locked: Option<bool>,
    /// MCP flag.
    #[serde(default)]
    pub mcp_enabled: Option<bool>,
    /// `PRIVATE` / `PUBLIC`.
    #[serde(default = "default_access")]
    pub access_type: String,
    /// `workflow` / `agent`.
    #[serde(default = "default_flow_type")]
    pub flow_type: String,
    /// Icon.
    #[serde(default)]
    pub icon: Option<String>,
    /// Icon background.
    #[serde(default)]
    pub icon_bg_color: Option<String>,
    /// Gradient.
    #[serde(default)]
    pub gradient: Option<String>,
    /// MCP tool name.
    #[serde(default)]
    pub action_name: Option<String>,
    /// MCP tool description.
    #[serde(default)]
    pub action_description: Option<String>,
    /// A2A exposure.
    #[serde(default)]
    pub a2a_enabled: Option<bool>,
    /// A2A card overrides.
    #[serde(default)]
    pub a2a_card_overrides: Option<Value>,
    /// Explicit id (import / restore).
    #[serde(default)]
    pub id: Option<String>,
}

impl NewFlow {
    /// A minimal new flow.
    pub fn named(name: &str) -> Self {
        serde_json::from_value(serde_json::json!({ "name": name })).expect("minimal flow body is valid")
    }
}

/// Body of `PATCH /flows/{id}`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FlowPatch {
    /// New name.
    #[serde(default)]
    pub name: Option<String>,
    /// Description (`null` clears).
    #[serde(default, deserialize_with = "double_option")]
    pub description: Option<Option<String>>,
    /// Graph (`null` clears).
    #[serde(default, deserialize_with = "double_option")]
    pub data: Option<Option<Value>>,
    /// Project (`null` moves to no project).
    #[serde(default, deserialize_with = "double_option")]
    pub folder_id: Option<Option<String>>,
    /// URL alias (`null` or empty clears).
    #[serde(default, deserialize_with = "double_option")]
    pub endpoint_name: Option<Option<String>>,
    /// Tags.
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// Component flag.
    #[serde(default)]
    pub is_component: Option<bool>,
    /// Webhook flag.
    #[serde(default)]
    pub webhook: Option<bool>,
    /// Lock.
    #[serde(default)]
    pub locked: Option<bool>,
    /// MCP flag.
    #[serde(default)]
    pub mcp_enabled: Option<bool>,
    /// Access type.
    #[serde(default)]
    pub access_type: Option<String>,
    /// Icon.
    #[serde(default, deserialize_with = "double_option")]
    pub icon: Option<Option<String>>,
    /// Icon background.
    #[serde(default, deserialize_with = "double_option")]
    pub icon_bg_color: Option<Option<String>>,
    /// Gradient.
    #[serde(default, deserialize_with = "double_option")]
    pub gradient: Option<Option<String>>,
    /// MCP tool name.
    #[serde(default, deserialize_with = "double_option")]
    pub action_name: Option<Option<String>>,
    /// MCP tool description.
    #[serde(default, deserialize_with = "double_option")]
    pub action_description: Option<Option<String>>,
    /// A2A exposure.
    #[serde(default)]
    pub a2a_enabled: Option<bool>,
    /// A2A card overrides (`null` clears).
    #[serde(default, deserialize_with = "double_option")]
    pub a2a_card_overrides: Option<Option<Value>>,
}

/// Filter of `list_flows`.
#[derive(Debug, Clone, Default)]
pub struct FlowQuery {
    /// Only flows of this owner (`None` = every owner; internal callers only).
    pub user_id: Option<String>,
    /// Only this project.
    pub folder_id: Option<String>,
    /// Only saved components.
    pub components_only: bool,
    /// Only runnable flows.
    pub flows_only: bool,
    /// Substring of name or description.
    pub search: Option<String>,
    /// Only flows with this MCP flag.
    pub mcp_enabled: Option<bool>,
    /// Rows to skip.
    pub offset: i64,
    /// Maximum rows (`None` = all).
    pub limit: Option<i64>,
}

/// A chat message row (`MessageResponse`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Id (assigned by the engine).
    pub id: String,
    /// Flow.
    pub flow_id: Option<String>,
    /// Run that produced it.
    #[serde(default)]
    pub run_id: Option<String>,
    /// Chat session.
    pub session_id: String,
    /// `User` / `Machine`.
    pub sender: String,
    /// Display name.
    pub sender_name: String,
    /// Text.
    pub text: String,
    /// Attached files.
    #[serde(default)]
    pub files: Vec<Value>,
    /// Error flag.
    #[serde(default)]
    pub error: bool,
    /// Edited flag.
    #[serde(default)]
    pub edit: bool,
    /// Properties (`state`, `source`, ...).
    #[serde(default)]
    pub properties: Map<String, Value>,
    /// `message`, `error`, ...
    #[serde(default)]
    pub category: Option<String>,
    /// Content blocks.
    #[serde(default)]
    pub content_blocks: Vec<Value>,
    /// Timestamp as produced by the engine.
    pub timestamp: String,
    /// Owner (the flow owner); not part of `MessageResponse`.
    #[serde(skip)]
    pub user_id: Option<String>,
}

/// Filter of `list_messages`.
#[derive(Debug, Clone, Default)]
pub struct MessageQuery {
    /// Owner filter (`None` = every owner; internal callers only).
    pub user_id: Option<String>,
    /// Flow filter.
    pub flow_id: Option<String>,
    /// Session filter.
    pub session_id: Option<String>,
    /// Sender filter.
    pub sender: Option<String>,
    /// Sender name filter.
    pub sender_name: Option<String>,
    /// `timestamp|sender|sender_name|session_id|text` (anything else = timestamp).
    pub order_by: Option<String>,
    /// Descending order.
    pub descending: bool,
    /// Maximum rows.
    pub limit: Option<i64>,
    /// Rows to skip.
    pub offset: i64,
}

/// Variable kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VariableKind {
    /// Plain value, returned as is.
    Generic,
    /// Secret value, never returned.
    Credential,
}

impl VariableKind {
    /// Wire/database name.
    pub fn as_str(self) -> &'static str {
        match self {
            VariableKind::Generic => "Generic",
            VariableKind::Credential => "Credential",
        }
    }
    /// Parse the wire name.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "Generic" => Some(VariableKind::Generic),
            "Credential" => Some(VariableKind::Credential),
            _ => None,
        }
    }
}

/// A variable row. `value` is AES-256-GCM ciphertext.
#[derive(Debug, Clone, PartialEq)]
pub struct Variable {
    /// UUID.
    pub id: String,
    /// Unique name.
    pub name: String,
    /// Kind.
    pub kind: VariableKind,
    /// Ciphertext.
    pub value: String,
    /// Template fields this variable fills by default.
    pub default_fields: Vec<String>,
    /// Owner.
    pub user_id: String,
    /// Upserted from the process environment at startup; read-only through the API.
    pub is_environment_managed: bool,
    /// Creation time.
    pub created_at: String,
    /// Last update.
    pub updated_at: String,
}

/// An API key row (the secret itself is never stored, only its SHA-256).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApiKeyRecord {
    /// UUID.
    pub id: String,
    /// Label.
    pub name: String,
    /// Hex SHA-256 of the key.
    #[serde(skip)]
    pub key_hash: String,
    /// `sk-...XXXX`.
    pub api_key: String,
    /// Creation time.
    pub created_at: String,
    /// Last use.
    pub last_used_at: Option<String>,
    /// Number of authenticated requests.
    pub total_uses: i64,
    /// Active flag.
    pub is_active: bool,
    /// Owner (the key authenticates as this user).
    #[serde(skip)]
    pub user_id: String,
    /// Optional expiry (RFC 3339); expired keys do not authenticate.
    #[serde(skip)]
    pub expires_at: Option<String>,
}

/// One row of the build log (`vertex_build`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VertexBuildRow {
    /// Row id.
    pub build_id: String,
    /// Flow.
    pub flow_id: String,
    /// Vertex id.
    pub id: String,
    /// Job / run id.
    pub job_id: Option<String>,
    /// Timestamp.
    pub timestamp: String,
    /// Build succeeded.
    pub valid: bool,
    /// Params repr (or the error).
    pub params: Option<String>,
    /// Serialised `ResultDataResponse`.
    pub data: Option<Value>,
    /// Artifacts.
    pub artifacts: Option<Value>,
}

/// One row of the transaction log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransactionRow {
    /// Row id.
    pub id: String,
    /// Timestamp.
    pub timestamp: String,
    /// Vertex.
    pub vertex_id: String,
    /// Target vertex.
    pub target_id: Option<String>,
    /// Inputs snapshot.
    pub inputs: Option<Value>,
    /// Outputs snapshot.
    pub outputs: Option<Value>,
    /// `success` / `error`.
    pub status: String,
    /// Error text.
    pub error: Option<String>,
    /// Flow.
    pub flow_id: String,
    /// Session.
    pub session_id: Option<String>,
}

/// Metadata of an uploaded user file (v2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileRecord {
    /// UUID.
    pub id: String,
    /// Display name (unique).
    pub name: String,
    /// Path relative to the files directory.
    pub path: String,
    /// Size in bytes.
    pub size: i64,
    /// Storage provider (`local`).
    pub provider: Option<String>,
    /// Creation time.
    pub created_at: String,
    /// Last update.
    pub updated_at: String,
    /// Owner.
    #[serde(skip)]
    pub user_id: String,
}
