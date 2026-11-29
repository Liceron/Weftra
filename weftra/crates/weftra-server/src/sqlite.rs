//! SQLite implementation of [`FlowStore`] using runtime `sqlx::query` calls and embedded migrations.
//!
//! Owned resources are always filtered by `user_id` in SQL. Migration 1 is frozen; later migrations are
//! appended to [`MIGRATIONS`] and never edited once released.

use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Map, Value};
use sqlx::query::Query;
use sqlx::sqlite::{SqliteArguments, SqliteConnectOptions, SqlitePoolOptions, SqliteRow};
use sqlx::{Row, Sqlite, SqlitePool};

use crate::config::DatabaseLocation;
use crate::model::*;
use crate::store::{FlowStore, StoreError, StoreResult};

/// Embedded migrations: `(version, name, statements)`. One statement per string.
pub(crate) const MIGRATIONS: &[(i64, &str, &[&str])] = &[
    (
        1,
        "initial",
        &[
            "CREATE TABLE folder (id TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT, parent_id TEXT, auth_settings TEXT, is_personal INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL)",
            "CREATE UNIQUE INDEX folder_name_uq ON folder(name)",
            "CREATE TABLE flow (id TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT, icon TEXT, icon_bg_color TEXT, gradient TEXT, data TEXT, is_component INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL, webhook INTEGER NOT NULL DEFAULT 0, endpoint_name TEXT, tags TEXT NOT NULL DEFAULT '[]', locked INTEGER NOT NULL DEFAULT 0, mcp_enabled INTEGER NOT NULL DEFAULT 0, action_name TEXT, action_description TEXT, access_type TEXT NOT NULL DEFAULT 'PRIVATE', flow_type TEXT NOT NULL DEFAULT 'workflow', user_id TEXT NOT NULL, folder_id TEXT, version_token TEXT NOT NULL)",
            "CREATE UNIQUE INDEX flow_name_uq ON flow(name)",
            "CREATE UNIQUE INDEX flow_endpoint_uq ON flow(endpoint_name)",
            "CREATE INDEX flow_folder_ix ON flow(folder_id)",
            "CREATE TABLE message (id TEXT PRIMARY KEY, flow_id TEXT, run_id TEXT, session_id TEXT NOT NULL, sender TEXT NOT NULL, sender_name TEXT NOT NULL, text TEXT NOT NULL, files TEXT NOT NULL DEFAULT '[]', error INTEGER NOT NULL DEFAULT 0, edit INTEGER NOT NULL DEFAULT 0, properties TEXT NOT NULL DEFAULT '{}', category TEXT, content_blocks TEXT NOT NULL DEFAULT '[]', timestamp TEXT NOT NULL)",
            "CREATE INDEX message_session_ix ON message(session_id, timestamp)",
            "CREATE INDEX message_flow_ix ON message(flow_id, timestamp)",
            "CREATE TABLE variable (id TEXT PRIMARY KEY, name TEXT NOT NULL, type TEXT NOT NULL, value TEXT NOT NULL, default_fields TEXT NOT NULL DEFAULT '[]', created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
            "CREATE UNIQUE INDEX variable_name_uq ON variable(name)",
            "CREATE TABLE api_key (id TEXT PRIMARY KEY, name TEXT NOT NULL, key_hash TEXT NOT NULL, masked TEXT NOT NULL, created_at TEXT NOT NULL, last_used_at TEXT, total_uses INTEGER NOT NULL DEFAULT 0, is_active INTEGER NOT NULL DEFAULT 1)",
            "CREATE UNIQUE INDEX api_key_hash_uq ON api_key(key_hash)",
            "CREATE TABLE vertex_build (build_id TEXT PRIMARY KEY, flow_id TEXT NOT NULL, vertex_id TEXT NOT NULL, job_id TEXT, timestamp TEXT NOT NULL, valid INTEGER NOT NULL, params TEXT, data TEXT, artifacts TEXT)",
            "CREATE INDEX vertex_build_ix ON vertex_build(flow_id, vertex_id, timestamp)",
            "CREATE TABLE tx_log (id TEXT PRIMARY KEY, timestamp TEXT NOT NULL, vertex_id TEXT NOT NULL, target_id TEXT, inputs TEXT, outputs TEXT, status TEXT NOT NULL, error TEXT, flow_id TEXT NOT NULL, session_id TEXT)",
            "CREATE INDEX tx_log_ix ON tx_log(flow_id, timestamp)",
            "CREATE TABLE file (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL, size INTEGER NOT NULL, provider TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
            "CREATE UNIQUE INDEX file_name_uq ON file(name)",
        ],
    ),
    (
        2,
        "auth",
        &[
            "CREATE TABLE user (id TEXT PRIMARY KEY, username TEXT NOT NULL, password TEXT NOT NULL, session_version TEXT, profile_image TEXT, is_active INTEGER NOT NULL DEFAULT 0, is_superuser INTEGER NOT NULL DEFAULT 0, create_at TEXT NOT NULL, updated_at TEXT NOT NULL, last_login_at TEXT, store_api_key TEXT, optins TEXT)",
            "CREATE UNIQUE INDEX user_username_uq ON user(username)",
            // jti_digest: the only refresh token currently valid for the session (rotation + reuse detection)
            "CREATE TABLE refresh_session (session_digest TEXT PRIMARY KEY, user_id TEXT NOT NULL, jti_digest TEXT NOT NULL, expires_at TEXT NOT NULL, revoked INTEGER NOT NULL DEFAULT 0)",
            "CREATE INDEX refresh_session_user_ix ON refresh_session(user_id)",
            "ALTER TABLE api_key ADD COLUMN user_id TEXT",
            "ALTER TABLE api_key ADD COLUMN expires_at TEXT",
            "ALTER TABLE folder ADD COLUMN user_id TEXT",
            "ALTER TABLE variable ADD COLUMN user_id TEXT",
            "ALTER TABLE variable ADD COLUMN is_environment_managed INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE file ADD COLUMN user_id TEXT",
            "ALTER TABLE message ADD COLUMN user_id TEXT",
            "DROP INDEX folder_name_uq",
            "CREATE UNIQUE INDEX folder_user_name_uq ON folder(user_id, name)",
            "DROP INDEX flow_name_uq",
            "CREATE UNIQUE INDEX flow_user_name_uq ON flow(user_id, name)",
            "DROP INDEX variable_name_uq",
            "CREATE UNIQUE INDEX variable_user_name_uq ON variable(user_id, name)",
            "DROP INDEX file_name_uq",
            "CREATE UNIQUE INDEX file_user_name_uq ON file(user_id, name)",
            "CREATE INDEX message_user_ix ON message(user_id, session_id)",
            "CREATE INDEX flow_user_ix ON flow(user_id)",
            "CREATE INDEX folder_user_ix ON folder(user_id)",
            "CREATE INDEX api_key_user_ix ON api_key(user_id)",
        ],
    ),
    (
        3,
        "jobs",
        &[
            "CREATE TABLE job (job_id TEXT PRIMARY KEY, flow_id TEXT NOT NULL, user_id TEXT, status TEXT NOT NULL, type TEXT NOT NULL DEFAULT 'workflow', created_timestamp TEXT NOT NULL, finished_timestamp TEXT, dedupe_key TEXT, job_metadata TEXT, result TEXT, error TEXT, checkpoint TEXT)",
            "CREATE INDEX job_flow_ix ON job(flow_id, status)",
            "CREATE UNIQUE INDEX job_dedupe_uq ON job(user_id, dedupe_key)",
            "CREATE TABLE job_event (id TEXT PRIMARY KEY, job_id TEXT NOT NULL, seq INTEGER NOT NULL, event_type TEXT NOT NULL, payload TEXT, created_at TEXT NOT NULL)",
            "CREATE UNIQUE INDEX job_event_seq_uq ON job_event(job_id, seq)",
        ],
    ),
    (
        4,
        "flow_version",
        &[
            "CREATE TABLE flow_version (id TEXT PRIMARY KEY, flow_id TEXT NOT NULL, user_id TEXT, data TEXT, version_number INTEGER NOT NULL, description TEXT, retained INTEGER NOT NULL DEFAULT 0, retained_reason TEXT, created_at TEXT NOT NULL)",
            "CREATE UNIQUE INDEX flow_version_uq ON flow_version(flow_id, version_number)",
        ],
    ),
    (5, "job_resume", &["ALTER TABLE job ADD COLUMN resume_state TEXT", "CREATE INDEX job_user_status_ix ON job(user_id, status)"]),
    (
        6,
        "a2a",
        &[
            "ALTER TABLE flow ADD COLUMN a2a_enabled INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE flow ADD COLUMN a2a_card_overrides TEXT",
            "CREATE TABLE a2a_task (id TEXT NOT NULL, owner TEXT NOT NULL, flow_id TEXT NOT NULL, context_id TEXT, state TEXT NOT NULL, task TEXT NOT NULL, job_id TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, PRIMARY KEY (id, owner))",
        ],
    ),
    (
        7,
        "mcp_server",
        &[
            "CREATE TABLE mcp_server (id TEXT PRIMARY KEY, user_id TEXT NOT NULL, name TEXT NOT NULL, config TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
            "CREATE UNIQUE INDEX mcp_server_uq ON mcp_server(user_id, name)",
        ],
    ),
    (
        8,
        "knowledge",
        &[
            "CREATE TABLE knowledge_base (id TEXT PRIMARY KEY, user_id TEXT NOT NULL, name TEXT NOT NULL, embedding_provider TEXT NOT NULL, embedding_model TEXT NOT NULL, model_selection TEXT, chunk_size INTEGER NOT NULL DEFAULT 1000, chunk_overlap INTEGER NOT NULL DEFAULT 200, separator TEXT, column_config TEXT, backend_type TEXT NOT NULL DEFAULT 'sqlite', backend_config TEXT, chunks INTEGER NOT NULL DEFAULT 0, words INTEGER NOT NULL DEFAULT 0, characters INTEGER NOT NULL DEFAULT 0, size_bytes INTEGER NOT NULL DEFAULT 0, source_types TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'ready', failure_reason TEXT, last_job_id TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
            "CREATE UNIQUE INDEX knowledge_base_uq ON knowledge_base(user_id, name)",
            "CREATE TABLE kb_document (id TEXT PRIMARY KEY, kb_id TEXT NOT NULL, title TEXT NOT NULL, text TEXT NOT NULL, metadata TEXT NOT NULL DEFAULT '{}', source_type TEXT NOT NULL, job_id TEXT, created_at TEXT NOT NULL)",
            "CREATE UNIQUE INDEX kb_document_uq ON kb_document(kb_id, title)",
            "CREATE TABLE kb_embedding (kb_id TEXT NOT NULL, hash TEXT NOT NULL, vector TEXT NOT NULL, PRIMARY KEY (kb_id, hash))",
            "CREATE TABLE memory_base (id TEXT PRIMARY KEY, user_id TEXT NOT NULL, flow_id TEXT NOT NULL, name TEXT NOT NULL, threshold INTEGER NOT NULL DEFAULT 50, auto_capture INTEGER NOT NULL DEFAULT 1, embedding_provider TEXT NOT NULL DEFAULT '', embedding_model TEXT NOT NULL DEFAULT '', preprocessing INTEGER NOT NULL DEFAULT 0, preproc_model TEXT, preproc_instructions TEXT, preproc_kill_phrase TEXT, kb_name TEXT NOT NULL, created_at TEXT NOT NULL)",
            "CREATE UNIQUE INDEX memory_base_uq ON memory_base(user_id, name)",
            "CREATE TABLE memory_base_session (id TEXT PRIMARY KEY, memory_base_id TEXT NOT NULL, session_id TEXT NOT NULL, cursor_id TEXT, total_processed INTEGER NOT NULL DEFAULT 0, last_sync_at TEXT, purge_pending INTEGER NOT NULL DEFAULT 0, pending_count INTEGER NOT NULL DEFAULT 0)",
            "CREATE UNIQUE INDEX memory_base_session_uq ON memory_base_session(memory_base_id, session_id)",
        ],
    ),
    (
        9,
        "traces",
        &[
            "CREATE TABLE trace (id TEXT PRIMARY KEY, flow_id TEXT NOT NULL, session_id TEXT, name TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'unset', start_time TEXT NOT NULL, end_time TEXT, total_latency_ms INTEGER NOT NULL DEFAULT 0, total_tokens INTEGER NOT NULL DEFAULT 0, user_id TEXT NOT NULL, input TEXT, output TEXT)",
            "CREATE INDEX trace_flow_ix ON trace(user_id, flow_id, start_time)",
            "CREATE TABLE span (id TEXT PRIMARY KEY, trace_id TEXT NOT NULL, parent_span_id TEXT, name TEXT NOT NULL, span_type TEXT NOT NULL DEFAULT 'chain', status TEXT NOT NULL, start_time TEXT NOT NULL, end_time TEXT, latency_ms INTEGER NOT NULL DEFAULT 0, inputs TEXT, outputs TEXT, error TEXT, span_kind TEXT NOT NULL DEFAULT 'internal', attributes TEXT NOT NULL DEFAULT '{}')",
            "CREATE INDEX span_trace_ix ON span(trace_id, start_time)",
        ],
    ),
    // `trigger` + `trigger_event` (spec 10 2.14; statements in `triggers/store.rs`)
    (10, "triggers", crate::triggers::store::MIGRATION),
];

pub(crate) fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) fn backend(e: sqlx::Error) -> StoreError {
    match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => StoreError::Conflict(unique_message(d.message())),
        _ => StoreError::Backend(e.to_string()),
    }
}

fn unique_message(raw: &str) -> String {
    for (needle, what) in [
        ("flow.endpoint_name", "endpoint_name must be unique"),
        ("flow.name", "a flow with this name already exists"),
        ("folder.name", "a project with this name already exists"),
        ("variable.name", "a variable with this name already exists"),
        ("file.name", "a file with this name already exists"),
        ("user.username", "This username is unavailable."),
        ("mcp_server.", "Server already exists."),
        ("knowledge_base.", "A knowledge base with this name already exists"),
        ("memory_base.", "A memory base with this name already exists"),
    ] {
        if raw.contains(needle) {
            return what.to_owned();
        }
    }
    "unique constraint violated".to_owned()
}

pub(crate) fn json_text(v: &Value) -> String {
    v.to_string()
}

pub(crate) fn parse_json(s: Option<String>) -> Option<Value> {
    s.and_then(|s| serde_json::from_str(&s).ok())
}

pub(crate) enum Bind {
    S(String),
    I(i64),
}

pub(crate) fn apply<'q>(mut q: Query<'q, Sqlite, SqliteArguments<'q>>, binds: &'q [Bind]) -> Query<'q, Sqlite, SqliteArguments<'q>> {
    for b in binds {
        q = match b {
            Bind::S(s) => q.bind(s.as_str()),
            Bind::I(i) => q.bind(*i),
        };
    }
    q
}

/// `%x%` LIKE pattern with `\` as the escape character.
pub(crate) fn like_pattern(s: &str) -> String {
    format!("%{}%", s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))
}

