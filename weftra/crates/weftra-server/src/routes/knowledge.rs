//! `/api/v1/knowledge_bases` (core subset of Langflow's `knowledge_bases.py`) and `/api/v1/memories`
//! (`memories.py`). Every route is scoped to the caller: a foreign base answers 404.

use axum::extract::{Multipart, Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::Principal;
use crate::error::{ApiError, ApiResult};
use crate::extract::ApiJson;
use crate::kb;
use crate::model::{KnowledgeBaseRow, MemoryBaseRow, MessageQuery};
use crate::routes::both;
use crate::routes::flows::page_of;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/knowledge_bases", get(list_kbs).post(create_kb).delete(delete_kbs));
    let r = both(r, "/api/v1/knowledge_bases/preview-chunks", post(preview_chunks));
    let r = both(r, "/api/v1/knowledge_bases/{name}", get(get_kb).delete(delete_kb));
    let r = both(r, "/api/v1/knowledge_bases/{name}/chunks", get(list_chunks));
    let r = both(r, "/api/v1/knowledge_bases/{name}/ingest", post(ingest));
    let r = both(r, "/api/v1/knowledge_bases/{name}/runs", get(list_runs));
    let r = both(r, "/api/v1/knowledge_bases/{name}/runs/{run_id}", get(get_run));
    let r = both(r, "/api/v1/knowledge_bases/{name}/cancel", post(cancel));
    let r = both(r, "/api/v1/memories", get(list_memories).post(create_memory));
    let r = both(r, "/api/v1/memories/{id}", get(get_memory).patch(patch_memory).delete(delete_memory));
    let r = both(r, "/api/v1/memories/{id}/sessions", get(memory_sessions));
    let r = both(r, "/api/v1/memories/{id}/messages", get(memory_messages));
    let r = both(r, "/api/v1/memories/{id}/flush", post(flush_memory));
    let r = both(r, "/api/v1/memories/{id}/mismatch", get(memory_mismatch));
    both(r, "/api/v1/memories/{id}/regenerate", post(regenerate_memory))
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn owned_kb(st: &AppState, p: &Principal, name: &str) -> ApiResult<KnowledgeBaseRow> {
    st.store.get_kb(&p.user_id, name).await?.ok_or_else(|| ApiError::not_found(format!("Knowledge base '{name}' not found")))
}

/// A memory base's own knowledge base is managed through `/memories`.
async fn reject_memory_kb(st: &AppState, p: &Principal, name: &str) -> ApiResult<()> {
    if st.store.list_memory_bases(&p.user_id, None).await?.iter().any(|m| m.kb_name == name) {
        return Err(ApiError::conflict(format!("Knowledge base '{name}' belongs to a memory base; manage it through /api/v1/memories")));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct CreateKb {
    name: String,
    embedding_provider: String,
    embedding_model: String,
    #[serde(default)]
    chunk_size: Option<i64>,
    #[serde(default)]
    chunk_overlap: Option<i64>,
    #[serde(default)]
    separator: Option<String>,
    #[serde(default)]
    column_config: Option<Value>,
}

fn new_kb_row(user_id: &str, name: &str, provider: &str, model: &str, chunk_size: i64, chunk_overlap: i64) -> KnowledgeBaseRow {
    let ts = now();
    KnowledgeBaseRow {
        id: uuid::Uuid::new_v4().to_string(),
        user_id: user_id.to_owned(),
        name: name.to_owned(),
        embedding_provider: provider.to_owned(),
        embedding_model: model.to_owned(),
        chunk_size,
        chunk_overlap,
        separator: None,
        column_config: None,
        backend_type: "sqlite".into(),
        chunks: 0,
        words: 0,
        characters: 0,
        size_bytes: 0,
        source_types: vec![],
        status: "ready".into(),
        failure_reason: None,
        last_job_id: None,
        created_at: ts.clone(),
        updated_at: ts,
    }
}

fn check_chunking(size: i64, overlap: i64) -> ApiResult<()> {
    if !(1..=100_000).contains(&size) {
        return Err(ApiError::unprocessable("chunk_size must be between 1 and 100000"));
    }
    if overlap < 0 || overlap >= size {
        return Err(ApiError::unprocessable("chunk_overlap must be at least 0 and smaller than chunk_size"));
    }
    Ok(())
}

async fn create_kb(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<CreateKb>) -> ApiResult<(StatusCode, Json<Value>)> {
    if !kb::valid_kb_name(&b.name) {
        return Err(ApiError::unprocessable("name must match ^[A-Za-z0-9_-]{1,64}$"));
    }
    if b.embedding_model.trim().is_empty() {
        return Err(ApiError::unprocessable("embedding_model is required"));
    }
    let (size, overlap) = (b.chunk_size.unwrap_or(1000), b.chunk_overlap.unwrap_or(200));
    check_chunking(size, overlap)?;
    let mut row = new_kb_row(&p.user_id, &b.name, b.embedding_provider.trim(), b.embedding_model.trim(), size, overlap);
    row.separator = b.separator.filter(|s| !s.is_empty());
    row.column_config = b.column_config;
    st.store.create_kb(&row).await?;
    Ok((StatusCode::CREATED, Json(kb::kb_info(&row))))
}

async fn list_kbs(State(st): State<AppState>, p: Principal) -> ApiResult<Json<Vec<Value>>> {
    let memory: Vec<String> = st.store.list_memory_bases(&p.user_id, None).await?.into_iter().map(|m| m.kb_name).collect();
    Ok(Json(st.store.list_kbs(&p.user_id).await?.iter().filter(|k| !memory.contains(&k.name)).map(kb::kb_info).collect()))
}

async fn get_kb(State(st): State<AppState>, p: Principal, Path(name): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(kb::kb_info(&owned_kb(&st, &p, &name).await?)))
}

async fn remove_kb(st: &AppState, row: &KnowledgeBaseRow) -> ApiResult<()> {
    kb::cancel(st, &row.id);
    st.store.delete_kb(&row.user_id, &row.id).await?;
    kb::forget(st, &row.id);
    Ok(())
}

async fn delete_kb(State(st): State<AppState>, p: Principal, Path(name): Path<String>) -> ApiResult<Json<Value>> {
    let row = owned_kb(&st, &p, &name).await?;
    reject_memory_kb(&st, &p, &name).await?;
    remove_kb(&st, &row).await?;
    Ok(Json(json!({"message": format!("Knowledge base '{name}' deleted successfully")})))
}

#[derive(Deserialize)]
struct BulkDelete {
    kb_names: Vec<String>,
}

async fn delete_kbs(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<BulkDelete>) -> ApiResult<Json<Value>> {
    let mut deleted = vec![];
    let mut not_found = vec![];
    for name in &b.kb_names {
        match st.store.get_kb(&p.user_id, name).await? {
            Some(row) => {
                reject_memory_kb(&st, &p, name).await?;
                remove_kb(&st, &row).await?;
                deleted.push(name.clone());
            }
            None => not_found.push(name.clone()),
        }
    }
    if deleted.is_empty() && !not_found.is_empty() {
        return Err(ApiError::not_found(format!("Knowledge bases not found: {}", not_found.join(", "))));
    }
    Ok(Json(json!({"message": format!("Successfully deleted {} knowledge base(s)", deleted.len()), "deleted_count": deleted.len(), "not_found": not_found})))
}

#[derive(Deserialize)]
struct ChunksQuery {
    #[serde(default)]
    page: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    search: Option<String>,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    job_id: Option<String>,
}

async fn list_chunks(State(st): State<AppState>, p: Principal, Path(name): Path<String>, Query(q): Query<ChunksQuery>) -> ApiResult<Json<Value>> {
    let row = owned_kb(&st, &p, &name).await?;
    let base = kb::open(&st, &row).await.map_err(ApiError::internal)?;
    let page = q.page.unwrap_or(1).max(1);
    let limit = q.limit.unwrap_or(50).clamp(1, 100);
    let needle = q.search.unwrap_or_default().to_lowercase();
    let ws = weftra_components::options::kb_workspace(Some(&row.user_id));
    let docs_meta: std::collections::HashMap<String, (Value, Option<String>)> = st.store.list_kb_documents(&row.id).await?.into_iter().map(|d| (d.title, (d.metadata, d.job_id))).collect();
    let mut matched = vec![];
    for d in base.list_documents(&ws, &row.name) {
        let (meta, job) = docs_meta.get(&d.title).cloned().unwrap_or((Value::Null, None));
        if q.file_name.as_deref().is_some_and(|f| meta.get("file_name").and_then(Value::as_str) != Some(f)) {
            continue;
        }
        if q.job_id.as_deref().is_some_and(|j| job.as_deref() != Some(j)) {
            continue;
        }
        for i in 0..d.chunk_count {
            let Ok(Some(c)) = base.get_chunk(&ws, &d.document_id, i).await else { continue };
            if !needle.is_empty() && !c.text.to_lowercase().contains(&needle) {
                continue;
            }
            matched.push(json!({"id": c.chunk_id, "content": c.text, "char_count": c.text.chars().count(), "metadata": {"title": d.title, "document_id": d.document_id, "chunk_index": i, "source": meta}}));
        }
    }
    let total = matched.len();
    let chunks: Vec<Value> = matched.into_iter().skip((page - 1) * limit).take(limit).collect();
    Ok(Json(json!({"chunks": chunks, "total": total, "page": page, "limit": limit, "total_pages": total.div_ceil(limit)})))
}

/// Multipart: `files` (repeatable), optional `source_name`, `metadata` (JSON object).
async fn read_files(mut mp: Multipart, max: usize) -> ApiResult<(Vec<(String, Vec<u8>)>, Map<String, Value>)> {
    let mut files = vec![];
    let mut fields = Map::new();
    while let Some(field) = mp.next_field().await.map_err(|e| ApiError::bad_request(e.to_string()))? {
        let name = field.name().unwrap_or_default().to_owned();
        if let Some(fname) = field.file_name().and_then(crate::routes::files::sanitize_name) {
            let bytes = field.bytes().await.map_err(|e| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, e.to_string()))?;
            if bytes.len() > max {
                return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, format!("'{fname}' exceeds the upload size limit")));
            }
            files.push((fname, bytes.to_vec()));
        } else {
            let text = field.text().await.map_err(|e| ApiError::bad_request(e.to_string()))?;
            fields.insert(name, Value::String(text));
        }
    }
    Ok((files, fields))
}

