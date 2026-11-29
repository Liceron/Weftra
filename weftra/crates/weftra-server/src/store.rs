//! The storage abstraction. [`crate::sqlite::SqliteStore`] is the shipped implementation.
//!
//! Every method that reads or writes an owned resource by id takes the owner's `user_id` and filters on
//! it in the query itself, so a foreign id behaves exactly like a missing one (the API answers 404).
//! The few global lookups (`find_flow`, `get_flow_global`, `authenticate_api_key`, users) are named so.

use async_trait::async_trait;
use serde_json::Value;

use crate::model::*;

/// Storage failure.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Row not found.
    #[error("{0}")]
    NotFound(String),
    /// Unique constraint violated.
    #[error("{0}")]
    Conflict(String),
    /// A value is not acceptable (bad name, bad reference).
    #[error("{0}")]
    Invalid(String),
    /// The backend failed.
    #[error("storage backend error: {0}")]
    Backend(String),
}

/// Storage result alias.
pub type StoreResult<T> = Result<T, StoreError>;

/// Persistence for everything the server stores. All ids are UUID strings except message ids
/// (assigned by the engine) and vertex ids.
#[async_trait]
pub trait FlowStore: Send + Sync {
    /// Cheap liveness probe (`SELECT 1`).
    async fn ping(&self) -> StoreResult<()>;

    /// Trigger persistence (spec 10 2.14); `None` when the backend does not support triggers.
    fn triggers(&self) -> Option<&dyn crate::triggers::TriggerStore> {
        None
    }

    // ---- users ----
    /// Create a user; usernames are unique.
    async fn create_user(&self, u: User) -> StoreResult<User>;
    /// One user by id.
    async fn get_user(&self, id: &str) -> StoreResult<Option<User>>;
    /// One user by username.
    async fn get_user_by_username(&self, username: &str) -> StoreResult<Option<User>>;
    /// A page of users ordered by username (`search` = substring of the username) plus the total.
    async fn list_users(&self, skip: i64, limit: i64, search: Option<&str>) -> StoreResult<(Vec<User>, i64)>;
    /// Replace a user row (matched by id).
    async fn update_user(&self, u: &User) -> StoreResult<User>;
    /// Delete a user and everything they own, in one transaction. Returns false when missing.
    async fn delete_user(&self, id: &str) -> StoreResult<bool>;
    /// The oldest active superuser.
    async fn first_superuser(&self) -> StoreResult<Option<User>>;
    /// Assign rows created before users existed (`flow.user_id = LOCAL_USER_ID`, NULL owners) to `user_id`.
    /// Idempotent; returns the number of rows changed.
    async fn backfill_owner(&self, user_id: &str) -> StoreResult<u64>;

    // ---- refresh sessions ----
    /// Store a refresh session.
    async fn create_refresh_session(&self, s: RefreshSession) -> StoreResult<()>;
    /// One refresh session.
    async fn get_refresh_session(&self, digest: &str) -> StoreResult<Option<RefreshSession>>;
    /// Atomically replace the current `jti_digest` (and expiry) when it still equals `old_jti_digest`
    /// and the session is live. Returns false when the session was revoked, expired or already rotated.
    async fn rotate_refresh_session(&self, digest: &str, old_jti_digest: &str, new_jti_digest: &str, expires_at: &str) -> StoreResult<bool>;
    /// Revoke one session.
    async fn revoke_refresh_session(&self, digest: &str) -> StoreResult<()>;
    /// Revoke every session of a user.
    async fn revoke_user_sessions(&self, user_id: &str) -> StoreResult<()>;

    // ---- flow versions (callers check flow ownership first) ----
    /// Store a snapshot with the next version number, then prune the oldest non-retained snapshots so that
    /// at most `max_entries` remain.
    async fn create_flow_version(&self, v: FlowVersion, max_entries: i64) -> StoreResult<FlowVersion>;
    /// Snapshots of a flow, newest first.
    async fn list_flow_versions(&self, flow_id: &str) -> StoreResult<Vec<FlowVersion>>;
    /// One snapshot of a flow.
    async fn get_flow_version(&self, flow_id: &str, id: &str) -> StoreResult<Option<FlowVersion>>;
    /// A snapshot by id whose flow belongs to `user_id`.
    async fn get_owned_flow_version(&self, user_id: &str, id: &str) -> StoreResult<Option<FlowVersion>>;
    /// Delete one snapshot.
    async fn delete_flow_version(&self, flow_id: &str, id: &str) -> StoreResult<bool>;

