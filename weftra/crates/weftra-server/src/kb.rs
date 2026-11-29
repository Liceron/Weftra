//! Knowledge bases and memory bases (spec 10, 2.16 / 2.17) over `nexura-knowledge`.
//!
//! Each `knowledge_base` row is one `nexura_knowledge::KnowledgeBase` (collection = the base name,
//! workspace = `kb_workspace(owner)`, the pair the `Knowledge` components search). Source documents are
//! stored in `kb_document` and embeddings are cached in `kb_embedding` (keyed by the SHA-256 of the
//! chunk text), so the in-memory index is rebuilt from the database the first time a process opens a
//! base, without calling the embedding provider again. Ingestion runs as `job` rows of type
//! `ingestion` (`job.flow_id` = the knowledge base id).
//!
//! A memory base owns a knowledge base (`memory_<id>`) that receives its flow's chat messages: every
//! finished workflow run of a session counts toward `threshold`; when reached (with `auto_capture`),
//! the session's messages after the cursor are ingested (Langflow counts workflow runs, not messages).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use dashmap::DashMap;
use nexura_core::{EmbedPurpose, EmbeddingModel, EmbeddingResult, ExecutionContext};
use weftra_components::options::{kb_workspace, KbColumnConfig, KbIngestReport, KbInfo, KnowledgeRegistry, MemoryBaseInfo, MemoryBaseRegistry};
use weftra_core::value::Data;
use weftra_core::ComponentError;
use nexura_knowledge::{IngestRequest, KnowledgeBase, RecursiveCharacterChunker, SearchRequest};
use serde_json::{json, Map, Value};
use sha2::Digest;
use tokio_util::sync::CancellationToken;

use crate::host::ServerHost;
use crate::model::{JobRow, KbDocumentRow, KnowledgeBaseRow, MemoryBaseRow, MemorySessionRow, MessageQuery};
use crate::state::AppState;

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn text_hash(t: &str) -> String {
    format!("{:x}", sha2::Sha256::digest(t.as_bytes()))
}

/// `^[A-Za-z0-9_-]{1,64}$`.
pub(crate) fn valid_kb_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Open knowledge bases and running ingestions of this process.
#[derive(Default)]
pub struct KbCache {
    open: DashMap<String, Arc<KnowledgeBase>>,
    opening: tokio::sync::Mutex<()>,
    running: DashMap<String, CancellationToken>,
}

/// Embeddings through the provider, cached per knowledge base in `kb_embedding` (documents only).
struct CachedEmbedder {
    inner: Arc<dyn EmbeddingModel>,
    store: Arc<dyn crate::store::FlowStore>,
    kb_id: String,
}

#[async_trait]
impl EmbeddingModel for CachedEmbedder {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }
    fn dimensions(&self) -> Option<usize> {
        self.inner.dimensions()
    }
    async fn embed(&self, texts: &[String], purpose: EmbedPurpose, ctx: &ExecutionContext) -> nexura_core::Result<EmbeddingResult> {
        if purpose == EmbedPurpose::Query {
            return self.inner.embed(texts, purpose, ctx).await;
        }
        let hashes: Vec<String> = texts.iter().map(|t| text_hash(t)).collect();
        let cached: HashMap<String, Vec<f32>> = self.store.get_kb_embeddings(&self.kb_id, &hashes).await.unwrap_or_default().into_iter().collect();
        let missing: Vec<usize> = (0..texts.len()).filter(|i| !cached.contains_key(&hashes[*i])).collect();
        let mut fresh: HashMap<usize, Vec<f32>> = HashMap::new();
        let mut usage = None;
        if !missing.is_empty() {
            let batch: Vec<String> = missing.iter().map(|i| texts[*i].clone()).collect();
            let r = self.inner.embed(&batch, purpose, ctx).await?;
            usage = r.usage;
            let mut rows = vec![];
            for (i, v) in missing.iter().zip(r.vectors) {
                rows.push((hashes[*i].clone(), v.clone()));
                fresh.insert(*i, v);
            }
            if let Err(e) = self.store.put_kb_embeddings(&self.kb_id, &rows).await {
                tracing::warn!("could not cache embeddings: {e}");
            }
        }
        let vectors = (0..texts.len()).map(|i| fresh.remove(&i).or_else(|| cached.get(&hashes[i]).cloned()).unwrap_or_default()).collect();
        Ok(EmbeddingResult { vectors, usage, model: Some(self.inner.model_id().to_owned()) })
    }
}