/// SQLite-backed store.
///
/// A file database has two pools over the same connect options: `pool` (several connections, used for
/// reads; still writable) and `writer` (exactly one connection, used by every write of this file). SQLite
/// admits one writer at a time; with several write-capable connections, a writer that finds the lock
/// taken sleeps in SQLite's busy handler (1, 2, 5, 10 ... 100 ms steps) long after the lock was released,
/// which serialised concurrent runs behind those sleeps. One writer connection turns that into a FIFO wait
/// on the async pool, woken as soon as the previous write commits. In WAL mode readers never wait on it.
/// An in-memory database has a single connection that plays both roles.
#[derive(Clone)]
pub struct SqliteStore {
    pool: SqlitePool,
    writer: SqlitePool,
}

impl SqliteStore {
    /// Open (and fully migrate) the database at `location`.
    pub async fn open(location: &DatabaseLocation) -> StoreResult<Self> {
        Self::open_to_version(location, i64::MAX).await
    }

    /// Open and apply migrations up to `max_version` only. Used by upgrade tests to build an old schema.
    #[doc(hidden)]
    pub async fn open_to_version(location: &DatabaseLocation, max_version: i64) -> StoreResult<Self> {
        let (pool, writer) = match location {
            DatabaseLocation::Memory => {
                // A private in-memory database exists per connection: use exactly one and never recycle it.
                let opts = SqliteConnectOptions::from_str("sqlite::memory:").map_err(backend)?;
                let pool = SqlitePoolOptions::new()
                    .max_connections(1)
                    .min_connections(1)
                    .idle_timeout(None::<Duration>)
                    .max_lifetime(None::<Duration>)
                    .test_before_acquire(false)
                    .connect_with(opts)
                    .await
                    .map_err(backend)?;
                (pool.clone(), pool)
            }
            DatabaseLocation::File(path) => {
                if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                    std::fs::create_dir_all(dir).map_err(|e| StoreError::Backend(e.to_string()))?;
                }
                let opts = SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true)
                    .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                    // WAL + NORMAL (Langflow's default pragmas too): commits no longer fsync, only
                    // checkpoints do. Crash-safe (no corruption); a power loss can drop the last
                    // commits. FULL made ~15 fsyncs per /run (suspected cause of the server's
                    // flat throughput under load; not yet confirmed).
                    .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
                    .busy_timeout(Duration::from_secs(5));
                // the writer first: it creates the file and switches it to WAL before the readers open it
                // (no ping before each acquire: a local connection does not go stale, and the ping is a
                // round trip to the connection's worker thread on every query)
                let writer = SqlitePoolOptions::new().max_connections(1).test_before_acquire(false).connect_with(opts.clone()).await.map_err(backend)?;
                let pool = SqlitePoolOptions::new().max_connections(5).test_before_acquire(false).connect_with(opts).await.map_err(backend)?;
                (pool, writer)
            }
        };
        let store = Self { pool, writer };
        store.migrate(max_version).await?;
        Ok(store)
    }

    async fn migrate(&self, max_version: i64) -> StoreResult<()> {
        sqlx::query("CREATE TABLE IF NOT EXISTS _migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL)")
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        for (version, name, statements) in MIGRATIONS.iter().filter(|(v, _, _)| *v <= max_version) {
            let applied: Option<i64> = sqlx::query_scalar("SELECT version FROM _migrations WHERE version = ?").bind(*version).fetch_optional(&self.pool).await.map_err(backend)?;
            if applied.is_some() {
                continue;
            }
            let mut tx = self.writer.begin().await.map_err(backend)?;
            for s in *statements {
                sqlx::query(s).execute(&mut *tx).await.map_err(backend)?;
            }
            sqlx::query("INSERT INTO _migrations (version, name, applied_at) VALUES (?, ?, ?)").bind(*version).bind(*name).bind(now()).execute(&mut *tx).await.map_err(backend)?;
            tx.commit().await.map_err(backend)?;
        }
        Ok(())
    }

    /// Number of applied migrations (diagnostics, tests).
    pub async fn applied_migrations(&self) -> StoreResult<i64> {
        sqlx::query_scalar("SELECT COUNT(*) FROM _migrations").fetch_one(&self.pool).await.map_err(backend)
    }

    /// The connection pool (raw SQL in tests and diagnostics).
    #[doc(hidden)]
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// The single-connection pool that every write of this store goes through (diagnostics, tests).
    #[doc(hidden)]
    pub fn writer_pool(&self) -> &SqlitePool {
        &self.writer
    }

    /// Close every connection; later queries fail (used to test the health check).
    pub async fn close(&self) {
        self.pool.close().await;
        self.writer.close().await;
    }
}

// ---- row mapping -------------------------------------------------------------------------------

fn folder_from(r: &SqliteRow) -> Folder {
    Folder {
        id: r.get("id"),
        name: r.get("name"),
        description: r.get("description"),
        parent_id: r.get("parent_id"),
        auth_settings: parse_json(r.get("auth_settings")),
        is_personal: r.get::<i64, _>("is_personal") != 0,
        created_at: r.get("created_at"),
        user_id: r.get("user_id"),
    }
}

pub(crate) fn flow_from(r: &SqliteRow) -> Flow {
    flow_row(r, true)
}

/// A flow row; without `with_data` the graph JSON is not parsed (`data` = `None`).
fn flow_row(r: &SqliteRow, with_data: bool) -> Flow {
    let tags: Vec<String> = serde_json::from_str(&r.get::<String, _>("tags")).unwrap_or_default();
    Flow {
        id: r.get("id"),
        name: r.get("name"),
        description: r.get("description"),
        data: if with_data { parse_json(r.get("data")) } else { None },
        is_component: r.get::<i64, _>("is_component") != 0,
        updated_at: r.get("updated_at"),
        webhook: r.get::<i64, _>("webhook") != 0,
        endpoint_name: r.get("endpoint_name"),
        tags,
        locked: r.get::<i64, _>("locked") != 0,
        mcp_enabled: r.get::<i64, _>("mcp_enabled") != 0,
        access_type: r.get("access_type"),
        flow_type: r.get("flow_type"),
        user_id: r.get("user_id"),
        folder_id: r.get("folder_id"),
        version_token: r.get("version_token"),
        icon: r.get("icon"),
        icon_bg_color: r.get("icon_bg_color"),
        gradient: r.get("gradient"),
        action_name: r.get("action_name"),
        action_description: r.get("action_description"),
        a2a_enabled: r.get::<i64, _>("a2a_enabled") != 0,
        a2a_card_overrides: parse_json(r.get("a2a_card_overrides")),
    }
}

fn message_from(r: &SqliteRow) -> Message {
    Message {
        id: r.get("id"),
        flow_id: r.get("flow_id"),
        run_id: r.get("run_id"),
        session_id: r.get("session_id"),
        sender: r.get("sender"),
        sender_name: r.get("sender_name"),
        text: r.get("text"),
        files: serde_json::from_str(&r.get::<String, _>("files")).unwrap_or_default(),
        error: r.get::<i64, _>("error") != 0,
        edit: r.get::<i64, _>("edit") != 0,
        properties: serde_json::from_str::<Map<String, Value>>(&r.get::<String, _>("properties")).unwrap_or_default(),
        category: r.get("category"),
        content_blocks: serde_json::from_str(&r.get::<String, _>("content_blocks")).unwrap_or_default(),
        timestamp: r.get("timestamp"),
        user_id: r.get("user_id"),
    }
}

fn variable_from(r: &SqliteRow) -> Variable {
    Variable {
        id: r.get("id"),
        name: r.get("name"),
        kind: VariableKind::parse(&r.get::<String, _>("type")).unwrap_or(VariableKind::Generic),
        value: r.get("value"),
        default_fields: serde_json::from_str(&r.get::<String, _>("default_fields")).unwrap_or_default(),
        user_id: r.get::<Option<String>, _>("user_id").unwrap_or_default(),
        is_environment_managed: r.get::<i64, _>("is_environment_managed") != 0,
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

fn api_key_from(r: &SqliteRow) -> ApiKeyRecord {
    ApiKeyRecord {
        id: r.get("id"),
        name: r.get("name"),
        key_hash: r.get("key_hash"),
        api_key: r.get("masked"),
        created_at: r.get("created_at"),
        last_used_at: r.get("last_used_at"),
        total_uses: r.get("total_uses"),
        is_active: r.get::<i64, _>("is_active") != 0,
        user_id: r.get::<Option<String>, _>("user_id").unwrap_or_default(),
        expires_at: r.get("expires_at"),
    }
}

fn file_from(r: &SqliteRow) -> FileRecord {
    FileRecord {
        id: r.get("id"),
        name: r.get("name"),
        path: r.get("path"),
        size: r.get("size"),
        provider: r.get("provider"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
        user_id: r.get::<Option<String>, _>("user_id").unwrap_or_default(),
    }
}

fn user_from(r: &SqliteRow) -> User {
    User {
        id: r.get("id"),
        username: r.get("username"),
        password: r.get("password"),
        session_version: r.get::<Option<String>, _>("session_version").unwrap_or_default(),
        profile_image: r.get("profile_image"),
        is_active: r.get::<i64, _>("is_active") != 0,
        is_superuser: r.get::<i64, _>("is_superuser") != 0,
        create_at: r.get("create_at"),
        updated_at: r.get("updated_at"),
        last_login_at: r.get("last_login_at"),
        optins: parse_json(r.get("optins")),
    }
}

fn version_from(r: &SqliteRow) -> FlowVersion {
    FlowVersion {
        id: r.get("id"),
        flow_id: r.get("flow_id"),
        user_id: r.get::<Option<String>, _>("user_id").unwrap_or_default(),
        data: parse_json(r.get("data")),
        version_number: r.get("version_number"),
        description: r.get("description"),
        retained: r.get::<i64, _>("retained") != 0,
        retained_reason: r.get("retained_reason"),
        created_at: r.get("created_at"),
    }
}

fn job_from(r: &SqliteRow) -> JobRow {
    JobRow {
        job_id: r.get("job_id"),
        flow_id: r.get("flow_id"),
        user_id: r.get::<Option<String>, _>("user_id").unwrap_or_default(),
        status: r.get("status"),
        kind: r.get("type"),
        created_timestamp: r.get("created_timestamp"),
        finished_timestamp: r.get("finished_timestamp"),
        dedupe_key: r.get("dedupe_key"),
        job_metadata: parse_json(r.get("job_metadata")),
        result: parse_json(r.get("result")),
        error: parse_json(r.get("error")),
        checkpoint: parse_json(r.get("checkpoint")),
        resume_state: parse_json(r.get("resume_state")),
    }
}

fn trace_from(r: &SqliteRow) -> TraceRow {
    TraceRow {
        id: r.get("id"),
        flow_id: r.get("flow_id"),
        session_id: r.get::<Option<String>, _>("session_id").unwrap_or_default(),
        name: r.get("name"),
        status: r.get("status"),
        start_time: r.get("start_time"),
        end_time: r.get("end_time"),
        total_latency_ms: r.get("total_latency_ms"),
        total_tokens: r.get("total_tokens"),
        user_id: r.get("user_id"),
        input: parse_json(r.get("input")),
        output: parse_json(r.get("output")),
    }
}

fn span_from(r: &SqliteRow) -> SpanRow {
    SpanRow {
        id: r.get("id"),
        trace_id: r.get("trace_id"),
        parent_span_id: r.get("parent_span_id"),
        name: r.get("name"),
        span_type: r.get("span_type"),
        status: r.get("status"),
        start_time: r.get("start_time"),
        end_time: r.get("end_time"),
        latency_ms: r.get("latency_ms"),
        inputs: parse_json(r.get("inputs")),
        outputs: parse_json(r.get("outputs")),
        error: r.get("error"),
        span_kind: r.get("span_kind"),
        attributes: parse_json(r.get("attributes")).unwrap_or_else(|| Value::Object(Map::new())),
    }
}

fn kb_from(r: &SqliteRow) -> KnowledgeBaseRow {
    KnowledgeBaseRow {
        id: r.get("id"),
        user_id: r.get("user_id"),
        name: r.get("name"),
        embedding_provider: r.get("embedding_provider"),
        embedding_model: r.get("embedding_model"),
        chunk_size: r.get("chunk_size"),
        chunk_overlap: r.get("chunk_overlap"),
        separator: r.get("separator"),
        column_config: parse_json(r.get("column_config")),
        backend_type: r.get("backend_type"),
        chunks: r.get("chunks"),
        words: r.get("words"),
        characters: r.get("characters"),
        size_bytes: r.get("size_bytes"),
        source_types: parse_json(r.get("source_types")).and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default(),
        status: r.get("status"),
        failure_reason: r.get("failure_reason"),
        last_job_id: r.get("last_job_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

fn memory_base_from(r: &SqliteRow) -> MemoryBaseRow {
    MemoryBaseRow {
        id: r.get("id"),
        user_id: r.get("user_id"),
        flow_id: r.get("flow_id"),
        name: r.get("name"),
        threshold: r.get("threshold"),
        auto_capture: r.get::<i64, _>("auto_capture") != 0,
        embedding_provider: r.get("embedding_provider"),
        embedding_model: r.get("embedding_model"),
        preprocessing: r.get::<i64, _>("preprocessing") != 0,
        preproc_model: r.get("preproc_model"),
        preproc_instructions: r.get("preproc_instructions"),
        preproc_kill_phrase: r.get("preproc_kill_phrase"),
        kb_name: r.get("kb_name"),
        created_at: r.get("created_at"),
    }
}

fn memory_session_from(r: &SqliteRow) -> MemorySessionRow {
    MemorySessionRow {
        id: r.get("id"),
        memory_base_id: r.get("memory_base_id"),
        session_id: r.get("session_id"),
        cursor_id: r.get("cursor_id"),
        total_processed: r.get("total_processed"),
        last_sync_at: r.get("last_sync_at"),
        purge_pending: r.get::<i64, _>("purge_pending") != 0,
        pending_count: r.get("pending_count"),
    }
}

fn mcp_server_from(r: &SqliteRow) -> McpServerRow {
    McpServerRow { id: r.get("id"), user_id: r.get("user_id"), name: r.get("name"), config: r.get("config"), created_at: r.get("created_at"), updated_at: r.get("updated_at") }
}

fn refresh_from(r: &SqliteRow) -> RefreshSession {
    RefreshSession {
        session_digest: r.get("session_digest"),
        user_id: r.get("user_id"),
        jti_digest: r.get("jti_digest"),
        expires_at: r.get("expires_at"),
        revoked: r.get::<i64, _>("revoked") != 0,
    }
}

fn validate_endpoint(name: &Option<String>) -> StoreResult<Option<String>> {
    match name.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(n) if n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') => Ok(Some(n.to_owned())),
        Some(_) => Err(StoreError::Invalid("endpoint_name must match ^[a-zA-Z0-9_-]+$".into())),
    }
}

impl SqliteStore {
    async fn insert_flow(&self, f: &Flow) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO flow (id, name, description, icon, icon_bg_color, gradient, data, is_component, updated_at, webhook, endpoint_name, tags, locked, mcp_enabled, action_name, action_description, access_type, flow_type, user_id, folder_id, version_token, a2a_enabled, a2a_card_overrides) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(&f.id)
        .bind(&f.name)
        .bind(&f.description)
        .bind(&f.icon)
        .bind(&f.icon_bg_color)
        .bind(&f.gradient)
        .bind(f.data.as_ref().map(json_text))
        .bind(f.is_component)
        .bind(&f.updated_at)
        .bind(f.webhook)
        .bind(&f.endpoint_name)
        .bind(serde_json::to_string(&f.tags).unwrap_or_else(|_| "[]".into()))
        .bind(f.locked)
        .bind(f.mcp_enabled)
        .bind(&f.action_name)
        .bind(&f.action_description)
        .bind(&f.access_type)
        .bind(&f.flow_type)
        .bind(&f.user_id)
        .bind(&f.folder_id)
        .bind(&f.version_token)
        .bind(f.a2a_enabled)
        .bind(f.a2a_card_overrides.as_ref().map(json_text))
        .execute(&self.writer)
        .await
        .map_err(backend)?;
        Ok(())
    }

    async fn flow_name_taken(&self, user_id: &str, name: &str, except_id: Option<&str>) -> StoreResult<bool> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM flow WHERE user_id = ? AND name = ? AND id != ?")
            .bind(user_id)
            .bind(name)
            .bind(except_id.unwrap_or(""))
            .fetch_one(&self.pool)
            .await
            .map_err(backend)?;
        Ok(n > 0)
    }

    /// The folder must exist and belong to `user_id`.
    async fn check_folder(&self, user_id: &str, id: &Option<String>) -> StoreResult<()> {
        if let Some(id) = id {
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM folder WHERE id = ? AND user_id = ?").bind(id).bind(user_id).fetch_one(&self.pool).await.map_err(backend)?;
            if n == 0 {
                return Err(StoreError::Invalid(format!("project '{id}' does not exist")));
            }
        }
        Ok(())
    }
}

// ---- telemetry rows (shared by the single-row methods and the telemetry writer's batches) --------

async fn insert_trace<'e, E: sqlx::Executor<'e, Database = Sqlite>>(e: E, t: &TraceRow) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO trace (id, flow_id, session_id, name, status, start_time, end_time, total_latency_ms, total_tokens, user_id, input, output) VALUES (?,?,?,?,?,?,?,?,?,?,?,?) \
         ON CONFLICT(id) DO UPDATE SET status=excluded.status, end_time=excluded.end_time, total_latency_ms=trace.total_latency_ms + excluded.total_latency_ms, total_tokens=excluded.total_tokens, output=COALESCE(excluded.output, trace.output)",
    )
    .bind(&t.id)
    .bind(&t.flow_id)
    .bind(&t.session_id)
    .bind(&t.name)
    .bind(&t.status)
    .bind(&t.start_time)
    .bind(&t.end_time)
    .bind(t.total_latency_ms)
    .bind(t.total_tokens)
    .bind(&t.user_id)
    .bind(t.input.as_ref().map(json_text))
    .bind(t.output.as_ref().map(json_text))
    .execute(e)
    .await?;
    Ok(())
}

async fn insert_span<'e, E: sqlx::Executor<'e, Database = Sqlite>>(e: E, s: &SpanRow) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO span (id, trace_id, parent_span_id, name, span_type, status, start_time, end_time, latency_ms, inputs, outputs, error, span_kind, attributes) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
        .bind(&s.id)
        .bind(&s.trace_id)
        .bind(&s.parent_span_id)
        .bind(&s.name)
        .bind(&s.span_type)
        .bind(&s.status)
        .bind(&s.start_time)
        .bind(&s.end_time)
        .bind(s.latency_ms)
        .bind(s.inputs.as_ref().map(json_text))
        .bind(s.outputs.as_ref().map(json_text))
        .bind(&s.error)
        .bind(&s.span_kind)
        .bind(json_text(&s.attributes))
        .execute(e)
        .await?;
    Ok(())
}

