//! `/api/v1/monitor`: message history, build logs and transactions. Build logs, transactions and traces
//! are written by the batched telemetry writer: their endpoints flush it first (read-after-write).

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, patch};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::Principal;
use crate::extract::ApiJson;
use crate::error::{ApiError, ApiResult};
use crate::model::{Message, MessageQuery};
use crate::routes::both;
use crate::routes::flows::page_of;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/monitor/messages", get(list_messages).delete(delete_messages));
    let r = both(r, "/api/v1/monitor/messages/sessions", get(list_sessions).delete(delete_sessions));
    let r = both(r, "/api/v1/monitor/job_queue", get(job_queue));
    let r = both(r, "/api/v1/monitor/messages/session/{session_id}", patch(rename_session).delete(delete_session));
    let r = both(r, "/api/v1/monitor/messages/{id}", axum::routing::put(update_message));
    let r = both(r, "/api/v1/monitor/builds", get(list_builds).delete(delete_builds));
    let r = both(r, "/api/v1/monitor/traces", get(list_traces).delete(delete_traces));
    let r = both(r, "/api/v1/monitor/traces/{id}", get(get_trace).delete(delete_trace));
    let r = both(r, "/api/v1/monitor/messages/shared", get(shared_messages));
    let r = both(r, "/api/v1/monitor/messages/shared/sessions", get(shared_sessions));
    let r = both(r, "/api/v1/monitor/messages/shared/session/{session_id}", patch(shared_rename).delete(shared_delete_session));
    let r = both(r, "/api/v1/monitor/messages/shared/{id}", axum::routing::put(shared_update));
    both(r, "/api/v1/monitor/transactions", get(list_transactions))
}