/// The embedding model of a base: the server's model override (`--fake-models`) or the provider client
/// with the owner's API-key variable.
pub(crate) async fn embedder(st: &AppState, user_id: &str, provider: &str, model: &str) -> Result<Arc<dyn EmbeddingModel>, String> {
    let opts = weftra_components::BuiltinOptions::new().with_transport(st.http());
    if let Some(ov) = st.config.model_override.as_deref().filter(|o| !o.is_empty()) {
        let m = if model.trim().is_empty() { "fake-embedding" } else { model.trim() };
        return opts.models.init_embedding_model(&format!("{ov}:{m}"), &nexura_llm::ProviderOptions::new()).map_err(|e| e.to_string());
    }
    let p = weftra_components::Provider::parse(provider).ok_or_else(|| format!("unknown embedding provider '{provider}'"))?;
    let api_key = match crate::routes::models::api_key_variable(provider) {
        Some(var) => crate::state::DbVariables::new(st.store.clone(), st.crypto.clone(), Some(user_id.to_owned()), st.config.env_variable_fallback).lookup_value(var).await,
        None => None,
    };
    let cfg = weftra_components::models::ModelConfig { model: model.to_owned(), api_key, ..Default::default() };
    weftra_components::models::build_embeddings(p, &cfg, &opts).map_err(|e| e.to_string())
}

/// Open (or rebuild) the index of a base.
pub(crate) async fn open(st: &AppState, row: &KnowledgeBaseRow) -> Result<Arc<KnowledgeBase>, String> {
    if let Some(kb) = st.kb.open.get(&row.id) {
        return Ok(kb.clone());
    }
    let _guard = st.kb.opening.lock().await;
    if let Some(kb) = st.kb.open.get(&row.id) {
        return Ok(kb.clone());
    }
    let inner = embedder(st, &row.user_id, &row.embedding_provider, &row.embedding_model).await?;
    let emb = Arc::new(CachedEmbedder { inner, store: st.store.clone(), kb_id: row.id.clone() });
    let size = (row.chunk_size.max(1)) as usize;
    let overlap = (row.chunk_overlap.max(0) as usize).min(size.saturating_sub(1));
    let chunker = RecursiveCharacterChunker::new(size, overlap).map_err(|e| e.to_string())?;
    let kb = KnowledgeBase::new(Arc::new(nexura_vectorstores::InMemoryVectorStore::new()), emb, Arc::new(nexura_knowledge::InMemoryFullTextIndex::new())).with_chunker(Arc::new(chunker));
    let ws = kb_workspace(Some(&row.user_id));
    kb.create_collection(&ws, &row.name, &row.name, None).map_err(|e| e.to_string())?;
    let exec = ExecutionContext::new();
    for d in st.store.list_kb_documents(&row.id).await.map_err(|e| e.to_string())? {
        let meta = d.metadata.as_object().cloned().unwrap_or_default();
        kb.ingest(IngestRequest::new(ws.clone(), &row.name, d.title.clone(), d.text.clone()).with_metadata(meta), &exec).await.map_err(|e| format!("could not rebuild '{}': {e}", row.name))?;
    }
    let kb = Arc::new(kb);
    st.kb.open.insert(row.id.clone(), kb.clone());
    Ok(kb)
}