async fn insert_transaction<'e, E: sqlx::Executor<'e, Database = Sqlite>>(e: E, row: &TransactionRow) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO tx_log (id, timestamp, vertex_id, target_id, inputs, outputs, status, error, flow_id, session_id) VALUES (?,?,?,?,?,?,?,?,?,?)")
        .bind(&row.id)
        .bind(&row.timestamp)
        .bind(&row.vertex_id)
        .bind(&row.target_id)
        .bind(row.inputs.as_ref().map(json_text))
        .bind(row.outputs.as_ref().map(json_text))
        .bind(&row.status)
        .bind(&row.error)
        .bind(&row.flow_id)
        .bind(&row.session_id)
        .execute(e)
        .await?;
    Ok(())
}

async fn insert_vertex_build<'e, E: sqlx::Executor<'e, Database = Sqlite>>(e: E, row: &VertexBuildRow) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO vertex_build (build_id, flow_id, vertex_id, job_id, timestamp, valid, params, data, artifacts) VALUES (?,?,?,?,?,?,?,?,?)")
        .bind(&row.build_id)
        .bind(&row.flow_id)
        .bind(&row.id)
        .bind(&row.job_id)
        .bind(&row.timestamp)
        .bind(row.valid)
        .bind(&row.params)
        .bind(row.data.as_ref().map(json_text))
        .bind(row.artifacts.as_ref().map(json_text))
        .execute(e)
        .await?;
    Ok(())
}

#[async_trait]
impl FlowStore for SqliteStore {
    async fn ping(&self) -> StoreResult<()> {
        sqlx::query("SELECT 1").execute(&self.writer).await.map_err(backend)?;
        Ok(())
    }

    fn triggers(&self) -> Option<&dyn crate::triggers::TriggerStore> {
        Some(self)
    }

    // ---- users ----

    async fn create_user(&self, u: User) -> StoreResult<User> {
        sqlx::query("INSERT INTO user (id, username, password, session_version, profile_image, is_active, is_superuser, create_at, updated_at, last_login_at, optins) VALUES (?,?,?,?,?,?,?,?,?,?,?)")
            .bind(&u.id)
            .bind(&u.username)
            .bind(&u.password)
            .bind(&u.session_version)
            .bind(&u.profile_image)
            .bind(u.is_active)
            .bind(u.is_superuser)
            .bind(&u.create_at)
            .bind(&u.updated_at)
            .bind(&u.last_login_at)
            .bind(u.optins.as_ref().map(json_text))
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(u)
    }

    async fn get_user(&self, id: &str) -> StoreResult<Option<User>> {
        let row = sqlx::query("SELECT * FROM user WHERE id = ?").bind(id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(user_from))
    }