    // ---- durable v2 jobs ----
    /// Insert a job row (the `(user_id, dedupe_key)` pair is unique).
    async fn create_job(&self, j: &JobRow) -> StoreResult<()>;
    /// A job of the owner.
    async fn get_job(&self, user_id: &str, job_id: &str) -> StoreResult<Option<JobRow>>;
    /// The owner's job registered under an idempotency key.
    async fn find_job_by_dedupe(&self, user_id: &str, key: &str) -> StoreResult<Option<JobRow>>;
    /// Set the status (and, for final states, the end time, result and error).
    async fn update_job(&self, job_id: &str, status: &str, finished: Option<&str>, result: Option<&Value>, error: Option<&Value>) -> StoreResult<()>;
    /// Append a durable event (`seq` = the SSE id of the live stream).
    async fn add_job_event(&self, job_id: &str, seq: i64, event_type: &str, payload: &Value) -> StoreResult<()>;
    /// Stored events with `seq > after`, in order: `(seq, {"event", "data"})`.
    async fn list_job_events(&self, job_id: &str, after: i64) -> StoreResult<Vec<(i64, Value)>>;
    /// Startup: jobs left `queued`/`in_progress` by a previous process become `failed` (`worker_lost`).
    async fn fail_orphaned_jobs(&self) -> StoreResult<u64>;

    // ---- knowledge bases ----
    /// Create a knowledge base (names unique per owner: conflict).
    async fn create_kb(&self, kb: &KnowledgeBaseRow) -> StoreResult<()>;
    /// The owner's knowledge bases by name.
    async fn list_kbs(&self, user_id: &str) -> StoreResult<Vec<KnowledgeBaseRow>>;
    /// One knowledge base of the owner by name.
    async fn get_kb(&self, user_id: &str, name: &str) -> StoreResult<Option<KnowledgeBaseRow>>;
    /// Replace the mutable columns (stats, status, config) of a knowledge base.
    async fn update_kb(&self, kb: &KnowledgeBaseRow) -> StoreResult<()>;
    /// Delete a knowledge base of the owner with its documents and cached embeddings.
    async fn delete_kb(&self, user_id: &str, id: &str) -> StoreResult<bool>;
    /// Insert or replace (by title) a source document.
    async fn put_kb_document(&self, d: &KbDocumentRow) -> StoreResult<()>;
    /// Source documents of a knowledge base, oldest first.
    async fn list_kb_documents(&self, kb_id: &str) -> StoreResult<Vec<KbDocumentRow>>;
    /// Cached embeddings of a knowledge base for these text hashes.
    async fn get_kb_embeddings(&self, kb_id: &str, hashes: &[String]) -> StoreResult<Vec<(String, Vec<f32>)>>;
    /// Cache embeddings `(text hash, vector)`.
    async fn put_kb_embeddings(&self, kb_id: &str, rows: &[(String, Vec<f32>)]) -> StoreResult<()>;
    /// Drop the cached embeddings of a knowledge base.
    async fn delete_kb_embeddings(&self, kb_id: &str) -> StoreResult<()>;
    /// The owner's jobs of a kind (`ingestion`) for one target (`job.flow_id` = knowledge base id), newest first.
    async fn list_jobs_for(&self, user_id: &str, kind: &str, target_id: &str) -> StoreResult<Vec<JobRow>>;

    // ---- memory bases ----
    /// Create a memory base.
    async fn create_memory_base(&self, m: &MemoryBaseRow) -> StoreResult<()>;
    /// The owner's memory bases (optionally of one flow).
    async fn list_memory_bases(&self, user_id: &str, flow_id: Option<&str>) -> StoreResult<Vec<MemoryBaseRow>>;
    /// One memory base of the owner.
    async fn get_memory_base(&self, user_id: &str, id: &str) -> StoreResult<Option<MemoryBaseRow>>;
    /// Replace name / threshold / auto_capture of a memory base.
    async fn update_memory_base(&self, m: &MemoryBaseRow) -> StoreResult<()>;
    /// Delete a memory base of the owner and its sessions.
    async fn delete_memory_base(&self, user_id: &str, id: &str) -> StoreResult<bool>;
    /// Sessions of a memory base.
    async fn list_memory_sessions(&self, memory_base_id: &str) -> StoreResult<Vec<MemorySessionRow>>;
    /// Insert or replace (by memory base + session) a session row.
    async fn put_memory_session(&self, s: &MemorySessionRow) -> StoreResult<()>;