/// Drop the open index of a base (deleted or re-embedded).
pub(crate) fn forget(st: &AppState, kb_id: &str) {
    st.kb.open.remove(kb_id);
}

/// Ingest one text document and store it as a source document.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ingest_text(st: &AppState, row: &KnowledgeBaseRow, kb: &KnowledgeBase, title: &str, text: &str, metadata: Map<String, Value>, source_type: &str, job_id: Option<&str>) -> Result<nexura_knowledge::IngestOutcome, String> {
    let ws = kb_workspace(Some(&row.user_id));
    let out = kb.ingest(IngestRequest::new(ws, &row.name, title, text).with_metadata(metadata.clone()), &ExecutionContext::new()).await.map_err(|e| e.to_string())?;
    if !out.deduplicated {
        store_document(st, row, title, &out.document.text, Value::Object(metadata), source_type, job_id).await?;
    }
    Ok(out)
}

async fn store_document(st: &AppState, row: &KnowledgeBaseRow, title: &str, text: &str, metadata: Value, source_type: &str, job_id: Option<&str>) -> Result<(), String> {
    let d = KbDocumentRow { id: uuid::Uuid::new_v4().to_string(), kb_id: row.id.clone(), title: title.to_owned(), text: text.to_owned(), metadata, source_type: source_type.to_owned(), job_id: job_id.map(str::to_owned), created_at: now() };
    st.store.put_kb_document(&d).await.map_err(|e| e.to_string())
}

/// Recompute the stats columns from the open index.
pub(crate) async fn refresh_stats(st: &AppState, row: &mut KnowledgeBaseRow, kb: &KnowledgeBase, source_type: Option<&str>) {
    let docs = kb.list_documents(&kb_workspace(Some(&row.user_id)), &row.name);
    row.chunks = docs.iter().map(|d| d.chunk_count as i64).sum();
    row.words = docs.iter().map(|d| d.text.split_whitespace().count() as i64).sum();
    row.characters = docs.iter().map(|d| d.text.chars().count() as i64).sum();
    row.size_bytes = docs.iter().map(|d| d.byte_size as i64).sum();
    if let Some(s) = source_type {
        if !row.source_types.iter().any(|x| x == s) {
            row.source_types.push(s.to_owned());
        }
    }
    if let Err(e) = st.store.update_kb(row).await {
        tracing::warn!("could not update knowledge base stats: {e}");
    }
}

/// `KnowledgeBaseInfo`.
pub(crate) fn kb_info(row: &KnowledgeBaseRow) -> Value {
    let avg = if row.chunks > 0 { row.characters as f64 / row.chunks as f64 } else { 0.0 };
    json!({
        "id": row.id, "dir_name": row.name, "name": row.name, "embedding_provider": row.embedding_provider, "embedding_model": row.embedding_model,
        "size": row.size_bytes, "words": row.words, "characters": row.characters, "chunks": row.chunks, "avg_chunk_size": avg,
        "chunk_size": row.chunk_size, "chunk_overlap": row.chunk_overlap, "separator": row.separator, "status": row.status,
        "failure_reason": row.failure_reason, "last_job_id": row.last_job_id, "source_types": row.source_types, "column_config": row.column_config,
        "backend_type": row.backend_type, "backend_config": {},
    })
}

/// Create an `ingestion` job row for a base (in progress).
pub(crate) async fn start_job(st: &AppState, row: &KnowledgeBaseRow, metadata: Value) -> Result<(String, CancellationToken), String> {
    let id = uuid::Uuid::new_v4().to_string();
    let job = JobRow {
        job_id: id.clone(),
        flow_id: row.id.clone(),
        user_id: row.user_id.clone(),
        status: "in_progress".into(),
        kind: "ingestion".into(),
        created_timestamp: now(),
        finished_timestamp: None,
        dedupe_key: None,
        job_metadata: Some(metadata),
        result: None,
        error: None,
        checkpoint: None,
        resume_state: None,
    };
    st.store.create_job(&job).await.map_err(|e| e.to_string())?;
    let cancel = CancellationToken::new();
    st.kb.running.insert(row.id.clone(), cancel.clone());
    Ok((id, cancel))
}