async fn ingest(State(st): State<AppState>, p: Principal, Path(name): Path<String>, mp: Multipart) -> ApiResult<Json<Value>> {
    let mut row = owned_kb(&st, &p, &name).await?;
    reject_memory_kb(&st, &p, &name).await?;
    let (files, fields) = read_files(mp, st.config.max_upload_bytes).await?;
    if files.is_empty() {
        return Err(ApiError::unprocessable("at least one file is required"));
    }
    if row.status == "ingesting" {
        return Err(ApiError::conflict(format!("Knowledge base '{name}' is already ingesting")));
    }
    let user_metadata: Map<String, Value> = match fields.get("metadata").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        Some(s) => match serde_json::from_str(s) {
            Ok(Value::Object(m)) => m,
            _ => return Err(ApiError::unprocessable("metadata must be a JSON object")),
        },
        None => Map::new(),
    };
    let base = kb::open(&st, &row).await.map_err(|e| ApiError::bad_request(format!("cannot open the knowledge base: {e}")))?;
    let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    let meta = json!({"kb_name": name, "source_type": "file_upload", "source_name": fields.get("source_name"), "total_items": files.len(), "files": names, "user_metadata": user_metadata});
    let (job_id, cancel_token) = kb::start_job(&st, &row, meta).await.map_err(ApiError::internal)?;
    row.status = "ingesting".into();
    row.last_job_id = Some(job_id.clone());
    st.store.update_kb(&row).await?;
    kb::spawn_file_ingestion(&st, row, base, job_id.clone(), cancel_token, files, user_metadata);
    Ok(Json(json!({"job_id": job_id, "status": "in_progress", "message": "Ingestion started"})))
}