    // ---- traces ----
    /// Insert a trace, or update status / end / latency / tokens / output of an existing one.
    async fn upsert_trace(&self, t: &TraceRow) -> StoreResult<()>;
    /// Add a span.
    async fn add_span(&self, s: &SpanRow) -> StoreResult<()>;
    /// A page of the owner's traces (newest first) and the total.
    async fn list_traces(&self, user_id: &str, flow_id: Option<&str>, session_id: Option<&str>, offset: i64, limit: i64) -> StoreResult<(Vec<TraceRow>, i64)>;
    /// One trace of the owner.
    async fn get_trace(&self, user_id: &str, id: &str) -> StoreResult<Option<TraceRow>>;
    /// Spans of a trace in start order.
    async fn list_spans(&self, trace_id: &str) -> StoreResult<Vec<SpanRow>>;
    /// Delete a trace of the owner (and its spans).
    async fn delete_trace(&self, user_id: &str, id: &str) -> StoreResult<bool>;
    /// Startup: knowledge bases left `ingesting` by a previous process become `ready` with a failure note.
    async fn reset_ingesting_kbs(&self) -> StoreResult<u64>;
    /// Delete the owner's traces of a flow (all flows when `None`); returns how many.
    async fn delete_traces(&self, user_id: &str, flow_id: Option<&str>) -> StoreResult<u64>;

    // ---- A2A tasks ----
    /// Insert or replace a task of `owner` (`task` is the serialized `nexura_a2a::Task`).
    #[allow(clippy::too_many_arguments)]
    async fn put_a2a_task(&self, owner: &str, flow_id: &str, id: &str, context_id: &str, state: &str, task: &Value, job_id: Option<&str>) -> StoreResult<()>;
    /// One task of `owner`: `(flow id, task, job id)`.
    async fn get_a2a_task(&self, owner: &str, id: &str) -> StoreResult<Option<(String, Value, Option<String>)>>;
    /// Tasks of `owner`, newest first.
    async fn list_a2a_tasks(&self, owner: &str) -> StoreResult<Vec<Value>>;
    /// Delete a task of `owner`.
    async fn delete_a2a_task(&self, owner: &str, id: &str) -> StoreResult<()>;

    // ---- user MCP server configs ----
    /// The owner's MCP servers by name.
    async fn list_mcp_servers(&self, user_id: &str) -> StoreResult<Vec<McpServerRow>>;
    /// One MCP server of the owner.
    async fn get_mcp_server(&self, user_id: &str, name: &str) -> StoreResult<Option<McpServerRow>>;
    /// Create a server (names are unique per owner: conflict).
    async fn create_mcp_server(&self, r: &McpServerRow) -> StoreResult<()>;
    /// Replace the (encrypted) config of the owner's server; false when missing.
    async fn update_mcp_server(&self, user_id: &str, name: &str, config: &str) -> StoreResult<bool>;
    /// Delete the owner's server; false when missing.
    async fn delete_mcp_server(&self, user_id: &str, name: &str) -> StoreResult<bool>;
    /// Mark a job `suspended` with its (complete, replacing) metadata, engine checkpoint and resume state.
    async fn suspend_job(&self, job_id: &str, metadata: &Value, checkpoint: &Value, resume_state: &Value) -> StoreResult<()>;
    /// Atomically move the owner's `suspended` job whose pending request is `request_id` to `in_progress`.
    /// False when the job is not suspended, not the owner's, or waits on another request (single use).
    async fn claim_suspended_job(&self, user_id: &str, job_id: &str, request_id: &str) -> StoreResult<bool>;
    /// Replace a job's metadata.
    async fn set_job_metadata(&self, job_id: &str, metadata: &Value) -> StoreResult<()>;
    /// The owner's suspended jobs (optionally of one flow), oldest first.
    async fn list_suspended_jobs(&self, user_id: &str, flow_id: Option<&str>) -> StoreResult<Vec<JobRow>>;
    /// Highest stored event number of a job (0 when none).
    async fn max_job_event_seq(&self, job_id: &str) -> StoreResult<i64>;
    /// Suspended jobs paused (`job_metadata.suspended_at`) before the cutoff become `timed_out`.
    async fn expire_suspended_jobs(&self, suspended_before: &str) -> StoreResult<u64>;