/// Finish an ingestion job and the base's status.
pub(crate) async fn finish_job(st: &AppState, row: &mut KnowledgeBaseRow, job_id: &str, status: &str, result: Value, error: Option<String>) {
    st.kb.running.remove(&row.id);
    let err = error.as_ref().map(|m| json!({"type": "ingestion_failed", "message": m}));
    if let Err(e) = st.store.update_job(job_id, status, Some(&now()), Some(&result), err.as_ref()).await {
        tracing::warn!("could not finish ingestion job {job_id}: {e}");
    }
    row.status = if status == "failed" { "failed".into() } else { "ready".into() };
    row.failure_reason = error;
    row.last_job_id = Some(job_id.to_owned());
    if let Err(e) = st.store.update_kb(row).await {
        tracing::warn!("could not update knowledge base: {e}");
    }
}

/// Cancel the running ingestion of a base; false when none runs.
pub(crate) fn cancel(st: &AppState, kb_id: &str) -> bool {
    match st.kb.running.get(kb_id) {
        Some(t) => {
            t.cancel();
            true
        }
        None => false,
    }
}

/// Uploaded files `(name, bytes)` parsed and ingested in the background.
pub(crate) fn spawn_file_ingestion(st: &AppState, mut row: KnowledgeBaseRow, kb: Arc<KnowledgeBase>, job_id: String, cancel: CancellationToken, files: Vec<(String, Vec<u8>)>, user_metadata: Map<String, Value>) {
    let st = st.clone();
    tokio::spawn(async move {
        let ws = kb_workspace(Some(&row.user_id));
        let exec = ExecutionContext::new();
        let mut items = vec![];
        let (mut ok, mut failed, mut chunks, mut bytes) = (0, 0, 0usize, 0usize);
        let mut cancelled = false;
        for (name, data) in &files {
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            bytes += data.len();
            match kb.ingest_bytes(&ws, &row.name, name, data, &exec).await {
                Ok(outs) => {
                    let mut created = 0;
                    for o in &outs {
                        if o.deduplicated {
                            continue;
                        }
                        created += o.document.chunk_count;
                        let mut meta = o.document.metadata.clone();
                        meta.extend(user_metadata.clone());
                        meta.insert("file_name".into(), json!(name));
                        if let Err(e) = store_document(&st, &row, &o.document.title, &o.document.text, Value::Object(meta), "file_upload", Some(&job_id)).await {
                            tracing::warn!("could not store a knowledge base document: {e}");
                        }
                    }
                    ok += 1;
                    chunks += created;
                    items.push(json!({"item_id": name, "display_name": name, "status": "completed", "chunks_created": created, "error_message": null}));
                }
                Err(e) => {
                    failed += 1;
                    items.push(json!({"item_id": name, "display_name": name, "status": "failed", "chunks_created": 0, "error_message": e.to_string()}));
                }
            }
        }
        refresh_stats(&st, &mut row, &kb, Some("file_upload")).await;
        let status = if cancelled { "cancelled" } else if ok == 0 && failed > 0 { "failed" } else { "completed" };
        let result = json!({"items": items, "total_items": files.len(), "succeeded": ok, "failed": failed, "skipped": 0, "total_bytes": bytes, "chunks_created": chunks});
        let error = (status == "failed").then(|| "every file failed to ingest".to_owned());
        finish_job(&st, &mut row, &job_id, status, result, error).await;
    });
}