    async fn get_user_by_username(&self, username: &str) -> StoreResult<Option<User>> {
        let row = sqlx::query("SELECT * FROM user WHERE username = ?").bind(username).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(user_from))
    }

    async fn list_users(&self, skip: i64, limit: i64, search: Option<&str>) -> StoreResult<(Vec<User>, i64)> {
        let (clause, binds) = match search.filter(|s| !s.is_empty()) {
            Some(s) => (" WHERE username LIKE ? ESCAPE '\\'", vec![Bind::S(like_pattern(s))]),
            None => ("", vec![]),
        };
        let count_sql = format!("SELECT COUNT(*) AS n FROM user{clause}");
        let total: i64 = apply(sqlx::query(&count_sql), &binds).fetch_one(&self.pool).await.map_err(backend)?.get("n");
        let sql = format!("SELECT * FROM user{clause} ORDER BY username LIMIT ? OFFSET ?");
        let mut all = binds;
        all.push(Bind::I(limit));
        all.push(Bind::I(skip.max(0)));
        let rows = apply(sqlx::query(&sql), &all).fetch_all(&self.pool).await.map_err(backend)?;
        Ok((rows.iter().map(user_from).collect(), total))
    }

    async fn update_user(&self, u: &User) -> StoreResult<User> {
        let n = sqlx::query("UPDATE user SET username=?, password=?, session_version=?, profile_image=?, is_active=?, is_superuser=?, updated_at=?, last_login_at=?, optins=? WHERE id=?")
            .bind(&u.username)
            .bind(&u.password)
            .bind(&u.session_version)
            .bind(&u.profile_image)
            .bind(u.is_active)
            .bind(u.is_superuser)
            .bind(&u.updated_at)
            .bind(&u.last_login_at)
            .bind(u.optins.as_ref().map(json_text))
            .bind(&u.id)
            .execute(&self.writer)
            .await
            .map_err(backend)?
            .rows_affected();
        if n == 0 {
            return Err(StoreError::NotFound("User not found".into()));
        }
        Ok(u.clone())
    }

    async fn delete_user(&self, id: &str) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(backend)?;
        for sql in [
            "DELETE FROM vertex_build WHERE flow_id IN (SELECT id FROM flow WHERE user_id = ?)",
            "DELETE FROM tx_log WHERE flow_id IN (SELECT id FROM flow WHERE user_id = ?)",
            "DELETE FROM message WHERE user_id = ?",
            "DELETE FROM flow_version WHERE flow_id IN (SELECT id FROM flow WHERE user_id = ?)",
            "DELETE FROM flow WHERE user_id = ?",
            "DELETE FROM folder WHERE user_id = ?",
            "DELETE FROM variable WHERE user_id = ?",
            "DELETE FROM api_key WHERE user_id = ?",
            "DELETE FROM file WHERE user_id = ?",
            "DELETE FROM refresh_session WHERE user_id = ?",
            "DELETE FROM job_event WHERE job_id IN (SELECT job_id FROM job WHERE user_id = ?)",
            "DELETE FROM job WHERE user_id = ?",
            "DELETE FROM mcp_server WHERE user_id = ?",
            "DELETE FROM span WHERE trace_id IN (SELECT id FROM trace WHERE user_id = ?)",
            "DELETE FROM trace WHERE user_id = ?",
            "DELETE FROM kb_document WHERE kb_id IN (SELECT id FROM knowledge_base WHERE user_id = ?)",
            "DELETE FROM kb_embedding WHERE kb_id IN (SELECT id FROM knowledge_base WHERE user_id = ?)",
            "DELETE FROM knowledge_base WHERE user_id = ?",
            "DELETE FROM memory_base_session WHERE memory_base_id IN (SELECT id FROM memory_base WHERE user_id = ?)",
            "DELETE FROM memory_base WHERE user_id = ?",
            "DELETE FROM a2a_task WHERE owner = ?",
        ] {
            sqlx::query(sql).bind(id).execute(&mut *tx).await.map_err(backend)?;
        }
        let n = sqlx::query("DELETE FROM user WHERE id = ?").bind(id).execute(&mut *tx).await.map_err(backend)?.rows_affected();
        tx.commit().await.map_err(backend)?;
        Ok(n > 0)
    }

    async fn first_superuser(&self) -> StoreResult<Option<User>> {
        let row = sqlx::query("SELECT * FROM user WHERE is_superuser = 1 AND is_active = 1 ORDER BY create_at, rowid LIMIT 1").fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(user_from))
    }

    async fn backfill_owner(&self, user_id: &str) -> StoreResult<u64> {
        let mut tx = self.writer.begin().await.map_err(backend)?;
        let mut n = sqlx::query("UPDATE flow SET user_id = ? WHERE user_id = ? OR user_id IS NULL OR user_id = ''").bind(user_id).bind(LOCAL_USER_ID).execute(&mut *tx).await.map_err(backend)?.rows_affected();
        for table in ["folder", "variable", "api_key", "file", "message"] {
            let sql = format!("UPDATE {table} SET user_id = ? WHERE user_id IS NULL");
            n += sqlx::query(&sql).bind(user_id).execute(&mut *tx).await.map_err(backend)?.rows_affected();
        }
        tx.commit().await.map_err(backend)?;
        Ok(n)
    }

    // ---- flow versions ----

    async fn create_flow_version(&self, v: FlowVersion, max_entries: i64) -> StoreResult<FlowVersion> {
        let mut tx = self.writer.begin().await.map_err(backend)?;
        let next: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(version_number), 0) + 1 FROM flow_version WHERE flow_id = ?").bind(&v.flow_id).fetch_one(&mut *tx).await.map_err(backend)?;
        let v = FlowVersion { version_number: next, ..v };
        sqlx::query("INSERT INTO flow_version (id, flow_id, user_id, data, version_number, description, retained, retained_reason, created_at) VALUES (?,?,?,?,?,?,?,?,?)")
            .bind(&v.id)
            .bind(&v.flow_id)
            .bind(&v.user_id)
            .bind(v.data.as_ref().map(json_text))
            .bind(v.version_number)
            .bind(&v.description)
            .bind(v.retained)
            .bind(&v.retained_reason)
            .bind(&v.created_at)
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM flow_version WHERE flow_id = ?").bind(&v.flow_id).fetch_one(&mut *tx).await.map_err(backend)?;
        let excess = total - max_entries.max(1);
        if excess > 0 {
            sqlx::query("DELETE FROM flow_version WHERE id IN (SELECT id FROM flow_version WHERE flow_id = ? AND retained = 0 AND id != ? ORDER BY version_number LIMIT ?)")
                .bind(&v.flow_id)
                .bind(&v.id)
                .bind(excess)
                .execute(&mut *tx)
                .await
                .map_err(backend)?;
        }
        tx.commit().await.map_err(backend)?;
        Ok(v)
    }

    async fn list_flow_versions(&self, flow_id: &str) -> StoreResult<Vec<FlowVersion>> {
        let rows = sqlx::query("SELECT * FROM flow_version WHERE flow_id = ? ORDER BY version_number DESC").bind(flow_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(version_from).collect())
    }

    async fn get_flow_version(&self, flow_id: &str, id: &str) -> StoreResult<Option<FlowVersion>> {
        let row = sqlx::query("SELECT * FROM flow_version WHERE flow_id = ? AND id = ?").bind(flow_id).bind(id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(version_from))
    }

    async fn get_owned_flow_version(&self, user_id: &str, id: &str) -> StoreResult<Option<FlowVersion>> {
        let row = sqlx::query("SELECT v.* FROM flow_version v JOIN flow f ON f.id = v.flow_id WHERE v.id = ? AND f.user_id = ?").bind(id).bind(user_id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(version_from))
    }

    async fn delete_flow_version(&self, flow_id: &str, id: &str) -> StoreResult<bool> {
        Ok(sqlx::query("DELETE FROM flow_version WHERE flow_id = ? AND id = ?").bind(flow_id).bind(id).execute(&self.writer).await.map_err(backend)?.rows_affected() > 0)
    }

    // ---- durable v2 jobs ----

    async fn create_job(&self, j: &JobRow) -> StoreResult<()> {
        sqlx::query("INSERT INTO job (job_id, flow_id, user_id, status, type, created_timestamp, finished_timestamp, dedupe_key, job_metadata, result, error) VALUES (?,?,?,?,?,?,?,?,?,?,?)")
            .bind(&j.job_id)
            .bind(&j.flow_id)
            .bind(&j.user_id)
            .bind(&j.status)
            .bind(&j.kind)
            .bind(&j.created_timestamp)
            .bind(&j.finished_timestamp)
            .bind(&j.dedupe_key)
            .bind(j.job_metadata.as_ref().map(json_text))
            .bind(j.result.as_ref().map(json_text))
            .bind(j.error.as_ref().map(json_text))
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn get_job(&self, user_id: &str, job_id: &str) -> StoreResult<Option<JobRow>> {
        let row = sqlx::query("SELECT * FROM job WHERE job_id = ? AND user_id = ?").bind(job_id).bind(user_id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(job_from))
    }

    async fn find_job_by_dedupe(&self, user_id: &str, key: &str) -> StoreResult<Option<JobRow>> {
        let row = sqlx::query("SELECT * FROM job WHERE user_id = ? AND dedupe_key = ?").bind(user_id).bind(key).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(job_from))
    }

    async fn update_job(&self, job_id: &str, status: &str, finished: Option<&str>, result: Option<&Value>, error: Option<&Value>) -> StoreResult<()> {
        sqlx::query("UPDATE job SET status = ?, finished_timestamp = COALESCE(?, finished_timestamp), result = COALESCE(?, result), error = COALESCE(?, error) WHERE job_id = ?")
            .bind(status)
            .bind(finished)
            .bind(result.map(json_text))
            .bind(error.map(json_text))
            .bind(job_id)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn add_job_event(&self, job_id: &str, seq: i64, event_type: &str, payload: &Value) -> StoreResult<()> {
        sqlx::query("INSERT INTO job_event (id, job_id, seq, event_type, payload, created_at) VALUES (?,?,?,?,?,?)")
            .bind(new_uuid())
            .bind(job_id)
            .bind(seq)
            .bind(event_type)
            .bind(json_text(payload))
            .bind(now())
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn list_job_events(&self, job_id: &str, after: i64) -> StoreResult<Vec<(i64, Value)>> {
        let rows = sqlx::query("SELECT seq, payload FROM job_event WHERE job_id = ? AND seq > ? ORDER BY seq").bind(job_id).bind(after).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(|r| (r.get::<i64, _>("seq"), parse_json(r.get("payload")).unwrap_or(Value::Null))).collect())
    }

    async fn suspend_job(&self, job_id: &str, metadata: &Value, checkpoint: &Value, resume_state: &Value) -> StoreResult<()> {
        sqlx::query("UPDATE job SET status = 'suspended', finished_timestamp = NULL, job_metadata = ?, checkpoint = ?, resume_state = ? WHERE job_id = ?")
            .bind(json_text(metadata))
            .bind(json_text(checkpoint))
            .bind(json_text(resume_state))
            .bind(job_id)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn claim_suspended_job(&self, user_id: &str, job_id: &str, request_id: &str) -> StoreResult<bool> {
        let n = sqlx::query("UPDATE job SET status = 'in_progress' WHERE job_id = ? AND user_id = ? AND status = 'suspended' AND json_extract(job_metadata, '$.pending_request.request_id') = ?")
            .bind(job_id)
            .bind(user_id)
            .bind(request_id)
            .execute(&self.writer)
            .await
            .map_err(backend)?
            .rows_affected();
        Ok(n == 1)
    }

    async fn set_job_metadata(&self, job_id: &str, metadata: &Value) -> StoreResult<()> {
        sqlx::query("UPDATE job SET job_metadata = ? WHERE job_id = ?").bind(json_text(metadata)).bind(job_id).execute(&self.writer).await.map_err(backend)?;
        Ok(())
    }

    async fn list_suspended_jobs(&self, user_id: &str, flow_id: Option<&str>) -> StoreResult<Vec<JobRow>> {
        let rows = sqlx::query("SELECT * FROM job WHERE user_id = ? AND status = 'suspended' AND (? IS NULL OR flow_id = ?) ORDER BY created_timestamp")
            .bind(user_id)
            .bind(flow_id)
            .bind(flow_id)
            .fetch_all(&self.pool)
            .await
            .map_err(backend)?;
        Ok(rows.iter().map(job_from).collect())
    }

    async fn max_job_event_seq(&self, job_id: &str) -> StoreResult<i64> {
        let n: Option<i64> = sqlx::query_scalar("SELECT MAX(seq) FROM job_event WHERE job_id = ?").bind(job_id).fetch_one(&self.pool).await.map_err(backend)?;
        Ok(n.unwrap_or(0))
    }

    async fn expire_suspended_jobs(&self, suspended_before: &str) -> StoreResult<u64> {
        Ok(sqlx::query("UPDATE job SET status = 'timed_out', finished_timestamp = ?, error = ? WHERE status = 'suspended' AND COALESCE(json_extract(job_metadata, '$.suspended_at'), created_timestamp) < ?")
            .bind(now())
            .bind(r#"{"type":"timed_out","message":"the suspended job expired before a decision arrived"}"#)
            .bind(suspended_before)
            .execute(&self.writer)
            .await
            .map_err(backend)?
            .rows_affected())
    }

    async fn create_kb(&self, kb: &KnowledgeBaseRow) -> StoreResult<()> {
        sqlx::query("INSERT INTO knowledge_base (id, user_id, name, embedding_provider, embedding_model, chunk_size, chunk_overlap, separator, column_config, backend_type, source_types, status, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(&kb.id)
            .bind(&kb.user_id)
            .bind(&kb.name)
            .bind(&kb.embedding_provider)
            .bind(&kb.embedding_model)
            .bind(kb.chunk_size)
            .bind(kb.chunk_overlap)
            .bind(&kb.separator)
            .bind(kb.column_config.as_ref().map(json_text))
            .bind(&kb.backend_type)
            .bind(serde_json::to_string(&kb.source_types).unwrap_or_else(|_| "[]".into()))
            .bind(&kb.status)
            .bind(&kb.created_at)
            .bind(&kb.updated_at)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn list_kbs(&self, user_id: &str) -> StoreResult<Vec<KnowledgeBaseRow>> {
        let rows = sqlx::query("SELECT * FROM knowledge_base WHERE user_id = ? ORDER BY name").bind(user_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(kb_from).collect())
    }

    async fn get_kb(&self, user_id: &str, name: &str) -> StoreResult<Option<KnowledgeBaseRow>> {
        let row = sqlx::query("SELECT * FROM knowledge_base WHERE user_id = ? AND name = ?").bind(user_id).bind(name).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(kb_from))
    }

    async fn update_kb(&self, kb: &KnowledgeBaseRow) -> StoreResult<()> {
        sqlx::query("UPDATE knowledge_base SET chunk_size=?, chunk_overlap=?, separator=?, column_config=?, chunks=?, words=?, characters=?, size_bytes=?, source_types=?, status=?, failure_reason=?, last_job_id=?, updated_at=? WHERE id=? AND user_id=?")
            .bind(kb.chunk_size)
            .bind(kb.chunk_overlap)
            .bind(&kb.separator)
            .bind(kb.column_config.as_ref().map(json_text))
            .bind(kb.chunks)
            .bind(kb.words)
            .bind(kb.characters)
            .bind(kb.size_bytes)
            .bind(serde_json::to_string(&kb.source_types).unwrap_or_else(|_| "[]".into()))
            .bind(&kb.status)
            .bind(&kb.failure_reason)
            .bind(&kb.last_job_id)
            .bind(now())
            .bind(&kb.id)
            .bind(&kb.user_id)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn delete_kb(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(backend)?;
        let n = sqlx::query("DELETE FROM knowledge_base WHERE id = ? AND user_id = ?").bind(id).bind(user_id).execute(&mut *tx).await.map_err(backend)?.rows_affected();
        if n > 0 {
            sqlx::query("DELETE FROM kb_document WHERE kb_id = ?").bind(id).execute(&mut *tx).await.map_err(backend)?;
            sqlx::query("DELETE FROM kb_embedding WHERE kb_id = ?").bind(id).execute(&mut *tx).await.map_err(backend)?;
        }
        tx.commit().await.map_err(backend)?;
        Ok(n > 0)
    }

    async fn put_kb_document(&self, d: &KbDocumentRow) -> StoreResult<()> {
        sqlx::query("INSERT INTO kb_document (id, kb_id, title, text, metadata, source_type, job_id, created_at) VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(kb_id, title) DO UPDATE SET text=excluded.text, metadata=excluded.metadata, source_type=excluded.source_type, job_id=excluded.job_id")
            .bind(&d.id)
            .bind(&d.kb_id)
            .bind(&d.title)
            .bind(&d.text)
            .bind(json_text(&d.metadata))
            .bind(&d.source_type)
            .bind(&d.job_id)
            .bind(&d.created_at)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn list_kb_documents(&self, kb_id: &str) -> StoreResult<Vec<KbDocumentRow>> {
        let rows = sqlx::query("SELECT * FROM kb_document WHERE kb_id = ? ORDER BY created_at, rowid").bind(kb_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows
            .iter()
            .map(|r| KbDocumentRow {
                id: r.get("id"),
                kb_id: r.get("kb_id"),
                title: r.get("title"),
                text: r.get("text"),
                metadata: parse_json(r.get("metadata")).unwrap_or_else(|| Value::Object(Map::new())),
                source_type: r.get("source_type"),
                job_id: r.get("job_id"),
                created_at: r.get("created_at"),
            })
            .collect())
    }

    async fn get_kb_embeddings(&self, kb_id: &str, hashes: &[String]) -> StoreResult<Vec<(String, Vec<f32>)>> {
        let mut out = vec![];
        for chunk in hashes.chunks(200) {
            let marks = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT hash, vector FROM kb_embedding WHERE kb_id = ? AND hash IN ({marks})");
            let mut q = sqlx::query(&sql).bind(kb_id);
            for h in chunk {
                q = q.bind(h);
            }
            for r in q.fetch_all(&self.pool).await.map_err(backend)? {
                if let Ok(v) = serde_json::from_str::<Vec<f32>>(&r.get::<String, _>("vector")) {
                    out.push((r.get("hash"), v));
                }
            }
        }
        Ok(out)
    }

    async fn put_kb_embeddings(&self, kb_id: &str, rows: &[(String, Vec<f32>)]) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(backend)?;
        for (h, v) in rows {
            sqlx::query("INSERT OR REPLACE INTO kb_embedding (kb_id, hash, vector) VALUES (?,?,?)")
                .bind(kb_id)
                .bind(h)
                .bind(serde_json::to_string(v).unwrap_or_else(|_| "[]".into()))
                .execute(&mut *tx)
                .await
                .map_err(backend)?;
        }
        tx.commit().await.map_err(backend)?;
        Ok(())
    }

    async fn reset_ingesting_kbs(&self) -> StoreResult<u64> {
        Ok(sqlx::query("UPDATE knowledge_base SET status = 'ready', failure_reason = 'the server restarted during an ingestion' WHERE status = 'ingesting'").execute(&self.writer).await.map_err(backend)?.rows_affected())
    }

    async fn delete_kb_embeddings(&self, kb_id: &str) -> StoreResult<()> {
        sqlx::query("DELETE FROM kb_embedding WHERE kb_id = ?").bind(kb_id).execute(&self.writer).await.map_err(backend)?;
        Ok(())
    }

    async fn list_jobs_for(&self, user_id: &str, kind: &str, target_id: &str) -> StoreResult<Vec<JobRow>> {
        let rows = sqlx::query("SELECT * FROM job WHERE user_id = ? AND type = ? AND flow_id = ? ORDER BY created_timestamp DESC").bind(user_id).bind(kind).bind(target_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(job_from).collect())
    }

    async fn create_memory_base(&self, m: &MemoryBaseRow) -> StoreResult<()> {
        sqlx::query("INSERT INTO memory_base (id, user_id, flow_id, name, threshold, auto_capture, embedding_provider, embedding_model, preprocessing, preproc_model, preproc_instructions, preproc_kill_phrase, kb_name, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(&m.id)
            .bind(&m.user_id)
            .bind(&m.flow_id)
            .bind(&m.name)
            .bind(m.threshold)
            .bind(m.auto_capture)
            .bind(&m.embedding_provider)
            .bind(&m.embedding_model)
            .bind(m.preprocessing)
            .bind(&m.preproc_model)
            .bind(&m.preproc_instructions)
            .bind(&m.preproc_kill_phrase)
            .bind(&m.kb_name)
            .bind(&m.created_at)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn list_memory_bases(&self, user_id: &str, flow_id: Option<&str>) -> StoreResult<Vec<MemoryBaseRow>> {
        let rows = sqlx::query("SELECT * FROM memory_base WHERE user_id = ? AND (? IS NULL OR flow_id = ?) ORDER BY name").bind(user_id).bind(flow_id).bind(flow_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(memory_base_from).collect())
    }

    async fn get_memory_base(&self, user_id: &str, id: &str) -> StoreResult<Option<MemoryBaseRow>> {
        let row = sqlx::query("SELECT * FROM memory_base WHERE id = ? AND user_id = ?").bind(id).bind(user_id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(memory_base_from))
    }

    async fn update_memory_base(&self, m: &MemoryBaseRow) -> StoreResult<()> {
        sqlx::query("UPDATE memory_base SET name = ?, threshold = ?, auto_capture = ? WHERE id = ? AND user_id = ?").bind(&m.name).bind(m.threshold).bind(m.auto_capture).bind(&m.id).bind(&m.user_id).execute(&self.writer).await.map_err(backend)?;
        Ok(())
    }

    async fn delete_memory_base(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        let n = sqlx::query("DELETE FROM memory_base WHERE id = ? AND user_id = ?").bind(id).bind(user_id).execute(&self.writer).await.map_err(backend)?.rows_affected();
        if n > 0 {
            sqlx::query("DELETE FROM memory_base_session WHERE memory_base_id = ?").bind(id).execute(&self.writer).await.map_err(backend)?;
        }
        Ok(n > 0)
    }

    async fn list_memory_sessions(&self, memory_base_id: &str) -> StoreResult<Vec<MemorySessionRow>> {
        let rows = sqlx::query("SELECT * FROM memory_base_session WHERE memory_base_id = ? ORDER BY session_id").bind(memory_base_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(memory_session_from).collect())
    }

    async fn put_memory_session(&self, s: &MemorySessionRow) -> StoreResult<()> {
        sqlx::query("INSERT INTO memory_base_session (id, memory_base_id, session_id, cursor_id, total_processed, last_sync_at, purge_pending, pending_count) VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(memory_base_id, session_id) DO UPDATE SET cursor_id=excluded.cursor_id, total_processed=excluded.total_processed, last_sync_at=excluded.last_sync_at, purge_pending=excluded.purge_pending, pending_count=excluded.pending_count")
            .bind(&s.id)
            .bind(&s.memory_base_id)
            .bind(&s.session_id)
            .bind(&s.cursor_id)
            .bind(s.total_processed)
            .bind(&s.last_sync_at)
            .bind(s.purge_pending)
            .bind(s.pending_count)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn upsert_trace(&self, t: &TraceRow) -> StoreResult<()> {
        insert_trace(&self.writer, t).await.map_err(backend)
    }

    async fn add_span(&self, s: &SpanRow) -> StoreResult<()> {
        insert_span(&self.writer, s).await.map_err(backend)
    }

    async fn list_traces(&self, user_id: &str, flow_id: Option<&str>, session_id: Option<&str>, offset: i64, limit: i64) -> StoreResult<(Vec<TraceRow>, i64)> {
        let wh = "user_id = ? AND (? IS NULL OR flow_id = ?) AND (? IS NULL OR session_id = ?)";
        let total: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM trace WHERE {wh}")).bind(user_id).bind(flow_id).bind(flow_id).bind(session_id).bind(session_id).fetch_one(&self.pool).await.map_err(backend)?;
        let rows = sqlx::query(&format!("SELECT * FROM trace WHERE {wh} ORDER BY start_time DESC LIMIT ? OFFSET ?"))
            .bind(user_id)
            .bind(flow_id)
            .bind(flow_id)
            .bind(session_id)
            .bind(session_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(backend)?;
        Ok((rows.iter().map(trace_from).collect(), total))
    }

    async fn get_trace(&self, user_id: &str, id: &str) -> StoreResult<Option<TraceRow>> {
        let row = sqlx::query("SELECT * FROM trace WHERE id = ? AND user_id = ?").bind(id).bind(user_id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(trace_from))
    }

    async fn list_spans(&self, trace_id: &str) -> StoreResult<Vec<SpanRow>> {
        let rows = sqlx::query("SELECT * FROM span WHERE trace_id = ? ORDER BY start_time, rowid").bind(trace_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(span_from).collect())
    }

    async fn delete_trace(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        let n = sqlx::query("DELETE FROM trace WHERE id = ? AND user_id = ?").bind(id).bind(user_id).execute(&self.writer).await.map_err(backend)?.rows_affected();
        if n > 0 {
            sqlx::query("DELETE FROM span WHERE trace_id = ?").bind(id).execute(&self.writer).await.map_err(backend)?;
        }
        Ok(n > 0)
    }

    async fn delete_traces(&self, user_id: &str, flow_id: Option<&str>) -> StoreResult<u64> {
        sqlx::query("DELETE FROM span WHERE trace_id IN (SELECT id FROM trace WHERE user_id = ? AND (? IS NULL OR flow_id = ?))").bind(user_id).bind(flow_id).bind(flow_id).execute(&self.writer).await.map_err(backend)?;
        Ok(sqlx::query("DELETE FROM trace WHERE user_id = ? AND (? IS NULL OR flow_id = ?)").bind(user_id).bind(flow_id).bind(flow_id).execute(&self.writer).await.map_err(backend)?.rows_affected())
    }

    #[allow(clippy::too_many_arguments)]
    async fn put_a2a_task(&self, owner: &str, flow_id: &str, id: &str, context_id: &str, state: &str, task: &Value, job_id: Option<&str>) -> StoreResult<()> {
        let ts = now();
        sqlx::query("INSERT INTO a2a_task (id, owner, flow_id, context_id, state, task, job_id, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?) ON CONFLICT(id, owner) DO UPDATE SET state=excluded.state, task=excluded.task, job_id=COALESCE(excluded.job_id, a2a_task.job_id), updated_at=excluded.updated_at")
            .bind(id)
            .bind(owner)
            .bind(flow_id)
            .bind(context_id)
            .bind(state)
            .bind(json_text(task))
            .bind(job_id)
            .bind(&ts)
            .bind(&ts)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn get_a2a_task(&self, owner: &str, id: &str) -> StoreResult<Option<(String, Value, Option<String>)>> {
        let row = sqlx::query("SELECT flow_id, task, job_id FROM a2a_task WHERE id = ? AND owner = ?").bind(id).bind(owner).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.map(|r| (r.get("flow_id"), parse_json(r.get("task")).unwrap_or(Value::Null), r.get("job_id"))))
    }

    async fn list_a2a_tasks(&self, owner: &str) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query("SELECT task FROM a2a_task WHERE owner = ? ORDER BY updated_at DESC").bind(owner).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().filter_map(|r| parse_json(r.get("task"))).collect())
    }

    async fn delete_a2a_task(&self, owner: &str, id: &str) -> StoreResult<()> {
        sqlx::query("DELETE FROM a2a_task WHERE id = ? AND owner = ?").bind(id).bind(owner).execute(&self.writer).await.map_err(backend)?;
        Ok(())
    }

    async fn list_mcp_servers(&self, user_id: &str) -> StoreResult<Vec<McpServerRow>> {
        let rows = sqlx::query("SELECT * FROM mcp_server WHERE user_id = ? ORDER BY name").bind(user_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(mcp_server_from).collect())
    }

    async fn get_mcp_server(&self, user_id: &str, name: &str) -> StoreResult<Option<McpServerRow>> {
        let row = sqlx::query("SELECT * FROM mcp_server WHERE user_id = ? AND name = ?").bind(user_id).bind(name).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(mcp_server_from))
    }

    async fn create_mcp_server(&self, r: &McpServerRow) -> StoreResult<()> {
        sqlx::query("INSERT INTO mcp_server (id, user_id, name, config, created_at, updated_at) VALUES (?,?,?,?,?,?)")
            .bind(&r.id)
            .bind(&r.user_id)
            .bind(&r.name)
            .bind(&r.config)
            .bind(&r.created_at)
            .bind(&r.updated_at)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn update_mcp_server(&self, user_id: &str, name: &str, config: &str) -> StoreResult<bool> {
        let n = sqlx::query("UPDATE mcp_server SET config = ?, updated_at = ? WHERE user_id = ? AND name = ?").bind(config).bind(now()).bind(user_id).bind(name).execute(&self.writer).await.map_err(backend)?.rows_affected();
        Ok(n > 0)
    }

    async fn delete_mcp_server(&self, user_id: &str, name: &str) -> StoreResult<bool> {
        let n = sqlx::query("DELETE FROM mcp_server WHERE user_id = ? AND name = ?").bind(user_id).bind(name).execute(&self.writer).await.map_err(backend)?.rows_affected();
        Ok(n > 0)
    }

    async fn fail_orphaned_jobs(&self) -> StoreResult<u64> {
        Ok(sqlx::query("UPDATE job SET status = 'failed', finished_timestamp = ?, error = ? WHERE status IN ('queued', 'in_progress')")
            .bind(now())
            .bind(r#"{"type":"worker_lost","message":"the server restarted while the job was running"}"#)
            .execute(&self.writer)
            .await
            .map_err(backend)?
            .rows_affected())
    }

    // ---- refresh sessions ----

    async fn create_refresh_session(&self, s: RefreshSession) -> StoreResult<()> {
        sqlx::query("INSERT INTO refresh_session (session_digest, user_id, jti_digest, expires_at, revoked) VALUES (?,?,?,?,?)")
            .bind(&s.session_digest)
            .bind(&s.user_id)
            .bind(&s.jti_digest)
            .bind(&s.expires_at)
            .bind(s.revoked)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn get_refresh_session(&self, digest: &str) -> StoreResult<Option<RefreshSession>> {
        let row = sqlx::query("SELECT * FROM refresh_session WHERE session_digest = ?").bind(digest).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(refresh_from))
    }

    async fn rotate_refresh_session(&self, digest: &str, old_jti_digest: &str, new_jti_digest: &str, expires_at: &str) -> StoreResult<bool> {
        let n = sqlx::query("UPDATE refresh_session SET jti_digest = ?, expires_at = ? WHERE session_digest = ? AND jti_digest = ? AND revoked = 0 AND expires_at > ?")
            .bind(new_jti_digest)
            .bind(expires_at)
            .bind(digest)
            .bind(old_jti_digest)
            .bind(now())
            .execute(&self.writer)
            .await
            .map_err(backend)?
            .rows_affected();
        Ok(n == 1)
    }

    async fn revoke_refresh_session(&self, digest: &str) -> StoreResult<()> {
        sqlx::query("UPDATE refresh_session SET revoked = 1 WHERE session_digest = ?").bind(digest).execute(&self.writer).await.map_err(backend)?;
        Ok(())
    }

    async fn revoke_user_sessions(&self, user_id: &str) -> StoreResult<()> {
        sqlx::query("UPDATE refresh_session SET revoked = 1 WHERE user_id = ?").bind(user_id).execute(&self.writer).await.map_err(backend)?;
        // expired and revoked rows are no longer useful
        sqlx::query("DELETE FROM refresh_session WHERE expires_at < ?").bind(now()).execute(&self.writer).await.map_err(backend)?;
        Ok(())
    }

    // ---- folders ----

    async fn create_folder(&self, user_id: &str, new: NewFolder, personal: bool) -> StoreResult<Folder> {
        let name = new.name.trim();
        if name.is_empty() {
            return Err(StoreError::Invalid("project name must not be empty".into()));
        }
        self.check_folder(user_id, &new.parent_id).await?;
        let f = Folder {
            id: new_uuid(),
            name: name.to_owned(),
            description: new.description,
            parent_id: new.parent_id,
            auth_settings: new.auth_settings,
            is_personal: personal,
            created_at: now(),
            user_id: Some(user_id.to_owned()),
        };
        sqlx::query("INSERT INTO folder (id, name, description, parent_id, auth_settings, is_personal, created_at, user_id) VALUES (?,?,?,?,?,?,?,?)")
            .bind(&f.id)
            .bind(&f.name)
            .bind(&f.description)
            .bind(&f.parent_id)
            .bind(f.auth_settings.as_ref().map(json_text))
            .bind(f.is_personal)
            .bind(&f.created_at)
            .bind(user_id)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(f)
    }

    async fn list_folders(&self, user_id: &str) -> StoreResult<Vec<Folder>> {
        let rows = sqlx::query("SELECT * FROM folder WHERE user_id = ? ORDER BY is_personal DESC, name").bind(user_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(folder_from).collect())
    }

    async fn get_folder(&self, user_id: &str, id: &str) -> StoreResult<Option<Folder>> {
        let row = sqlx::query("SELECT * FROM folder WHERE id = ? AND user_id = ?").bind(id).bind(user_id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(folder_from))
    }

    async fn default_folder(&self, user_id: &str, name: &str) -> StoreResult<Folder> {
        if let Some(r) = sqlx::query("SELECT * FROM folder WHERE user_id = ? AND is_personal = 1 ORDER BY created_at LIMIT 1").bind(user_id).fetch_optional(&self.pool).await.map_err(backend)? {
            return Ok(folder_from(&r));
        }
        match self.create_folder(user_id, NewFolder { name: name.to_owned(), ..NewFolder::default() }, true).await {
            Ok(f) => Ok(f),
            Err(StoreError::Conflict(_)) => {
                // a non-personal project of this user already uses the name: promote it
                sqlx::query("UPDATE folder SET is_personal = 1 WHERE user_id = ? AND name = ?").bind(user_id).bind(name).execute(&self.writer).await.map_err(backend)?;
                let r = sqlx::query("SELECT * FROM folder WHERE user_id = ? AND name = ?").bind(user_id).bind(name).fetch_one(&self.pool).await.map_err(backend)?;
                Ok(folder_from(&r))
            }
            Err(e) => Err(e),
        }
    }

    async fn update_folder(&self, user_id: &str, id: &str, patch: FolderPatch) -> StoreResult<Folder> {
        let mut f = self.get_folder(user_id, id).await?.ok_or_else(|| StoreError::NotFound("project not found".into()))?;
        if let Some(n) = patch.name {
            if n.trim().is_empty() {
                return Err(StoreError::Invalid("project name must not be empty".into()));
            }
            f.name = n.trim().to_owned();
        }
        if let Some(d) = patch.description {
            f.description = d;
        }
        if let Some(p) = patch.parent_id {
            if p.as_deref() == Some(id) {
                return Err(StoreError::Invalid("a project cannot be its own parent".into()));
            }
            self.check_folder(user_id, &p).await?;
            f.parent_id = p;
        }
        if let Some(a) = patch.auth_settings {
            f.auth_settings = a;
        }
        sqlx::query("UPDATE folder SET name = ?, description = ?, parent_id = ?, auth_settings = ? WHERE id = ? AND user_id = ?")
            .bind(&f.name)
            .bind(&f.description)
            .bind(&f.parent_id)
            .bind(f.auth_settings.as_ref().map(json_text))
            .bind(id)
            .bind(user_id)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(f)
    }

    async fn delete_folder(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(backend)?;
        let owned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM folder WHERE id = ? AND user_id = ?").bind(id).bind(user_id).fetch_one(&mut *tx).await.map_err(backend)?;
        if owned == 0 {
            return Ok(false);
        }
        sqlx::query("DELETE FROM flow_version WHERE flow_id IN (SELECT id FROM flow WHERE folder_id = ? AND user_id = ?)").bind(id).bind(user_id).execute(&mut *tx).await.map_err(backend)?;
        sqlx::query("DELETE FROM flow WHERE folder_id = ? AND user_id = ?").bind(id).bind(user_id).execute(&mut *tx).await.map_err(backend)?;
        sqlx::query("UPDATE folder SET parent_id = NULL WHERE parent_id = ? AND user_id = ?").bind(id).bind(user_id).execute(&mut *tx).await.map_err(backend)?;
        let n = sqlx::query("DELETE FROM folder WHERE id = ? AND user_id = ?").bind(id).bind(user_id).execute(&mut *tx).await.map_err(backend)?.rows_affected();
        tx.commit().await.map_err(backend)?;
        Ok(n > 0)
    }

    // ---- flows ----

    async fn create_flow(&self, user_id: &str, new: NewFlow) -> StoreResult<Flow> {
        let base = new.name.trim().to_owned();
        if base.is_empty() {
            return Err(StoreError::Invalid("flow name must not be empty".into()));
        }
        let endpoint = validate_endpoint(&new.endpoint_name)?;
        let folder_id = match &new.folder_id {
            Some(_) => new.folder_id.clone(),
            None => Some(self.default_folder(user_id, crate::DEFAULT_FOLDER_NAME).await?.id),
        };
        self.check_folder(user_id, &folder_id).await?;
        let mut name = base.clone();
        let mut n = 1;
        while self.flow_name_taken(user_id, &name, None).await? {
            name = format!("{base} ({n})");
            n += 1;
        }
        let f = Flow {
            id: new.id.unwrap_or_else(new_uuid),
            name,
            description: new.description,
            data: new.data,
            is_component: new.is_component.unwrap_or(false),
            updated_at: now(),
            webhook: new.webhook.unwrap_or(false),
            endpoint_name: endpoint,
            tags: new.tags.unwrap_or_default(),
            locked: new.locked.unwrap_or(false),
            mcp_enabled: new.mcp_enabled.unwrap_or(false),
            access_type: new.access_type,
            flow_type: new.flow_type,
            user_id: user_id.to_owned(),
            folder_id,
            version_token: new_uuid(),
            icon: new.icon,
            icon_bg_color: new.icon_bg_color,
            gradient: new.gradient,
            action_name: new.action_name,
            action_description: new.action_description,
            a2a_enabled: new.a2a_enabled.unwrap_or(false),
            a2a_card_overrides: new.a2a_card_overrides,
        };
        self.insert_flow(&f).await?;
        Ok(f)
    }

    async fn get_flow(&self, user_id: &str, id: &str) -> StoreResult<Option<Flow>> {
        let row = sqlx::query("SELECT * FROM flow WHERE id = ? AND user_id = ?").bind(id).bind(user_id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(flow_from))
    }

    async fn get_flow_global(&self, id: &str) -> StoreResult<Option<Flow>> {
        let row = sqlx::query("SELECT * FROM flow WHERE id = ?").bind(id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(flow_from))
    }

    async fn find_flow(&self, id_or_endpoint: &str) -> StoreResult<Option<Flow>> {
        if let Some(f) = self.get_flow_global(id_or_endpoint).await? {
            return Ok(Some(f));
        }
        let row = sqlx::query("SELECT * FROM flow WHERE endpoint_name = ?").bind(id_or_endpoint).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(flow_from))
    }

    async fn find_flow_head(&self, id_or_endpoint: &str) -> StoreResult<Option<Flow>> {
        let mut row = sqlx::query("SELECT * FROM flow WHERE id = ?").bind(id_or_endpoint).fetch_optional(&self.pool).await.map_err(backend)?;
        if row.is_none() {
            row = sqlx::query("SELECT * FROM flow WHERE endpoint_name = ?").bind(id_or_endpoint).fetch_optional(&self.pool).await.map_err(backend)?;
        }
        Ok(row.as_ref().map(|r| flow_row(r, false)))
    }

    async fn list_flows(&self, q: &FlowQuery) -> StoreResult<(Vec<Flow>, i64)> {
        let mut wh: Vec<&str> = vec![];
        let mut binds: Vec<Bind> = vec![];
        if let Some(u) = &q.user_id {
            wh.push("user_id = ?");
            binds.push(Bind::S(u.clone()));
        }
        if let Some(f) = &q.folder_id {
            wh.push("folder_id = ?");
            binds.push(Bind::S(f.clone()));
        }
        if q.components_only {
            wh.push("is_component = 1");
        }
        if q.flows_only {
            wh.push("is_component = 0");
        }
        if let Some(m) = q.mcp_enabled {
            wh.push("mcp_enabled = ?");
            binds.push(Bind::I(i64::from(m)));
        }
        if let Some(s) = q.search.as_ref().filter(|s| !s.is_empty()) {
            wh.push("(name LIKE ? ESCAPE '\\' OR COALESCE(description,'') LIKE ? ESCAPE '\\')");
            let pat = like_pattern(s);
            binds.push(Bind::S(pat.clone()));
            binds.push(Bind::S(pat));
        }
        let clause = if wh.is_empty() { String::new() } else { format!(" WHERE {}", wh.join(" AND ")) };
        let count_sql = format!("SELECT COUNT(*) AS n FROM flow{clause}");
        let total: i64 = apply(sqlx::query(&count_sql), &binds).fetch_one(&self.pool).await.map_err(backend)?.get("n");
        let sql = format!("SELECT * FROM flow{clause} ORDER BY name LIMIT ? OFFSET ?");
        let mut all = binds;
        all.push(Bind::I(q.limit.unwrap_or(-1)));
        all.push(Bind::I(q.offset.max(0)));
        let rows = apply(sqlx::query(&sql), &all).fetch_all(&self.pool).await.map_err(backend)?;
        Ok((rows.iter().map(flow_from).collect(), total))
    }

    async fn update_flow(&self, user_id: &str, id: &str, patch: FlowPatch) -> StoreResult<Flow> {
        let mut f = self.get_flow(user_id, id).await?.ok_or_else(|| StoreError::NotFound("flow not found".into()))?;
        if let Some(n) = patch.name {
            let n = n.trim().to_owned();
            if n.is_empty() {
                return Err(StoreError::Invalid("flow name must not be empty".into()));
            }
            if n != f.name && self.flow_name_taken(user_id, &n, Some(id)).await? {
                return Err(StoreError::Conflict("a flow with this name already exists".into()));
            }
            f.name = n;
        }
        if let Some(d) = patch.description {
            f.description = d;
        }
        if let Some(d) = patch.data {
            f.data = d;
            f.version_token = new_uuid();
        }
        if let Some(fid) = patch.folder_id {
            self.check_folder(user_id, &fid).await?;
            f.folder_id = fid;
        }
        if let Some(e) = patch.endpoint_name {
            f.endpoint_name = validate_endpoint(&e)?;
        }
        if let Some(t) = patch.tags {
            f.tags = t;
        }
        if let Some(v) = patch.is_component {
            f.is_component = v;
        }
        if let Some(v) = patch.webhook {
            f.webhook = v;
        }
        if let Some(v) = patch.locked {
            f.locked = v;
        }
        if let Some(v) = patch.mcp_enabled {
            f.mcp_enabled = v;
        }
        if let Some(v) = patch.access_type {
            f.access_type = v;
        }
        if let Some(v) = patch.icon {
            f.icon = v;
        }
        if let Some(v) = patch.icon_bg_color {
            f.icon_bg_color = v;
        }
        if let Some(v) = patch.gradient {
            f.gradient = v;
        }
        if let Some(v) = patch.action_name {
            f.action_name = v;
        }
        if let Some(v) = patch.action_description {
            f.action_description = v;
        }
        if let Some(v) = patch.a2a_enabled {
            f.a2a_enabled = v;
        }
        if let Some(v) = patch.a2a_card_overrides {
            f.a2a_card_overrides = v;
        }
        f.updated_at = now();
        sqlx::query(
            "UPDATE flow SET name=?, description=?, icon=?, icon_bg_color=?, gradient=?, data=?, is_component=?, updated_at=?, webhook=?, endpoint_name=?, tags=?, locked=?, mcp_enabled=?, action_name=?, action_description=?, access_type=?, folder_id=?, version_token=?, a2a_enabled=?, a2a_card_overrides=? WHERE id=? AND user_id=?",
        )
        .bind(&f.name)
        .bind(&f.description)
        .bind(&f.icon)
        .bind(&f.icon_bg_color)
        .bind(&f.gradient)
        .bind(f.data.as_ref().map(json_text))
        .bind(f.is_component)
        .bind(&f.updated_at)
        .bind(f.webhook)
        .bind(&f.endpoint_name)
        .bind(serde_json::to_string(&f.tags).unwrap_or_else(|_| "[]".into()))
        .bind(f.locked)
        .bind(f.mcp_enabled)
        .bind(&f.action_name)
        .bind(&f.action_description)
        .bind(&f.access_type)
        .bind(&f.folder_id)
        .bind(&f.version_token)
        .bind(f.a2a_enabled)
        .bind(f.a2a_card_overrides.as_ref().map(json_text))
        .bind(id)
        .bind(user_id)
        .execute(&self.writer)
        .await
        .map_err(backend)?;
        Ok(f)
    }

    async fn delete_flow(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(backend)?;
        let n = sqlx::query("DELETE FROM flow WHERE id = ? AND user_id = ?").bind(id).bind(user_id).execute(&mut *tx).await.map_err(backend)?.rows_affected();
        if n > 0 {
            sqlx::query("DELETE FROM flow_version WHERE flow_id = ?").bind(id).execute(&mut *tx).await.map_err(backend)?;
            // traces and memory bases (with their knowledge bases) belong to the flow
            for sql in [
                "DELETE FROM span WHERE trace_id IN (SELECT id FROM trace WHERE flow_id = ? AND user_id = ?)",
                "DELETE FROM trace WHERE flow_id = ? AND user_id = ?",
                "DELETE FROM kb_document WHERE kb_id IN (SELECT k.id FROM knowledge_base k JOIN memory_base m ON m.kb_name = k.name AND m.user_id = k.user_id WHERE m.flow_id = ? AND m.user_id = ?)",
                "DELETE FROM kb_embedding WHERE kb_id IN (SELECT k.id FROM knowledge_base k JOIN memory_base m ON m.kb_name = k.name AND m.user_id = k.user_id WHERE m.flow_id = ? AND m.user_id = ?)",
                "DELETE FROM knowledge_base WHERE id IN (SELECT k.id FROM knowledge_base k JOIN memory_base m ON m.kb_name = k.name AND m.user_id = k.user_id WHERE m.flow_id = ? AND m.user_id = ?)",
                "DELETE FROM memory_base_session WHERE memory_base_id IN (SELECT id FROM memory_base WHERE flow_id = ? AND user_id = ?)",
                "DELETE FROM memory_base WHERE flow_id = ? AND user_id = ?",
            ] {
                sqlx::query(sql).bind(id).bind(user_id).execute(&mut *tx).await.map_err(backend)?;
            }
        }
        tx.commit().await.map_err(backend)?;
        Ok(n > 0)
    }

    // ---- messages ----

    async fn upsert_message(&self, m: &Message) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO message (id, flow_id, run_id, session_id, sender, sender_name, text, files, error, edit, properties, category, content_blocks, timestamp, user_id) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) \
             ON CONFLICT(id) DO UPDATE SET flow_id=excluded.flow_id, run_id=excluded.run_id, session_id=excluded.session_id, sender=excluded.sender, sender_name=excluded.sender_name, text=excluded.text, files=excluded.files, error=excluded.error, edit=excluded.edit, properties=excluded.properties, category=excluded.category, content_blocks=excluded.content_blocks, timestamp=excluded.timestamp \
             WHERE message.user_id IS excluded.user_id",
        )
        .bind(&m.id)
        .bind(&m.flow_id)
        .bind(&m.run_id)
        .bind(&m.session_id)
        .bind(&m.sender)
        .bind(&m.sender_name)
        .bind(&m.text)
        .bind(serde_json::to_string(&m.files).unwrap_or_else(|_| "[]".into()))
        .bind(m.error)
        .bind(m.edit)
        .bind(serde_json::to_string(&m.properties).unwrap_or_else(|_| "{}".into()))
        .bind(&m.category)
        .bind(serde_json::to_string(&m.content_blocks).unwrap_or_else(|_| "[]".into()))
        .bind(&m.timestamp)
        .bind(&m.user_id)
        .execute(&self.writer)
        .await
        .map_err(backend)?;
        Ok(())
    }

    async fn list_messages(&self, q: &MessageQuery) -> StoreResult<Vec<Message>> {
        let mut wh: Vec<&str> = vec![];
        let mut binds: Vec<Bind> = vec![];
        for (col, val) in [("user_id", &q.user_id), ("flow_id", &q.flow_id), ("session_id", &q.session_id), ("sender", &q.sender), ("sender_name", &q.sender_name)] {
            if let Some(v) = val {
                wh.push(match col {
                    "user_id" => "user_id = ?",
                    "flow_id" => "flow_id = ?",
                    "session_id" => "session_id = ?",
                    "sender" => "sender = ?",
                    _ => "sender_name = ?",
                });
                binds.push(Bind::S(v.clone()));
            }
        }
        let clause = if wh.is_empty() { String::new() } else { format!(" WHERE {}", wh.join(" AND ")) };
        let col = match q.order_by.as_deref() {
            Some("sender") => "sender",
            Some("sender_name") => "sender_name",
            Some("session_id") => "session_id",
            Some("text") => "text",
            _ => "timestamp",
        };
        let dir = if q.descending { "DESC" } else { "ASC" };
        let sql = format!("SELECT * FROM message{clause} ORDER BY {col} {dir}, rowid {dir} LIMIT ? OFFSET ?");
        binds.push(Bind::I(q.limit.unwrap_or(-1)));
        binds.push(Bind::I(q.offset.max(0)));
        let rows = apply(sqlx::query(&sql), &binds).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(message_from).collect())
    }

    async fn get_message(&self, user_id: &str, id: &str) -> StoreResult<Option<Message>> {
        let row = sqlx::query("SELECT * FROM message WHERE id = ? AND user_id = ?").bind(id).bind(user_id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(message_from))
    }

    async fn update_message_text(&self, user_id: &str, id: &str, text: &str) -> StoreResult<Message> {
        let n = sqlx::query("UPDATE message SET text = ?, edit = 1 WHERE id = ? AND user_id = ?").bind(text).bind(id).bind(user_id).execute(&self.writer).await.map_err(backend)?.rows_affected();
        if n == 0 {
            return Err(StoreError::NotFound("message not found".into()));
        }
        self.get_message(user_id, id).await?.ok_or_else(|| StoreError::NotFound("message not found".into()))
    }

    async fn delete_messages(&self, user_id: &str, ids: &[String]) -> StoreResult<u64> {
        let mut total = 0;
        let mut tx = self.writer.begin().await.map_err(backend)?;
        for id in ids {
            total += sqlx::query("DELETE FROM message WHERE id = ? AND user_id = ?").bind(id).bind(user_id).execute(&mut *tx).await.map_err(backend)?.rows_affected();
        }
        tx.commit().await.map_err(backend)?;
        Ok(total)
    }

    async fn delete_session(&self, user_id: &str, session_id: &str) -> StoreResult<u64> {
        Ok(sqlx::query("DELETE FROM message WHERE session_id = ? AND user_id = ?").bind(session_id).bind(user_id).execute(&self.writer).await.map_err(backend)?.rows_affected())
    }

    async fn rename_session(&self, user_id: &str, old: &str, new: &str) -> StoreResult<u64> {
        Ok(sqlx::query("UPDATE message SET session_id = ? WHERE session_id = ? AND user_id = ?").bind(new).bind(old).bind(user_id).execute(&self.writer).await.map_err(backend)?.rows_affected())
    }

    async fn list_sessions(&self, user_id: &str, flow_id: Option<&str>) -> StoreResult<Vec<String>> {
        let rows = match flow_id {
            Some(f) => sqlx::query("SELECT DISTINCT session_id FROM message WHERE user_id = ? AND flow_id = ? ORDER BY session_id").bind(user_id).bind(f).fetch_all(&self.pool).await,
            None => sqlx::query("SELECT DISTINCT session_id FROM message WHERE user_id = ? ORDER BY session_id").bind(user_id).fetch_all(&self.pool).await,
        }
        .map_err(backend)?;
        Ok(rows.iter().map(|r| r.get::<String, _>("session_id")).collect())
    }

    // ---- variables ----

    async fn create_variable(&self, v: Variable) -> StoreResult<Variable> {
        sqlx::query("INSERT INTO variable (id, name, type, value, default_fields, created_at, updated_at, user_id, is_environment_managed) VALUES (?,?,?,?,?,?,?,?,?)")
            .bind(&v.id)
            .bind(&v.name)
            .bind(v.kind.as_str())
            .bind(&v.value)
            .bind(serde_json::to_string(&v.default_fields).unwrap_or_else(|_| "[]".into()))
            .bind(&v.created_at)
            .bind(&v.updated_at)
            .bind(&v.user_id)
            .bind(v.is_environment_managed)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(v)
    }

    async fn list_variables(&self, user_id: &str) -> StoreResult<Vec<Variable>> {
        let rows = sqlx::query("SELECT * FROM variable WHERE user_id = ? ORDER BY name").bind(user_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(variable_from).collect())
    }

    async fn get_variable_by_name(&self, user_id: &str, name: &str) -> StoreResult<Option<Variable>> {
        let row = sqlx::query("SELECT * FROM variable WHERE user_id = ? AND name = ?").bind(user_id).bind(name).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(variable_from))
    }

    async fn get_variable(&self, user_id: &str, id: &str) -> StoreResult<Option<Variable>> {
        let row = sqlx::query("SELECT * FROM variable WHERE id = ? AND user_id = ?").bind(id).bind(user_id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(variable_from))
    }

    async fn update_variable(&self, v: Variable) -> StoreResult<Variable> {
        let n = sqlx::query("UPDATE variable SET name=?, type=?, value=?, default_fields=?, updated_at=?, is_environment_managed=? WHERE id=? AND user_id=?")
            .bind(&v.name)
            .bind(v.kind.as_str())
            .bind(&v.value)
            .bind(serde_json::to_string(&v.default_fields).unwrap_or_else(|_| "[]".into()))
            .bind(&v.updated_at)
            .bind(v.is_environment_managed)
            .bind(&v.id)
            .bind(&v.user_id)
            .execute(&self.writer)
            .await
            .map_err(backend)?
            .rows_affected();
        if n == 0 {
            return Err(StoreError::NotFound("variable not found".into()));
        }
        Ok(v)
    }

    async fn delete_variable(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        Ok(sqlx::query("DELETE FROM variable WHERE id = ? AND user_id = ?").bind(id).bind(user_id).execute(&self.writer).await.map_err(backend)?.rows_affected() > 0)
    }

    // ---- api keys ----

    async fn create_api_key(&self, rec: ApiKeyRecord) -> StoreResult<ApiKeyRecord> {
        sqlx::query("INSERT INTO api_key (id, name, key_hash, masked, created_at, last_used_at, total_uses, is_active, user_id, expires_at) VALUES (?,?,?,?,?,?,?,?,?,?)")
            .bind(&rec.id)
            .bind(&rec.name)
            .bind(&rec.key_hash)
            .bind(&rec.api_key)
            .bind(&rec.created_at)
            .bind(&rec.last_used_at)
            .bind(rec.total_uses)
            .bind(rec.is_active)
            .bind(&rec.user_id)
            .bind(&rec.expires_at)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(rec)
    }

    async fn list_api_keys(&self, user_id: &str) -> StoreResult<Vec<ApiKeyRecord>> {
        let rows = sqlx::query("SELECT * FROM api_key WHERE user_id = ? ORDER BY created_at DESC, rowid DESC").bind(user_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(api_key_from).collect())
    }

    async fn delete_api_key(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        Ok(sqlx::query("DELETE FROM api_key WHERE id = ? AND user_id = ?").bind(id).bind(user_id).execute(&self.writer).await.map_err(backend)?.rows_affected() > 0)
    }

    async fn authenticate_api_key(&self, key_hash: &str) -> StoreResult<Option<ApiKeyRecord>> {
        let row = sqlx::query("SELECT * FROM api_key WHERE key_hash = ? AND is_active = 1 AND (expires_at IS NULL OR expires_at > ?)")
            .bind(key_hash)
            .bind(now())
            .fetch_optional(&self.pool)
            .await
            .map_err(backend)?;
        let Some(row) = row else { return Ok(None) };
        let mut rec = api_key_from(&row);
        let ts = now();
        sqlx::query("UPDATE api_key SET last_used_at = ?, total_uses = total_uses + 1 WHERE id = ?").bind(&ts).bind(&rec.id).execute(&self.writer).await.map_err(backend)?;
        rec.last_used_at = Some(ts);
        rec.total_uses += 1;
        Ok(Some(rec))
    }

    // ---- build log ----

    async fn add_vertex_build(&self, row: VertexBuildRow) -> StoreResult<()> {
        insert_vertex_build(&self.writer, &row).await.map_err(backend)?;
        sqlx::query(
            "DELETE FROM vertex_build WHERE flow_id = ? AND vertex_id = ? AND build_id NOT IN (SELECT build_id FROM vertex_build WHERE flow_id = ? AND vertex_id = ? ORDER BY timestamp DESC, rowid DESC LIMIT 50)",
        )
        .bind(&row.flow_id)
        .bind(&row.id)
        .bind(&row.flow_id)
        .bind(&row.id)
        .execute(&self.writer)
        .await
        .map_err(backend)?;
        Ok(())
    }

    async fn list_vertex_builds(&self, flow_id: &str) -> StoreResult<Vec<VertexBuildRow>> {
        let rows = sqlx::query("SELECT * FROM vertex_build WHERE flow_id = ? ORDER BY timestamp, rowid").bind(flow_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows
            .iter()
            .map(|r| VertexBuildRow {
                build_id: r.get("build_id"),
                flow_id: r.get("flow_id"),
                id: r.get("vertex_id"),
                job_id: r.get("job_id"),
                timestamp: r.get("timestamp"),
                valid: r.get::<i64, _>("valid") != 0,
                params: r.get("params"),
                data: parse_json(r.get("data")),
                artifacts: parse_json(r.get("artifacts")),
            })
            .collect())
    }

    async fn delete_vertex_builds(&self, flow_id: &str) -> StoreResult<u64> {
        Ok(sqlx::query("DELETE FROM vertex_build WHERE flow_id = ?").bind(flow_id).execute(&self.writer).await.map_err(backend)?.rows_affected())
    }

    async fn add_transaction(&self, row: TransactionRow) -> StoreResult<()> {
        insert_transaction(&self.writer, &row).await.map_err(backend)
    }

    async fn list_transactions(&self, flow_id: &str, offset: i64, limit: i64) -> StoreResult<(Vec<TransactionRow>, i64)> {
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tx_log WHERE flow_id = ?").bind(flow_id).fetch_one(&self.pool).await.map_err(backend)?;
        let rows = sqlx::query("SELECT * FROM tx_log WHERE flow_id = ? ORDER BY timestamp DESC, rowid DESC LIMIT ? OFFSET ?").bind(flow_id).bind(limit).bind(offset.max(0)).fetch_all(&self.pool).await.map_err(backend)?;
        let items = rows
            .iter()
            .map(|r| TransactionRow {
                id: r.get("id"),
                timestamp: r.get("timestamp"),
                vertex_id: r.get("vertex_id"),
                target_id: r.get("target_id"),
                inputs: parse_json(r.get("inputs")),
                outputs: parse_json(r.get("outputs")),
                status: r.get("status"),
                error: r.get("error"),
                flow_id: r.get("flow_id"),
                session_id: r.get("session_id"),
            })
            .collect();
        Ok((items, total))
    }

    async fn write_telemetry(&self, rows: &[crate::telemetry::TelemetryRow]) -> StoreResult<()> {
        use crate::telemetry::TelemetryRow;
        let mut tx = self.writer.begin().await.map_err(backend)?;
        for r in rows {
            match r {
                TelemetryRow::Transaction(t) => insert_transaction(&mut *tx, t).await,
                TelemetryRow::VertexBuild(b) => insert_vertex_build(&mut *tx, b).await,
                TelemetryRow::Span(s) => insert_span(&mut *tx, s).await,
                TelemetryRow::Trace(t) => insert_trace(&mut *tx, t).await,
            }
            .map_err(backend)?;
        }
        tx.commit().await.map_err(backend)
    }

    async fn prune_telemetry(&self, tx_flows: &[String], vb_flows: &[String], limits: &crate::telemetry::RetentionLimits) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(backend)?;
        for f in tx_flows {
            sqlx::query("DELETE FROM tx_log WHERE flow_id = ? AND id NOT IN (SELECT id FROM tx_log WHERE flow_id = ? ORDER BY timestamp DESC, rowid DESC LIMIT ?)")
                .bind(f)
                .bind(f)
                .bind(limits.max_transactions.max(0))
                .execute(&mut *tx)
                .await
                .map_err(backend)?;
        }
        for f in vb_flows {
            sqlx::query(
                "DELETE FROM vertex_build WHERE build_id IN (SELECT build_id FROM (SELECT build_id, ROW_NUMBER() OVER (PARTITION BY vertex_id ORDER BY timestamp DESC, rowid DESC) AS n FROM vertex_build WHERE flow_id = ?) WHERE n > ?)",
            )
            .bind(f)
            .bind(limits.max_vertex_builds_per_vertex.max(0))
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        }
        if !vb_flows.is_empty() {
            sqlx::query("DELETE FROM vertex_build WHERE build_id NOT IN (SELECT build_id FROM vertex_build ORDER BY timestamp DESC, rowid DESC LIMIT ?)")
                .bind(limits.max_vertex_builds.max(0))
                .execute(&mut *tx)
                .await
                .map_err(backend)?;
        }
        tx.commit().await.map_err(backend)
    }

    // ---- files ----

    async fn add_file(&self, f: FileRecord) -> StoreResult<FileRecord> {
        sqlx::query("INSERT INTO file (id, name, path, size, provider, created_at, updated_at, user_id) VALUES (?,?,?,?,?,?,?,?)")
            .bind(&f.id)
            .bind(&f.name)
            .bind(&f.path)
            .bind(f.size)
            .bind(&f.provider)
            .bind(&f.created_at)
            .bind(&f.updated_at)
            .bind(&f.user_id)
            .execute(&self.writer)
            .await
            .map_err(backend)?;
        Ok(f)
    }

    async fn list_files(&self, user_id: &str) -> StoreResult<Vec<FileRecord>> {
        let rows = sqlx::query("SELECT * FROM file WHERE user_id = ? ORDER BY name").bind(user_id).fetch_all(&self.pool).await.map_err(backend)?;
        Ok(rows.iter().map(file_from).collect())
    }

    async fn get_file(&self, user_id: &str, id: &str) -> StoreResult<Option<FileRecord>> {
        let row = sqlx::query("SELECT * FROM file WHERE id = ? AND user_id = ?").bind(id).bind(user_id).fetch_optional(&self.pool).await.map_err(backend)?;
        Ok(row.as_ref().map(file_from))
    }

    async fn rename_file(&self, user_id: &str, id: &str, name: &str) -> StoreResult<FileRecord> {
        let ts = now();
        let n = sqlx::query("UPDATE file SET name = ?, updated_at = ? WHERE id = ? AND user_id = ?").bind(name).bind(&ts).bind(id).bind(user_id).execute(&self.writer).await.map_err(backend)?.rows_affected();
        if n == 0 {
            return Err(StoreError::NotFound("file not found".into()));
        }
        self.get_file(user_id, id).await?.ok_or_else(|| StoreError::NotFound("file not found".into()))
    }

    async fn delete_file(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        Ok(sqlx::query("DELETE FROM file WHERE id = ? AND user_id = ?").bind(id).bind(user_id).execute(&self.writer).await.map_err(backend)?.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const U: &str = "u1";
    const V: &str = "u2";

    async fn store() -> SqliteStore {
        SqliteStore::open(&DatabaseLocation::Memory).await.unwrap()
    }

    #[tokio::test]
    async fn file_databases_use_wal_and_synchronous_normal_on_every_connection() {
        let dir = tempfile::tempdir().unwrap();
        let s = SqliteStore::open(&DatabaseLocation::File(dir.path().join("x.sqlite"))).await.unwrap();
        for pool in [s.pool(), s.writer_pool()] {
            let mut conn = pool.acquire().await.unwrap();
            let mode: String = sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&mut *conn).await.unwrap();
            let sync: i64 = sqlx::query_scalar("PRAGMA synchronous").fetch_one(&mut *conn).await.unwrap();
            assert_eq!((mode.to_ascii_lowercase().as_str(), sync), ("wal", 1), "WAL + synchronous=NORMAL (1)");
        }
        assert_eq!(s.writer_pool().options().get_max_connections(), 1, "one writer connection");
    }

    #[tokio::test]
    async fn concurrent_writes_on_a_file_database_all_land() {
        let dir = tempfile::tempdir().unwrap();
        let s = SqliteStore::open(&DatabaseLocation::File(dir.path().join("x.sqlite"))).await.unwrap();
        let f = s.create_flow(U, NewFlow::named("a")).await.unwrap();
        let mut tasks = vec![];
        for i in 0..40 {
            let (s, flow_id) = (s.clone(), f.id.clone());
            tasks.push(tokio::spawn(async move {
                let m = Message { id: format!("m{i}"), flow_id: Some(flow_id.clone()), run_id: None, session_id: "s".into(), sender: "User".into(), sender_name: "U".into(), text: "x".into(), files: vec![], error: false, edit: false, properties: Map::new(), category: None, content_blocks: vec![], timestamp: format!("2026-01-01T00:00:{:02}Z", i % 60), user_id: Some(U.into()) };
                s.upsert_message(&m).await.unwrap();
                let _ = s.get_flow(U, &flow_id).await.unwrap().unwrap();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let q = MessageQuery { user_id: Some(U.into()), ..MessageQuery::default() };
        assert_eq!(s.list_messages(&q).await.unwrap().len(), 40);
    }

    #[tokio::test]
    async fn migrations_are_idempotent_on_a_file_database() {
        let dir = tempfile::tempdir().unwrap();
        let loc = DatabaseLocation::File(dir.path().join("db/x.sqlite"));
        let s = SqliteStore::open(&loc).await.unwrap();
        let f = s.create_flow(U, NewFlow::named("a")).await.unwrap();
        drop(s);
        let s = SqliteStore::open(&loc).await.unwrap();
        assert_eq!(s.applied_migrations().await.unwrap(), MIGRATIONS.len() as i64);
        assert_eq!(s.get_flow(U, &f.id).await.unwrap().unwrap().name, "a");
    }

    #[tokio::test]
    async fn flow_names_get_suffixes_per_owner_and_endpoints_are_globally_unique() {
        let s = store().await;
        let a = s.create_flow(U, NewFlow::named("Chat")).await.unwrap();
        let b = s.create_flow(U, NewFlow::named("Chat")).await.unwrap();
        assert_eq!(a.name, "Chat");
        assert_eq!(b.name, "Chat (1)");
        assert_eq!(s.create_flow(V, NewFlow::named("Chat")).await.unwrap().name, "Chat", "names are unique per owner");
        assert!(a.folder_id.is_some());
        let mut n = NewFlow::named("E1");
        n.endpoint_name = Some("ep".into());
        s.create_flow(U, n.clone()).await.unwrap();
        n.name = "E2".into();
        assert!(matches!(s.create_flow(V, n).await, Err(StoreError::Conflict(_))));
        for i in 0..2 {
            let mut e = NewFlow::named(&format!("blank{i}"));
            e.endpoint_name = Some(String::new());
            assert!(s.create_flow(U, e).await.unwrap().endpoint_name.is_none());
        }
        let mut bad = NewFlow::named("bad");
        bad.endpoint_name = Some("no spaces".into());
        assert!(matches!(s.create_flow(U, bad).await, Err(StoreError::Invalid(_))));
        assert_eq!(s.find_flow("ep").await.unwrap().unwrap().name, "E1");
    }

    #[tokio::test]
    async fn foreign_ids_behave_like_missing_ones() {
        let s = store().await;
        let f = s.create_flow(U, NewFlow::named("mine")).await.unwrap();
        assert!(s.get_flow(V, &f.id).await.unwrap().is_none());
        assert!(matches!(s.update_flow(V, &f.id, FlowPatch::default()).await, Err(StoreError::NotFound(_))));
        assert!(!s.delete_flow(V, &f.id).await.unwrap());
        let folder = s.default_folder(U, "D").await.unwrap();
        assert!(s.get_folder(V, &folder.id).await.unwrap().is_none());
        assert!(!s.delete_folder(V, &folder.id).await.unwrap());
        let mut n = NewFlow::named("into foreign");
        n.folder_id = Some(folder.id.clone());
        assert!(matches!(s.create_flow(V, n).await, Err(StoreError::Invalid(_))));
        assert_eq!(s.list_flows(&FlowQuery { user_id: Some(V.into()), ..FlowQuery::default() }).await.unwrap().1, 0);
        assert!(s.get_flow(U, &f.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn patch_distinguishes_null_from_absent_and_rotates_version() {
        let s = store().await;
        let mut n = NewFlow::named("p");
        n.description = Some("d".into());
        n.data = Some(serde_json::json!({"nodes": [], "edges": []}));
        let f = s.create_flow(U, n).await.unwrap();
        let p: FlowPatch = serde_json::from_str(r#"{"name":"q"}"#).unwrap();
        let g = s.update_flow(U, &f.id, p).await.unwrap();
        assert_eq!((g.name.as_str(), g.description.as_deref()), ("q", Some("d")));
        assert_eq!(g.version_token, f.version_token);
        let p: FlowPatch = serde_json::from_str(r#"{"description":null,"data":{"nodes":[1],"edges":[]}}"#).unwrap();
        let h = s.update_flow(U, &f.id, p).await.unwrap();
        assert!(h.description.is_none());
        assert_ne!(h.version_token, f.version_token);
    }

    #[tokio::test]
    async fn listing_filters_and_paginates() {
        let s = store().await;
        for i in 0..5 {
            let mut n = NewFlow::named(&format!("flow{i}"));
            n.is_component = Some(i == 0);
            n.mcp_enabled = Some(i % 2 == 0);
            s.create_flow(U, n).await.unwrap();
        }
        let mine = |q: FlowQuery| FlowQuery { user_id: Some(U.into()), ..q };
        let (items, total) = s.list_flows(&mine(FlowQuery { limit: Some(2), offset: 1, ..FlowQuery::default() })).await.unwrap();
        assert_eq!((items.len(), total), (2, 5));
        assert_eq!(items[0].name, "flow1");
        let (c, _) = s.list_flows(&mine(FlowQuery { components_only: true, ..FlowQuery::default() })).await.unwrap();
        assert_eq!(c.len(), 1);
        let (m, t) = s.list_flows(&mine(FlowQuery { mcp_enabled: Some(true), flows_only: true, ..FlowQuery::default() })).await.unwrap();
        assert_eq!((m.len(), t), (2, 2));
        let (q, _) = s.list_flows(&mine(FlowQuery { search: Some("low3".into()), ..FlowQuery::default() })).await.unwrap();
        assert_eq!(q.len(), 1);
        let (pct, _) = s.list_flows(&mine(FlowQuery { search: Some("%".into()), ..FlowQuery::default() })).await.unwrap();
        assert!(pct.is_empty());
    }

    #[tokio::test]
    async fn messages_upsert_by_id_and_filter_per_owner() {
        let s = store().await;
        let mut m = Message {
            id: "m1".into(),
            flow_id: Some("f".into()),
            run_id: None,
            session_id: "s1".into(),
            sender: "User".into(),
            sender_name: "User".into(),
            text: "par".into(),
            files: vec![],
            error: false,
            edit: false,
            properties: Map::new(),
            category: None,
            content_blocks: vec![],
            timestamp: "2026-01-01T00:00:00Z".into(),
            user_id: Some(U.into()),
        };
        s.upsert_message(&m).await.unwrap();
        m.text = "partial then complete".into();
        s.upsert_message(&m).await.unwrap();
        let mut m2 = m.clone();
        m2.id = "m2".into();
        m2.session_id = "s2".into();
        s.upsert_message(&m2).await.unwrap();
        // another owner cannot overwrite a message by reusing its id
        let mut hijack = m.clone();
        hijack.user_id = Some(V.into());
        hijack.text = "hijacked".into();
        s.upsert_message(&hijack).await.unwrap();
        let all = s.list_messages(&MessageQuery { user_id: Some(U.into()), ..MessageQuery::default() }).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].text, "partial then complete");
        let one = s.list_messages(&MessageQuery { user_id: Some(U.into()), session_id: Some("s2".into()), ..MessageQuery::default() }).await.unwrap();
        assert_eq!(one[0].id, "m2");
        assert_eq!(s.list_sessions(U, None).await.unwrap(), vec!["s1", "s2"]);
        assert!(s.list_sessions(V, None).await.unwrap().is_empty());
        assert_eq!(s.delete_session(V, "s1").await.unwrap(), 0);
        assert_eq!(s.rename_session(U, "s1", "s3").await.unwrap(), 1);
        assert_eq!(s.delete_session(U, "s3").await.unwrap(), 1);
        assert_eq!(s.delete_messages(V, &["m2".into()]).await.unwrap(), 0);
        assert_eq!(s.delete_messages(U, &["m2".into(), "nope".into()]).await.unwrap(), 1);
    }

    fn key(id: &str, hash: &str, user: &str) -> ApiKeyRecord {
        ApiKeyRecord { id: id.into(), name: "n".into(), key_hash: hash.into(), api_key: "sk-...abcd".into(), created_at: now(), last_used_at: None, total_uses: 0, is_active: true, user_id: user.into(), expires_at: None }
    }

    #[tokio::test]
    async fn api_keys_authenticate_by_hash_count_uses_and_expire() {
        let s = store().await;
        s.create_api_key(key("k1", "h", U)).await.unwrap();
        assert!(s.authenticate_api_key("nope").await.unwrap().is_none());
        let rec = s.authenticate_api_key("h").await.unwrap().unwrap();
        assert_eq!((rec.total_uses, rec.user_id.as_str()), (1, U));
        assert_eq!(s.list_api_keys(U).await.unwrap()[0].total_uses, 1);
        assert!(s.list_api_keys(V).await.unwrap().is_empty());
        assert!(!s.delete_api_key(V, "k1").await.unwrap());
        assert!(s.delete_api_key(U, "k1").await.unwrap());
        assert!(s.authenticate_api_key("h").await.unwrap().is_none());
        let mut expired = key("k2", "h2", U);
        expired.expires_at = Some("2000-01-01T00:00:00.000Z".into());
        s.create_api_key(expired).await.unwrap();
        assert!(s.authenticate_api_key("h2").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn vertex_builds_are_pruned_per_vertex() {
        let s = store().await;
        for i in 0..55 {
            s.add_vertex_build(VertexBuildRow { build_id: format!("b{i}"), flow_id: "f".into(), id: "v".into(), job_id: None, timestamp: format!("2026-01-01T00:00:{i:02}Z"), valid: true, params: None, data: None, artifacts: None }).await.unwrap();
        }
        let rows = s.list_vertex_builds("f").await.unwrap();
        assert_eq!(rows.len(), 50);
        assert_eq!(rows[0].build_id, "b5");
        assert_eq!(s.delete_vertex_builds("f").await.unwrap(), 50);
    }

    #[tokio::test]
    async fn telemetry_batches_insert_in_order_and_retention_prunes_per_flow_vertex_and_globally() {
        use crate::telemetry::{RetentionLimits, TelemetryRow};
        let s = store().await;
        let vb = |i: usize, flow: &str, v: &str| TelemetryRow::VertexBuild(VertexBuildRow { build_id: format!("{flow}-{v}-{i}"), flow_id: flow.into(), id: v.into(), job_id: None, timestamp: format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60), valid: true, params: Some("p".into()), data: Some(serde_json::json!({"i": i})), artifacts: None });
        let txr = |i: usize, flow: &str| TelemetryRow::Transaction(TransactionRow { id: format!("{flow}-t{i}"), timestamp: format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60), vertex_id: "v".into(), target_id: None, inputs: None, outputs: Some(serde_json::json!({"i": i})), status: "success".into(), error: None, flow_id: flow.into(), session_id: None });
        let mut rows = vec![];
        for i in 0..70 {
            rows.push(vb(i, "f", "a"));
            rows.push(txr(i, "f"));
        }
        for i in 0..5 {
            rows.push(vb(i, "f", "b"));
            rows.push(vb(i, "g", "a"));
        }
        let trace = TraceRow { id: "tr".into(), flow_id: "f".into(), session_id: "s".into(), name: "n".into(), status: "unset".into(), start_time: "2026-01-01T00:00:00Z".into(), end_time: None, total_latency_ms: 0, total_tokens: 0, user_id: U.into(), input: None, output: None };
        rows.push(TelemetryRow::Trace(trace.clone()));
        rows.push(TelemetryRow::Span(SpanRow { id: "sp".into(), trace_id: "tr".into(), parent_span_id: None, name: "x".into(), span_type: "chain".into(), status: "ok".into(), start_time: "2026-01-01T00:00:01Z".into(), end_time: None, latency_ms: 1, inputs: None, outputs: None, error: None, span_kind: "internal".into(), attributes: serde_json::json!({}) }));
        rows.push(TelemetryRow::Trace(TraceRow { status: "ok".into(), total_latency_ms: 7, ..trace }));
        s.write_telemetry(&rows).await.unwrap();
        assert_eq!(s.list_vertex_builds("f").await.unwrap().len(), 75, "batch inserts are not pruned per insert");
        assert_eq!(s.list_transactions("f", 0, 1000).await.unwrap().1, 70);
        let t = s.get_trace(U, "tr").await.unwrap().unwrap();
        assert_eq!((t.status.as_str(), t.total_latency_ms), ("ok", 7), "trace upserts apply in order");
        assert_eq!(s.list_spans("tr").await.unwrap().len(), 1);
        let limits = RetentionLimits { max_transactions: 30, max_vertex_builds: 52, max_vertex_builds_per_vertex: 50 };
        s.prune_telemetry(&["f".into()], &["f".into(), "g".into()], &limits).await.unwrap();
        let (txs, total) = s.list_transactions("f", 0, 1000).await.unwrap();
        assert_eq!((total, txs.last().unwrap().id.as_str()), (30, "f-t40"), "newest 30 transactions of the flow");
        let f_builds = s.list_vertex_builds("f").await.unwrap();
        let g_builds = s.list_vertex_builds("g").await.unwrap();
        assert_eq!(f_builds.len() + g_builds.len(), 52, "global cap after the per-vertex cap (50 + 5 + 5 -> 52)");
        assert_eq!(f_builds.iter().filter(|b| b.id == "a").count(), 50);
        assert_eq!(f_builds.iter().find(|b| b.id == "a").unwrap().build_id, "f-a-20", "oldest builds of the vertex went first");
    }

    #[tokio::test]
    async fn folders_default_per_owner_and_cascade() {
        let s = store().await;
        let d = s.default_folder(U, "Starter Project").await.unwrap();
        assert!(d.is_personal);
        assert_eq!(s.default_folder(U, "Other").await.unwrap().id, d.id);
        assert_ne!(s.default_folder(V, "Starter Project").await.unwrap().id, d.id, "each owner has a default project");
        let p = s.create_folder(U, NewFolder { name: "P".into(), ..NewFolder::default() }, false).await.unwrap();
        assert!(matches!(s.create_folder(U, NewFolder { name: "P".into(), ..NewFolder::default() }, false).await, Err(StoreError::Conflict(_))));
        assert!(s.create_folder(V, NewFolder { name: "P".into(), ..NewFolder::default() }, false).await.is_ok());
        let mut n = NewFlow::named("in-p");
        n.folder_id = Some(p.id.clone());
        let f = s.create_flow(U, n).await.unwrap();
        assert!(s.delete_folder(U, &p.id).await.unwrap());
        assert!(s.get_flow(U, &f.id).await.unwrap().is_none());
        let mut n = NewFlow::named("orphan");
        n.folder_id = Some("missing".into());
        assert!(matches!(s.create_flow(U, n).await, Err(StoreError::Invalid(_))));
    }

    fn user(id: &str, name: &str, su: bool) -> User {
        User {
            id: id.into(),
            username: name.into(),
            password: "$2b$04$x".into(),
            session_version: "v1".into(),
            profile_image: None,
            is_active: true,
            is_superuser: su,
            create_at: now(),
            updated_at: now(),
            last_login_at: None,
            optins: None,
        }
    }

    #[tokio::test]
    async fn users_crud_search_and_cascading_delete() {
        let s = store().await;
        s.create_user(user(U, "alice", true)).await.unwrap();
        s.create_user(user(V, "bob", false)).await.unwrap();
        assert!(matches!(s.create_user(user("u3", "alice", false)).await, Err(StoreError::Conflict(m)) if m == "This username is unavailable."));
        let (page, total) = s.list_users(0, 10, Some("bo")).await.unwrap();
        assert_eq!((page.len(), total, page[0].username.as_str()), (1, 1, "bob"));
        assert_eq!(s.first_superuser().await.unwrap().unwrap().id, U);
        let mut b = s.get_user_by_username("bob").await.unwrap().unwrap();
        b.is_active = false;
        s.update_user(&b).await.unwrap();
        assert!(!s.get_user(V).await.unwrap().unwrap().is_active);
        s.create_flow(V, NewFlow::named("bobs")).await.unwrap();
        s.create_api_key(key("kb", "hb", V)).await.unwrap();
        assert!(s.delete_user(V).await.unwrap());
        assert!(s.get_user(V).await.unwrap().is_none());
        assert_eq!(s.list_flows(&FlowQuery { user_id: Some(V.into()), ..FlowQuery::default() }).await.unwrap().1, 0);
        assert!(s.authenticate_api_key("hb").await.unwrap().is_none());
        assert!(s.list_folders(V).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn refresh_sessions_rotate_once_and_revoke() {
        let s = store().await;
        let exp = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        s.create_refresh_session(RefreshSession { session_digest: "d".into(), user_id: U.into(), jti_digest: "j1".into(), expires_at: exp.clone(), revoked: false }).await.unwrap();
        assert!(s.rotate_refresh_session("d", "j1", "j2", &exp).await.unwrap());
        assert!(!s.rotate_refresh_session("d", "j1", "j3", &exp).await.unwrap(), "an old jti cannot rotate again");
        s.revoke_user_sessions(U).await.unwrap();
        assert!(s.get_refresh_session("d").await.unwrap().unwrap().revoked);
        assert!(!s.rotate_refresh_session("d", "j2", "j4", &exp).await.unwrap());
    }

    #[tokio::test]
    async fn backfill_assigns_legacy_rows_once() {
        let dir = tempfile::tempdir().unwrap();
        let loc = DatabaseLocation::File(dir.path().join("old.db"));
        let old = SqliteStore::open_to_version(&loc, 1).await.unwrap();
        sqlx::query("INSERT INTO folder (id, name, is_personal, created_at) VALUES ('fo', 'Starter Project', 1, '2026-01-01T00:00:00Z')").execute(old.pool()).await.unwrap();
        sqlx::query("INSERT INTO flow (id, name, updated_at, user_id, folder_id, version_token) VALUES ('fl', 'Old flow', '2026-01-01T00:00:00Z', ?, 'fo', 't')").bind(LOCAL_USER_ID).execute(old.pool()).await.unwrap();
        sqlx::query("INSERT INTO variable (id, name, type, value, created_at, updated_at) VALUES ('va', 'K', 'Generic', 'x', 'a', 'a')").execute(old.pool()).await.unwrap();
        old.close().await;
        let s = SqliteStore::open(&loc).await.unwrap();
        assert_eq!(s.applied_migrations().await.unwrap(), MIGRATIONS.len() as i64);
        assert_eq!(s.backfill_owner(U).await.unwrap(), 3);
        assert_eq!(s.backfill_owner(U).await.unwrap(), 0, "idempotent");
        assert_eq!(s.get_flow(U, "fl").await.unwrap().unwrap().folder_id.as_deref(), Some("fo"));
        assert_eq!(s.default_folder(U, "x").await.unwrap().id, "fo", "the legacy default project stays the default");
        assert_eq!(s.list_variables(U).await.unwrap()[0].name, "K");
    }
}