    // ---- folders ----
    /// Create a folder; names are unique per owner.
    async fn create_folder(&self, user_id: &str, new: NewFolder, personal: bool) -> StoreResult<Folder>;
    /// The owner's folders by name (default project first).
    async fn list_folders(&self, user_id: &str) -> StoreResult<Vec<Folder>>;
    /// One folder of the owner.
    async fn get_folder(&self, user_id: &str, id: &str) -> StoreResult<Option<Folder>>;
    /// The owner's auto-created default folder, creating it when missing.
    async fn default_folder(&self, user_id: &str, name: &str) -> StoreResult<Folder>;
    /// Patch a folder of the owner.
    async fn update_folder(&self, user_id: &str, id: &str, patch: FolderPatch) -> StoreResult<Folder>;
    /// Delete a folder of the owner and the flows in it. Returns false when missing.
    async fn delete_folder(&self, user_id: &str, id: &str) -> StoreResult<bool>;

    // ---- flows ----
    /// Create a flow owned by `user_id`. A name clash (per owner) gets a ` (n)` suffix; an endpoint-name
    /// clash (global) is a conflict.
    async fn create_flow(&self, user_id: &str, new: NewFlow) -> StoreResult<Flow>;
    /// One flow of the owner.
    async fn get_flow(&self, user_id: &str, id: &str) -> StoreResult<Option<Flow>>;
    /// One flow by id regardless of the owner (public flows, internal use).
    async fn get_flow_global(&self, id: &str) -> StoreResult<Option<Flow>>;
    /// A flow by id or, failing that, by the globally unique `endpoint_name` (any owner).
    async fn find_flow(&self, id_or_endpoint: &str) -> StoreResult<Option<Flow>>;
    /// Filtered page of flows plus the total count (ordered by name).
    async fn list_flows(&self, q: &FlowQuery) -> StoreResult<(Vec<Flow>, i64)>;
    /// Apply a patch to a flow of the owner; `data` changes rotate `version_token`.
    async fn update_flow(&self, user_id: &str, id: &str, patch: FlowPatch) -> StoreResult<Flow>;
    /// Delete one flow of the owner.
    async fn delete_flow(&self, user_id: &str, id: &str) -> StoreResult<bool>;

    // ---- messages ----
    /// Insert, or update by id (streamed messages are written partial first, complete later).
    async fn upsert_message(&self, m: &Message) -> StoreResult<()>;
    /// Filtered messages.
    async fn list_messages(&self, q: &MessageQuery) -> StoreResult<Vec<Message>>;
    /// One message of the owner.
    async fn get_message(&self, user_id: &str, id: &str) -> StoreResult<Option<Message>>;
    /// Replace the text (and set the `edit` flag) of a message of the owner.
    async fn update_message_text(&self, user_id: &str, id: &str, text: &str) -> StoreResult<Message>;
    /// Delete messages of the owner by id; returns how many were deleted.
    async fn delete_messages(&self, user_id: &str, ids: &[String]) -> StoreResult<u64>;
    /// Delete every message of a session of the owner; returns how many.
    async fn delete_session(&self, user_id: &str, session_id: &str) -> StoreResult<u64>;
    /// Move the owner's messages of a session to a new session id.
    async fn rename_session(&self, user_id: &str, old: &str, new: &str) -> StoreResult<u64>;
    /// Distinct session ids of the owner.
    async fn list_sessions(&self, user_id: &str, flow_id: Option<&str>) -> StoreResult<Vec<String>>;

    // ---- variables ----
    /// Create a variable (value already encrypted by the caller).
    async fn create_variable(&self, v: Variable) -> StoreResult<Variable>;
    /// The owner's variables by name.
    async fn list_variables(&self, user_id: &str) -> StoreResult<Vec<Variable>>;
    /// A variable of the owner by name.
    async fn get_variable_by_name(&self, user_id: &str, name: &str) -> StoreResult<Option<Variable>>;
    /// A variable of the owner by id.
    async fn get_variable(&self, user_id: &str, id: &str) -> StoreResult<Option<Variable>>;
    /// Replace a variable row (matched by id and owner).
    async fn update_variable(&self, v: Variable) -> StoreResult<Variable>;
    /// Delete a variable of the owner.
    async fn delete_variable(&self, user_id: &str, id: &str) -> StoreResult<bool>;