/// `IngestionRunInfo` / `IngestionRunDetail` of a job row.
pub(crate) fn run_info(row: &JobRow, kb_name: &str, detail: bool) -> Value {
    let m = row.job_metadata.clone().unwrap_or(Value::Null);
    let r = row.result.clone().unwrap_or(Value::Null);
    let mut v = json!({
        "id": row.job_id, "kb_name": kb_name, "kb_id": row.flow_id, "job_id": row.job_id,
        "source_type": m.get("source_type").cloned().unwrap_or(json!("file_upload")), "source_name": m.get("source_name").cloned().unwrap_or(Value::Null),
        "status": row.status, "error_message": row.error.as_ref().and_then(|e| e.get("message")).cloned().unwrap_or(Value::Null),
        "total_items": r.get("total_items").or_else(|| m.get("total_items")).cloned().unwrap_or(json!(0)),
        "succeeded": r.get("succeeded").cloned().unwrap_or(json!(0)), "failed": r.get("failed").cloned().unwrap_or(json!(0)),
        "skipped": r.get("skipped").cloned().unwrap_or(json!(0)), "total_bytes": r.get("total_bytes").cloned().unwrap_or(json!(0)),
        "chunks_created": r.get("chunks_created").cloned().unwrap_or(json!(0)), "started_at": row.created_timestamp, "finished_at": row.finished_timestamp,
        "user_metadata": m.get("user_metadata").cloned().unwrap_or(json!({})),
    });
    if detail {
        v["source_config"] = m.get("source_config").cloned().unwrap_or(json!({}));
        v["items"] = r.get("items").cloned().unwrap_or(json!([]));
    }
    v
}

// ---- memory bases --------------------------------------------------------------------------------

/// The base row backing a memory base.
pub(crate) async fn memory_kb(st: &AppState, mb: &MemoryBaseRow) -> Result<KnowledgeBaseRow, String> {
    st.store.get_kb(&mb.user_id, &mb.kb_name).await.map_err(|e| e.to_string())?.ok_or_else(|| format!("the knowledge base of memory base '{}' is missing", mb.name))
}

fn session_row(mb: &MemoryBaseRow, sessions: &[MemorySessionRow], session_id: &str) -> MemorySessionRow {
    sessions.iter().find(|s| s.session_id == session_id).cloned().unwrap_or_else(|| MemorySessionRow {
        id: uuid::Uuid::new_v4().to_string(),
        memory_base_id: mb.id.clone(),
        session_id: session_id.to_owned(),
        cursor_id: None,
        total_processed: 0,
        last_sync_at: None,
        purge_pending: false,
        pending_count: 0,
    })
}

/// Ingest the session's messages after the cursor as an `ingestion` job; returns `(job id, messages)`.
pub(crate) async fn capture(st: &AppState, mb: &MemoryBaseRow, session_id: &str) -> Result<(String, usize), String> {
    let mut kb_row = memory_kb(st, mb).await?;
    let kb = open(st, &kb_row).await?;
    let sessions = st.store.list_memory_sessions(&mb.id).await.map_err(|e| e.to_string())?;
    let mut s = session_row(mb, &sessions, session_id);
    let (job_id, _cancel) = start_job(st, &kb_row, json!({"source_type": "memory", "source_name": mb.name, "memory_base_id": mb.id, "session_id": session_id})).await?;
    let q = MessageQuery { user_id: Some(mb.user_id.clone()), flow_id: Some(mb.flow_id.clone()), session_id: Some(session_id.to_owned()), order_by: Some("timestamp".into()), ..MessageQuery::default() };
    let msgs = st.store.list_messages(&q).await.map_err(|e| e.to_string())?;
    let mut n = 0;
    let mut cursor = s.cursor_id.clone();
    let mut chunks = 0;
    for m in msgs.iter().filter(|m| s.cursor_id.as_deref().is_none_or(|c| m.timestamp.as_str() > c)) {
        cursor = Some(m.timestamp.clone());
        if m.text.trim().is_empty() || m.category.as_deref() == Some("human_input") {
            continue;
        }
        let mut meta = Map::new();
        for (k, v) in [("session_id", json!(m.session_id)), ("sender", json!(m.sender)), ("sender_name", json!(m.sender_name)), ("timestamp", json!(m.timestamp)), ("message_id", json!(m.id))] {
            meta.insert(k.into(), v);
        }
        let text = format!("{}: {}", m.sender_name, m.text);
        match ingest_text(st, &kb_row, &kb, &m.id, &text, meta, "memory", Some(&job_id)).await {
            Ok(o) => {
                n += 1;
                chunks += o.document.chunk_count;
            }
            Err(e) => tracing::warn!("could not capture a message into memory base '{}': {e}", mb.name),
        }
    }
    s.cursor_id = cursor;
    s.total_processed += n as i64;
    s.last_sync_at = Some(now());
    s.pending_count = 0;
    st.store.put_memory_session(&s).await.map_err(|e| e.to_string())?;
    refresh_stats(st, &mut kb_row, &kb, Some("memory")).await;
    finish_job(st, &mut kb_row, &job_id, "completed", json!({"total_items": n, "succeeded": n, "failed": 0, "skipped": 0, "total_bytes": 0, "chunks_created": chunks}), None).await;
    Ok((job_id, n))
}