async fn list_runs(State(st): State<AppState>, p: Principal, Path(name): Path<String>) -> ApiResult<Json<Vec<Value>>> {
    let row = owned_kb(&st, &p, &name).await?;
    Ok(Json(st.store.list_jobs_for(&p.user_id, "ingestion", &row.id).await?.iter().map(|j| kb::run_info(j, &name, false)).collect()))
}

async fn get_run(State(st): State<AppState>, p: Principal, Path((name, run_id)): Path<(String, String)>) -> ApiResult<Json<Value>> {
    let row = owned_kb(&st, &p, &name).await?;
    let job = st.store.get_job(&p.user_id, &run_id).await?.filter(|j| j.kind == "ingestion" && j.flow_id == row.id).ok_or_else(|| ApiError::not_found("Ingestion run not found"))?;
    Ok(Json(kb::run_info(&job, &name, true)))
}

async fn cancel(State(st): State<AppState>, p: Principal, Path(name): Path<String>) -> ApiResult<Json<Value>> {
    let row = owned_kb(&st, &p, &name).await?;
    let message = if kb::cancel(&st, &row.id) { format!("Ingestion of '{name}' is being cancelled") } else { format!("No ingestion is running for '{name}'") };
    Ok(Json(json!({"message": message})))
}

async fn preview_chunks(State(st): State<AppState>, _p: Principal, mp: Multipart) -> ApiResult<Json<Value>> {
    let (files, fields) = read_files(mp, st.config.max_upload_bytes).await?;
    let num = |k: &str, d: usize| fields.get(k).and_then(Value::as_str).and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(d);
    let (size, overlap, max_chunks) = (num("chunk_size", 1000).max(1), num("chunk_overlap", 200), num("max_chunks", 5).clamp(1, 50));
    check_chunking(size as i64, overlap as i64)?;
    let chunker = nexura_knowledge::RecursiveCharacterChunker::new(size, overlap).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let limits = nexura_knowledge::ParseLimits::default();
    let mut previews = vec![];
    for (name, bytes) in &files {
        let mime = nexura_knowledge::detect_mime(bytes, name);
        let parsed = nexura_knowledge::parse_document(name, mime, bytes, &limits).map_err(|e| ApiError::unprocessable(format!("cannot read '{name}': {e}")))?;
        let chunks = nexura_knowledge::Chunker::chunk_text(&chunker, &parsed.text, "preview").map_err(|e| ApiError::unprocessable(e.to_string()))?;
        let total = chunks.len();
        let items: Vec<Value> = chunks.iter().take(max_chunks).map(|c| json!({"content": c.text, "char_count": c.text.chars().count(), "start": c.start_char, "end": c.end_char})).collect();
        previews.push(json!({"file_name": name, "total_chunks": total, "preview_chunks": items}));
    }
    Ok(Json(json!({"files": previews})))
}