    // ---- api keys ----
    /// Store a key (hash + masked form only).
    async fn create_api_key(&self, rec: ApiKeyRecord) -> StoreResult<ApiKeyRecord>;
    /// The owner's keys, newest first.
    async fn list_api_keys(&self, user_id: &str) -> StoreResult<Vec<ApiKeyRecord>>;
    /// Delete a key of the owner.
    async fn delete_api_key(&self, user_id: &str, id: &str) -> StoreResult<bool>;
    /// Look up an active, unexpired key by the SHA-256 of the presented secret and record the use.
    async fn authenticate_api_key(&self, key_hash: &str) -> StoreResult<Option<ApiKeyRecord>>;

    // ---- build log (callers check flow ownership first) ----
    /// Record a vertex build (keeps the 50 newest per vertex).
    async fn add_vertex_build(&self, row: VertexBuildRow) -> StoreResult<()>;
    /// Vertex builds of a flow, oldest first.
    async fn list_vertex_builds(&self, flow_id: &str) -> StoreResult<Vec<VertexBuildRow>>;
    /// Delete the vertex builds of a flow.
    async fn delete_vertex_builds(&self, flow_id: &str) -> StoreResult<u64>;
    /// Record a vertex transaction.
    async fn add_transaction(&self, row: TransactionRow) -> StoreResult<()>;
    /// A page of transactions (newest first) and the total.
    async fn list_transactions(&self, flow_id: &str, offset: i64, limit: i64) -> StoreResult<(Vec<TransactionRow>, i64)>;
    /// Store a batch of telemetry rows in order (the telemetry writer's flush), in one transaction when the
    /// backend has them. Vertex builds written here are not pruned per insert: retention is
    /// [`FlowStore::prune_telemetry`]'s job. The default writes row by row through the single-row methods.
    async fn write_telemetry(&self, rows: &[crate::telemetry::TelemetryRow]) -> StoreResult<()> {
        use crate::telemetry::TelemetryRow;
        for r in rows {
            match r {
                TelemetryRow::Transaction(t) => self.add_transaction(t.clone()).await?,
                TelemetryRow::VertexBuild(b) => self.add_vertex_build(b.clone()).await?,
                TelemetryRow::Span(s) => self.add_span(s).await?,
                TelemetryRow::Trace(t) => self.upsert_trace(t).await?,
            }
        }
        Ok(())
    }
    /// Retention: keep the newest `max_transactions` transactions of each flow in `tx_flows`, the newest
    /// `max_vertex_builds_per_vertex` builds of each vertex of the flows in `vb_flows`, and the newest
    /// `max_vertex_builds` builds overall. The default keeps everything.
    async fn prune_telemetry(&self, tx_flows: &[String], vb_flows: &[String], limits: &crate::telemetry::RetentionLimits) -> StoreResult<()> {
        let _ = (tx_flows, vb_flows, limits);
        Ok(())
    }
    /// [`FlowStore::find_flow`] for callers that load the graph through the flow cache: `data` may be
    /// left out (`None`). The default returns the full row.
    async fn find_flow_head(&self, id_or_endpoint: &str) -> StoreResult<Option<Flow>> {
        self.find_flow(id_or_endpoint).await
    }

    // ---- files ----
    /// Record a file (name must be unique per owner).
    async fn add_file(&self, f: FileRecord) -> StoreResult<FileRecord>;
    /// The owner's files by name.
    async fn list_files(&self, user_id: &str) -> StoreResult<Vec<FileRecord>>;
    /// One file of the owner.
    async fn get_file(&self, user_id: &str, id: &str) -> StoreResult<Option<FileRecord>>;
    /// Rename a file of the owner.
    async fn rename_file(&self, user_id: &str, id: &str, name: &str) -> StoreResult<FileRecord>;
    /// Delete a file row of the owner.
    async fn delete_file(&self, user_id: &str, id: &str) -> StoreResult<bool>;
}