/// After a finished workflow run: count it for every auto-capturing memory base of the flow and
/// capture the session once its threshold is reached.
pub(crate) async fn after_run(st: &AppState, user_id: &str, flow_id: &str, session_id: &str) {
    let Ok(bases) = st.store.list_memory_bases(user_id, Some(flow_id)).await else { return };
    for mb in bases.into_iter().filter(|m| m.auto_capture) {
        let Ok(sessions) = st.store.list_memory_sessions(&mb.id).await else { continue };
        let mut s = session_row(&mb, &sessions, session_id);
        s.pending_count += 1;
        if let Err(e) = st.store.put_memory_session(&s).await {
            tracing::warn!("could not count a run for memory base '{}': {e}", mb.name);
            continue;
        }
        if s.pending_count >= mb.threshold.max(1) {
            if let Err(e) = capture(st, &mb, session_id).await {
                tracing::warn!("memory capture failed for '{}': {e}", mb.name);
            }
        }
    }
}

// ---- host traits ---------------------------------------------------------------------------------

fn cerr(e: impl std::fmt::Display) -> ComponentError {
    ComponentError::build(e.to_string())
}

#[async_trait]
impl KnowledgeRegistry for ServerHost {
    async fn list(&self, user: Option<&str>) -> Result<Vec<KbInfo>, ComponentError> {
        let st = self.state()?;
        let Some(uid) = self.user(&st, user).await else { return Ok(vec![]) };
        Ok(st.store.list_kbs(&uid).await.map_err(cerr)?.into_iter().map(|r| KbInfo { name: r.name, embedding_model: Some(r.embedding_model), embedding_provider: Some(r.embedding_provider), chunks: r.chunks.max(0) as usize }).collect())
    }
    async fn get(&self, user: Option<&str>, name: &str) -> Result<Arc<KnowledgeBase>, ComponentError> {
        let st = self.state()?;
        let uid = self.user(&st, user).await.ok_or_else(|| cerr(format!("knowledge base '{name}' was not found")))?;
        let row = st.store.get_kb(&uid, name).await.map_err(cerr)?.ok_or_else(|| cerr(format!("knowledge base '{name}' was not found")))?;
        open(&st, &row).await.map_err(cerr)
    }
    async fn ingest(&self, user: Option<&str>, name: &str, rows: Vec<Data>, column_config: Vec<KbColumnConfig>, _chunk_size: usize, allow_duplicates: bool) -> Result<KbIngestReport, ComponentError> {
        let st = self.state()?;
        let uid = self.user(&st, user).await.ok_or_else(|| cerr(format!("knowledge base '{name}' was not found")))?;
        let mut row = st.store.get_kb(&uid, name).await.map_err(cerr)?.ok_or_else(|| cerr(format!("knowledge base '{name}' was not found")))?;
        let kb = open(&st, &row).await.map_err(cerr)?;
        let text_cols: Vec<&str> = column_config.iter().filter(|c| c.vectorize).map(|c| c.column_name.as_str()).collect();
        let id_cols: Vec<&str> = column_config.iter().filter(|c| c.identifier).map(|c| c.column_name.as_str()).collect();
        let mut report = KbIngestReport { knowledge_base: name.to_owned(), rows: rows.len(), ..KbIngestReport::default() };
        let cell = |v: &Value| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        for (i, r) in rows.iter().enumerate() {
            let text = if text_cols.is_empty() { r.get_text() } else { text_cols.iter().filter_map(|c| r.data.get(*c)).map(cell).collect::<Vec<_>>().join("\n") };
            if text.trim().is_empty() {
                continue;
            }
            let id = if id_cols.is_empty() { text_hash(&text) } else { id_cols.iter().filter_map(|c| r.data.get(*c)).map(cell).collect::<Vec<_>>().join("|") };
            let title = if allow_duplicates { format!("{id}#{i}") } else { id };
            let mut meta = r.data.clone();
            meta.remove(&r.text_key);
            let out = ingest_text(&st, &row, &kb, &title, &text, meta, "flow", None).await.map_err(cerr)?;
            if out.deduplicated {
                report.skipped_duplicates += 1;
            } else {
                report.chunks += out.document.chunk_count;
            }
        }
        refresh_stats(&st, &mut row, &kb, Some("flow")).await;
        Ok(report)
    }
}