// ---- memories ------------------------------------------------------------------------------------

fn memory_read(m: &MemoryBaseRow) -> Value {
    json!({
        "id": m.id, "name": m.name, "flow_id": m.flow_id, "user_id": m.user_id, "threshold": m.threshold, "auto_capture": m.auto_capture,
        "embedding_model": m.embedding_model, "embedding_provider": m.embedding_provider, "preprocessing": m.preprocessing,
        "preproc_model": m.preproc_model, "preproc_instructions": m.preproc_instructions, "preproc_kill_phrase": m.preproc_kill_phrase,
        "kb_name": m.kb_name, "created_at": m.created_at, "backend_type": "sqlite", "backend_config": {}, "storage_state": "ready",
    })
}

async fn owned_memory(st: &AppState, p: &Principal, id: &str) -> ApiResult<MemoryBaseRow> {
    st.store.get_memory_base(&p.user_id, id).await?.ok_or_else(|| ApiError::not_found("Memory base not found"))
}

#[derive(Debug, Deserialize)]
struct CreateMemory {
    name: String,
    flow_id: String,
    #[serde(default)]
    threshold: Option<i64>,
    #[serde(default)]
    auto_capture: Option<bool>,
    #[serde(default)]
    embedding_model: String,
    #[serde(default)]
    embedding_provider: Option<String>,
    #[serde(default)]
    preprocessing: Option<bool>,
    #[serde(default)]
    preproc_model: Option<String>,
    #[serde(default)]
    preproc_instructions: Option<String>,
    #[serde(default)]
    preproc_kill_phrase: Option<String>,
}