#[derive(Debug, Deserialize, Default)]
struct MessagesQuery {
    flow_id: Option<String>,
    session_id: Option<String>,
    sender: Option<String>,
    sender_name: Option<String>,
    order_by: Option<String>,
    order: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

async fn list_messages(State(st): State<AppState>, p: Principal, Query(q): Query<MessagesQuery>) -> ApiResult<Json<Vec<Message>>> {
    let mq = MessageQuery {
        user_id: Some(p.user_id),
        flow_id: q.flow_id,
        session_id: q.session_id,
        sender: q.sender,
        sender_name: q.sender_name,
        order_by: q.order_by,
        descending: q.order.as_deref().is_some_and(|o| o.eq_ignore_ascii_case("DESC")),
        limit: q.limit,
        offset: q.offset.unwrap_or(0),
    };
    Ok(Json(st.store.list_messages(&mq).await?))
}

async fn delete_messages(State(st): State<AppState>, p: Principal, ApiJson(ids): ApiJson<Vec<String>>) -> ApiResult<Json<Value>> {
    let n = st.store.delete_messages(&p.user_id, &ids).await?;
    Ok(Json(json!({"message": "Messages deleted successfully", "deleted": n})))
}

async fn list_sessions(State(st): State<AppState>, p: Principal, Query(q): Query<MessagesQuery>) -> ApiResult<Json<Vec<String>>> {
    Ok(Json(st.store.list_sessions(&p.user_id, q.flow_id.as_deref()).await?))
}

/// `DELETE /monitor/messages/sessions` with a JSON list of session ids.
async fn delete_sessions(State(st): State<AppState>, p: Principal, ApiJson(ids): ApiJson<Vec<String>>) -> ApiResult<Json<Value>> {
    let mut n = 0;
    for s in &ids {
        n += st.store.delete_session(&p.user_id, s).await?;
    }
    Ok(Json(json!({"message": "Messages deleted successfully", "deleted": n})))
}

/// The in-process job runner: the caller's unfinished jobs and the server-wide count.
async fn job_queue(State(st): State<AppState>, p: Principal) -> Json<Value> {
    let mine: Vec<Value> = st.jobs.pending(&p.user_id).iter().map(|j| json!({"job_id": j.id, "flow_id": j.flow_id, "status": j.status().as_str(), "created_timestamp": j.created})).collect();
    Json(json!({"queue_size": mine.len(), "active_jobs": mine, "total_active": st.jobs.active_count()}))
}

#[derive(Deserialize)]
struct RenameQuery {
    new_session_id: String,
}

async fn rename_session(State(st): State<AppState>, p: Principal, Path(old): Path<String>, Query(q): Query<RenameQuery>) -> ApiResult<Json<Vec<Message>>> {
    if q.new_session_id.trim().is_empty() {
        return Err(ApiError::unprocessable("new_session_id must not be empty"));
    }
    st.store.rename_session(&p.user_id, &old, &q.new_session_id).await?;
    let mq = MessageQuery { user_id: Some(p.user_id), session_id: Some(q.new_session_id), ..MessageQuery::default() };
    Ok(Json(st.store.list_messages(&mq).await?))
}

async fn delete_session(State(st): State<AppState>, p: Principal, Path(session): Path<String>) -> ApiResult<Json<Value>> {
    let n = st.store.delete_session(&p.user_id, &session).await?;
    Ok(Json(json!({"message": "Messages deleted successfully", "deleted": n})))
}

#[derive(Deserialize)]
struct MessageUpdate {
    text: String,
}

async fn update_message(State(st): State<AppState>, p: Principal, Path(id): Path<String>, ApiJson(b): ApiJson<MessageUpdate>) -> ApiResult<Json<Message>> {
    Ok(Json(st.store.update_message_text(&p.user_id, &id, &b.text).await?))
}

#[derive(Deserialize)]
struct FlowIdQuery {
    flow_id: String,
    page: Option<i64>,
    size: Option<i64>,
}

/// Build logs and transactions are keyed by flow: the flow must belong to the caller.
async fn owned_flow(st: &AppState, p: &Principal, flow_id: &str) -> ApiResult<()> {
    st.store.get_flow(&p.user_id, flow_id).await?.map(|_| ()).ok_or_else(|| ApiError::not_found("Flow not found"))
}

async fn list_builds(State(st): State<AppState>, p: Principal, Query(q): Query<FlowIdQuery>) -> ApiResult<Json<Value>> {
    owned_flow(&st, &p, &q.flow_id).await?;
    st.flush_telemetry().await;
    let rows = st.store.list_vertex_builds(&q.flow_id).await?;
    let mut by_vertex: Map<String, Value> = Map::new();
    for r in rows {
        let entry = by_vertex.entry(r.id.clone()).or_insert_with(|| Value::Array(vec![]));
        if let Value::Array(a) = entry {
            a.push(serde_json::to_value(&r).unwrap_or(Value::Null));
        }
    }
    Ok(Json(json!({"vertex_builds": by_vertex})))
}

async fn delete_builds(State(st): State<AppState>, p: Principal, Query(q): Query<FlowIdQuery>) -> ApiResult<StatusCode> {
    owned_flow(&st, &p, &q.flow_id).await?;
    st.flush_telemetry().await;
    st.store.delete_vertex_builds(&q.flow_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- traces --------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct TracesQuery {
    flow_id: Option<String>,
    session_id: Option<String>,
    page: Option<i64>,
    size: Option<i64>,
}

fn trace_summary(t: &crate::model::TraceRow) -> Value {
    json!({
        "id": t.id, "name": t.name, "status": t.status, "startTime": t.start_time, "totalLatencyMs": t.total_latency_ms,
        "totalTokens": t.total_tokens, "flowId": t.flow_id, "sessionId": t.session_id, "input": t.input, "output": t.output,
    })
}

fn span_read(s: &crate::model::SpanRow) -> Value {
    json!({
        "id": s.id, "name": s.name, "type": s.span_type, "status": s.status, "startTime": s.start_time, "endTime": s.end_time,
        "latencyMs": s.latency_ms, "inputs": s.inputs, "outputs": s.outputs, "error": s.error,
        "modelName": s.attributes.get("model_name").cloned().unwrap_or(Value::Null),
        "tokenUsage": s.attributes.get("token_usage").cloned().unwrap_or(Value::Null), "children": [],
    })
}

/// `{traces: [TraceSummaryRead], total, pages}` of the caller (newest first).
async fn list_traces(State(st): State<AppState>, p: Principal, Query(q): Query<TracesQuery>) -> ApiResult<Json<Value>> {
    if let Some(f) = q.flow_id.as_deref() {
        owned_flow(&st, &p, f).await?;
    }
    let page = q.page.unwrap_or(1).max(1);
    let size = q.size.unwrap_or(50).clamp(1, 200);
    st.flush_telemetry().await;
    let (rows, total) = st.store.list_traces(&p.user_id, q.flow_id.as_deref(), q.session_id.as_deref(), (page - 1) * size, size).await?;
    let pages = (total + size - 1) / size;
    Ok(Json(json!({"traces": rows.iter().map(trace_summary).collect::<Vec<_>>(), "total": total, "pages": pages})))
}

/// `TraceRead`: the summary plus `endTime` and the spans.
async fn get_trace(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    st.flush_telemetry().await;
    let t = st.store.get_trace(&p.user_id, &id).await?.ok_or_else(|| ApiError::not_found("Trace not found"))?;
    let spans = st.store.list_spans(&t.id).await?;
    let mut v = trace_summary(&t);
    v["endTime"] = json!(t.end_time);
    v["spans"] = Value::Array(spans.iter().map(span_read).collect());
    Ok(Json(v))
}

async fn delete_trace(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<StatusCode> {
    st.flush_telemetry().await;
    if !st.store.delete_trace(&p.user_id, &id).await? {
        return Err(ApiError::not_found("Trace not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_traces(State(st): State<AppState>, p: Principal, Query(q): Query<TracesQuery>) -> ApiResult<StatusCode> {
    if let Some(f) = q.flow_id.as_deref() {
        owned_flow(&st, &p, f).await?;
    }
    st.flush_telemetry().await;
    st.store.delete_traces(&p.user_id, q.flow_id.as_deref()).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- shared (anonymous playground) messages -----------------------------------------------------

/// The PUBLIC flow and the anonymous client of a shared-playground request; sessions of that client are
/// stored as `<client id>_<session>` and messages belong to the flow owner.
async fn shared_scope(st: &AppState, headers: &axum::http::HeaderMap, flow_id: Option<&str>) -> ApiResult<(crate::model::Flow, String)> {
    let client = crate::routes::public::client_id(headers).ok_or_else(|| ApiError::not_found("No shared playground session"))?;
    let flow_id = flow_id.ok_or_else(|| ApiError::unprocessable("query parameter flow_id is required"))?;
    let flow = st.store.get_flow_global(flow_id).await?.filter(|f| f.access_type == "PUBLIC").ok_or_else(|| ApiError::not_found("Flow not found"))?;
    Ok((flow, format!("{client}_")))
}

#[derive(Deserialize)]
struct SharedQuery {
    flow_id: Option<String>,
    session_id: Option<String>,
    new_session_id: Option<String>,
}

fn strip_session(mut m: Message, prefix: &str) -> Message {
    if let Some(s) = m.session_id.strip_prefix(prefix) {
        m.session_id = s.to_owned();
    }
    m.user_id = None;
    m
}

fn scoped(prefix: &str, session: &str) -> String {
    if session.starts_with(prefix) {
        session.to_owned()
    } else {
        format!("{prefix}{session}")
    }
}

async fn shared_sessions(State(st): State<AppState>, headers: axum::http::HeaderMap, Query(q): Query<SharedQuery>) -> ApiResult<Json<Vec<String>>> {
    let (flow, prefix) = shared_scope(&st, &headers, q.flow_id.as_deref()).await?;
    let all = st.store.list_sessions(&flow.user_id, Some(&flow.id)).await?;
    Ok(Json(all.into_iter().filter_map(|s| s.strip_prefix(&prefix).map(str::to_owned)).collect()))
}

async fn shared_messages(State(st): State<AppState>, headers: axum::http::HeaderMap, Query(q): Query<SharedQuery>) -> ApiResult<Json<Vec<Message>>> {
    let (flow, prefix) = shared_scope(&st, &headers, q.flow_id.as_deref()).await?;
    let mq = MessageQuery { user_id: Some(flow.user_id.clone()), flow_id: Some(flow.id.clone()), session_id: q.session_id.as_deref().map(|s| scoped(&prefix, s)), order_by: Some("timestamp".into()), ..MessageQuery::default() };
    let msgs = st.store.list_messages(&mq).await?;
    Ok(Json(msgs.into_iter().filter(|m| m.session_id.starts_with(&prefix)).map(|m| strip_session(m, &prefix)).collect()))
}

async fn shared_delete_session(State(st): State<AppState>, headers: axum::http::HeaderMap, Path(session): Path<String>, Query(q): Query<SharedQuery>) -> ApiResult<Json<Value>> {
    let (flow, prefix) = shared_scope(&st, &headers, q.flow_id.as_deref()).await?;
    let n = st.store.delete_session(&flow.user_id, &scoped(&prefix, &session)).await?;
    Ok(Json(json!({"message": "Messages deleted successfully", "deleted": n})))
}

async fn shared_rename(State(st): State<AppState>, headers: axum::http::HeaderMap, Path(old): Path<String>, Query(q): Query<SharedQuery>) -> ApiResult<Json<Vec<Message>>> {
    let (flow, prefix) = shared_scope(&st, &headers, q.flow_id.as_deref()).await?;
    let new = q.new_session_id.filter(|s| !s.trim().is_empty()).ok_or_else(|| ApiError::unprocessable("new_session_id must not be empty"))?;
    let new_scoped = scoped(&prefix, &new);
    st.store.rename_session(&flow.user_id, &scoped(&prefix, &old), &new_scoped).await?;
    let mq = MessageQuery { user_id: Some(flow.user_id.clone()), session_id: Some(new_scoped), ..MessageQuery::default() };
    Ok(Json(st.store.list_messages(&mq).await?.into_iter().map(|m| strip_session(m, &prefix)).collect()))
}

async fn shared_update(State(st): State<AppState>, headers: axum::http::HeaderMap, Path(id): Path<String>, Query(q): Query<SharedQuery>, ApiJson(b): ApiJson<MessageUpdate>) -> ApiResult<Json<Message>> {
    let (flow, prefix) = shared_scope(&st, &headers, q.flow_id.as_deref()).await?;
    let m = st.store.get_message(&flow.user_id, &id).await?.filter(|m| m.session_id.starts_with(&prefix) && m.flow_id.as_deref() == Some(flow.id.as_str())).ok_or_else(|| ApiError::not_found("Message not found"))?;
    Ok(Json(strip_session(st.store.update_message_text(&flow.user_id, &m.id, &b.text).await?, &prefix)))
}

async fn list_transactions(State(st): State<AppState>, p: Principal, Query(q): Query<FlowIdQuery>) -> ApiResult<Json<Value>> {
    owned_flow(&st, &p, &q.flow_id).await?;
    let page = q.page.unwrap_or(1).max(1);
    let size = q.size.unwrap_or(50).clamp(1, 1000);
    st.flush_telemetry().await;
    let (rows, total) = st.store.list_transactions(&q.flow_id, (page - 1) * size, size).await?;
    let items = rows.iter().map(|r| serde_json::to_value(r).unwrap_or(Value::Null)).collect();
    Ok(Json(page_of(items, total, page, size)))
}