#[async_trait]
impl MemoryBaseRegistry for ServerHost {
    async fn list(&self, user: Option<&str>, flow_id: Option<&str>) -> Result<Vec<MemoryBaseInfo>, ComponentError> {
        let st = self.state()?;
        let Some(uid) = self.user(&st, user).await else { return Ok(vec![]) };
        Ok(st.store.list_memory_bases(&uid, flow_id).await.map_err(cerr)?.into_iter().map(|m| MemoryBaseInfo { id: m.id, name: m.name, flow_id: Some(m.flow_id) }).collect())
    }
    async fn search(&self, user: Option<&str>, id: &str, query: &str, top_k: usize, session_id: Option<&str>) -> Result<Vec<Data>, ComponentError> {
        let st = self.state()?;
        let uid = self.user(&st, user).await.ok_or_else(|| cerr(format!("memory base '{id}' was not found")))?;
        let mb = match st.store.get_memory_base(&uid, id).await.map_err(cerr)? {
            Some(m) => m,
            // the component may store the name instead of the id
            None => st.store.list_memory_bases(&uid, None).await.map_err(cerr)?.into_iter().find(|m| m.name == id).ok_or_else(|| cerr(format!("memory base '{id}' was not found")))?,
        };
        let kb_row = memory_kb(&st, &mb).await.map_err(cerr)?;
        let kb = open(&st, &kb_row).await.map_err(cerr)?;
        let k = top_k.max(1);
        let fetch = if session_id.is_some() { k * 4 } else { k };
        let req = SearchRequest::new(kb_workspace(Some(&uid)), &kb_row.name, query).with_top_k(fetch);
        let hits = kb.search(&req, &ExecutionContext::new()).await.map_err(cerr)?;
        let mut out = vec![];
        for h in hits {
            let meta = h.metadata.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default();
            if session_id.is_some_and(|s| meta.get("session_id").and_then(Value::as_str) != Some(s)) {
                continue;
            }
            let mut m = meta;
            m.insert("text".into(), json!(h.text));
            m.insert("score".into(), json!(h.score));
            out.push(Data::from_map(m));
            if out.len() >= k {
                break;
            }
        }
        Ok(out)
    }
}