async fn create_memory(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<CreateMemory>) -> ApiResult<(StatusCode, Json<Value>)> {
    if b.name.trim().is_empty() || b.name.len() > 128 {
        return Err(ApiError::unprocessable("name is required (at most 128 characters)"));
    }
    if b.preprocessing == Some(true) {
        return Err(ApiError::unprocessable("preprocessing (model summaries before ingestion) is not supported by weftra"));
    }
    st.store.get_flow(&p.user_id, &b.flow_id).await?.ok_or_else(|| ApiError::not_found("Flow not found"))?;
    if st.store.list_memory_bases(&p.user_id, None).await?.iter().any(|m| m.name == b.name.trim()) {
        return Err(ApiError::conflict("A memory base with this name already exists"));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let kb_name = format!("memory_{}", id.replace('-', "")[..12].to_owned());
    let provider = b.embedding_provider.clone().unwrap_or_default();
    let threshold = b.threshold.unwrap_or(50);
    if threshold < 1 {
        return Err(ApiError::unprocessable("threshold must be at least 1"));
    }
    let kb_row = new_kb_row(&p.user_id, &kb_name, &provider, &b.embedding_model, 1000, 200);
    st.store.create_kb(&kb_row).await?;
    let m = MemoryBaseRow {
        id,
        user_id: p.user_id.clone(),
        flow_id: b.flow_id,
        name: b.name.trim().to_owned(),
        threshold,
        auto_capture: b.auto_capture.unwrap_or(true),
        embedding_provider: provider,
        embedding_model: b.embedding_model,
        preprocessing: false,
        preproc_model: b.preproc_model,
        preproc_instructions: b.preproc_instructions,
        preproc_kill_phrase: b.preproc_kill_phrase,
        kb_name,
        created_at: now(),
    };
    if let Err(e) = st.store.create_memory_base(&m).await {
        let _ = st.store.delete_kb(&p.user_id, &kb_row.id).await;
        return Err(e.into());
    }
    Ok((StatusCode::CREATED, Json(memory_read(&m))))
}

#[derive(Deserialize)]
struct PageQuery {
    #[serde(default)]
    flow_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    size: Option<i64>,
}

fn paged(items: Vec<Value>, q: &PageQuery) -> Value {
    let page = q.page.unwrap_or(1).max(1);
    let size = q.size.unwrap_or(50).clamp(1, 1000);
    let total = items.len() as i64;
    page_of(items.into_iter().skip(((page - 1) * size) as usize).take(size as usize).collect(), total, page, size)
}

async fn list_memories(State(st): State<AppState>, p: Principal, Query(q): Query<PageQuery>) -> ApiResult<Json<Value>> {
    let items = st.store.list_memory_bases(&p.user_id, q.flow_id.as_deref().filter(|f| !f.is_empty())).await?.iter().map(memory_read).collect();
    Ok(Json(paged(items, &q)))
}

async fn get_memory(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(memory_read(&owned_memory(&st, &p, &id).await?)))
}

#[derive(Deserialize)]
struct PatchMemory {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    threshold: Option<i64>,
    #[serde(default)]
    auto_capture: Option<bool>,
}

async fn patch_memory(State(st): State<AppState>, p: Principal, Path(id): Path<String>, ApiJson(b): ApiJson<PatchMemory>) -> ApiResult<Json<Value>> {
    let mut m = owned_memory(&st, &p, &id).await?;
    if let Some(n) = b.name.filter(|n| !n.trim().is_empty()) {
        m.name = n.trim().to_owned();
    }
    if let Some(t) = b.threshold {
        if t < 1 {
            return Err(ApiError::unprocessable("threshold must be at least 1"));
        }
        m.threshold = t;
    }
    if let Some(a) = b.auto_capture {
        m.auto_capture = a;
    }
    st.store.update_memory_base(&m).await?;
    Ok(Json(memory_read(&m)))
}

async fn delete_memory(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let m = owned_memory(&st, &p, &id).await?;
    if let Some(kb_row) = st.store.get_kb(&p.user_id, &m.kb_name).await? {
        remove_kb(&st, &kb_row).await?;
    }
    st.store.delete_memory_base(&p.user_id, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn memory_sessions(State(st): State<AppState>, p: Principal, Path(id): Path<String>, Query(q): Query<PageQuery>) -> ApiResult<Json<Value>> {
    let m = owned_memory(&st, &p, &id).await?;
    let mut sessions = st.store.list_memory_sessions(&m.id).await?;
    // sessions with messages but no capture yet are listed too
    for s in st.store.list_sessions(&p.user_id, Some(&m.flow_id)).await? {
        if !sessions.iter().any(|x| x.session_id == s) {
            sessions.push(crate::model::MemorySessionRow { id: String::new(), memory_base_id: m.id.clone(), session_id: s, cursor_id: None, total_processed: 0, last_sync_at: None, purge_pending: false, pending_count: 0 });
        }
    }
    let items = sessions.iter().map(|s| serde_json::to_value(s).unwrap_or(Value::Null)).collect();
    Ok(Json(paged(items, &q)))
}

async fn memory_messages(State(st): State<AppState>, p: Principal, Path(id): Path<String>, Query(q): Query<PageQuery>) -> ApiResult<Json<Value>> {
    let m = owned_memory(&st, &p, &id).await?;
    let sessions = st.store.list_memory_sessions(&m.id).await?;
    let mq = MessageQuery { user_id: Some(p.user_id.clone()), flow_id: Some(m.flow_id.clone()), session_id: q.session_id.clone().filter(|s| !s.is_empty()), order_by: Some("timestamp".into()), descending: true, ..MessageQuery::default() };
    let items = st
        .store
        .list_messages(&mq)
        .await?
        .into_iter()
        .filter(|msg| msg.category.as_deref() != Some("human_input"))
        .map(|msg| {
            let s = sessions.iter().find(|s| s.session_id == msg.session_id);
            let ingested = s.and_then(|s| s.cursor_id.as_deref().filter(|c| msg.timestamp.as_str() <= *c).and(s.last_sync_at.clone()));
            let mut v = serde_json::to_value(&msg).unwrap_or(Value::Null);
            v["ingested_at"] = json!(ingested);
            v
        })
        .collect();
    Ok(Json(paged(items, &q)))
}

#[derive(Deserialize, Default)]
struct FlushQuery {
    #[serde(default)]
    session_id: Option<String>,
}

async fn flush_memory(State(st): State<AppState>, p: Principal, Path(id): Path<String>, Query(q): Query<FlushQuery>) -> ApiResult<(StatusCode, Json<Value>)> {
    let m = owned_memory(&st, &p, &id).await?;
    let sessions: Vec<String> = match q.session_id.filter(|s| !s.is_empty()) {
        Some(s) => vec![s],
        None => st.store.list_sessions(&p.user_id, Some(&m.flow_id)).await?,
    };
    let mut job_id = None;
    let mut captured = 0;
    for s in &sessions {
        let (j, n) = kb::capture(&st, &m, s).await.map_err(ApiError::internal)?;
        job_id = Some(j);
        captured += n;
    }
    Ok((StatusCode::ACCEPTED, Json(json!({"job_id": job_id, "messages_ingested": captured}))))
}

async fn memory_mismatch(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let m = owned_memory(&st, &p, &id).await?;
    let processed: i64 = st.store.list_memory_sessions(&m.id).await?.iter().map(|s| s.total_processed).sum();
    let kb_row = kb::memory_kb(&st, &m).await.map_err(ApiError::internal)?;
    let base = kb::open(&st, &kb_row).await.map_err(ApiError::internal)?;
    let docs = base.list_documents(&weftra_components::options::kb_workspace(Some(&p.user_id)), &kb_row.name).len();
    Ok(Json(json!({"mismatch_detected": processed > 0 && docs == 0})))
}

/// Re-embed every captured memory with the base's current embedding model.
async fn regenerate_memory(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<(StatusCode, Json<Value>)> {
    let m = owned_memory(&st, &p, &id).await?;
    let mut kb_row = kb::memory_kb(&st, &m).await.map_err(ApiError::internal)?;
    kb::forget(&st, &kb_row.id);
    // cached vectors may come from another model: drop them so the rebuild calls the provider again
    st.store.delete_kb_embeddings(&kb_row.id).await?;
    let (job_id, _c) = kb::start_job(&st, &kb_row, json!({"source_type": "memory", "source_name": m.name, "memory_base_id": m.id, "regenerate": true})).await.map_err(ApiError::internal)?;
    let result = kb::open(&st, &kb_row).await;
    match result {
        Ok(base) => {
            kb::refresh_stats(&st, &mut kb_row, &base, None).await;
            let chunks = kb_row.chunks;
            kb::finish_job(&st, &mut kb_row, &job_id, "completed", json!({"chunks_created": chunks}), None).await;
        }
        Err(e) => kb::finish_job(&st, &mut kb_row, &job_id, "failed", json!({}), Some(e)).await,
    }
    Ok((StatusCode::ACCEPTED, Json(json!({"job_ids": [job_id]}))))
}
