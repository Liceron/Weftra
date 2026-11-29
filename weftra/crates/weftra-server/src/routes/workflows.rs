//! `/api/v2/workflows`: sync, stream (langflow SSE or AG-UI) and background runs.
//!
//! Stream and background runs are durable jobs: a `job` row plus every durable event in `job_event`
//! (numbered like the live SSE ids, `token` excluded). Status and events can be read after a restart;
//! `GET /{job_id}/events` replays from `Last-Event-ID`. Jobs left running by a previous process are
//! marked `failed` (`worker_lost`) at startup. The langflow protocol also carries a normalised `output`
//! event after the `end_vertex` of each terminal output vertex (every terminal vertex with
//! `expose_graph_state`).

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use weftra_core::engine::RunResponse;
use weftra_core::tweaks::tweaks_from_value;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::{ExecAuth, Principal};
use crate::error::{ApiError, ApiResult};
use crate::exec::{self, AguiFramer, ExecMode, Framer, RunInput, SseFramer};
use crate::extract::ApiJson;
use crate::jobs::{Job, JobKind, JobMeta, JobStatus, Outcome};
use crate::model::{Flow, JobRow};
use crate::routes::both;
use crate::routes::run::find_runnable_head;
use crate::sink::SinkOptions;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v2/workflows", get(job_status).post(run_workflow));
    let r = both(r, "/api/v2/workflows/stop", post(stop_job));
    let r = both(r, "/api/v2/workflows/pending", get(pending_jobs));
    let r = both(r, "/api/v2/workflows/{id}/resume", post(resume_job));
    both(r, "/api/v2/workflows/{id}/events", get(job_events))
}

const PROTOCOLS: &[&str] = &["langflow", "agui"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkflowRequest {
    flow_id: String,
    #[serde(default)]
    input_value: Option<String>,
    #[serde(default)]
    tweaks: Option<Value>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    stream_protocol: Option<String>,
    #[serde(default)]
    expose_graph_state: Option<bool>,
    #[serde(default)]
    data: Option<Value>,
    /// v2 file ids attached to the chat input (each must be a file of the user the flow runs as).
    #[serde(default)]
    files: Option<Vec<String>>,
    #[serde(default)]
    start_component_id: Option<String>,
    #[serde(default)]
    stop_component_id: Option<String>,
    #[serde(default)]
    output_ids: Option<Vec<String>>,
    #[serde(default)]
    globals: Option<Map<String, Value>>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn framer_for(protocol: &str, job: &Job, expose: bool, from: usize) -> Box<dyn Framer> {
    if protocol == "agui" {
        Box::new(AguiFramer::new(&job.id, &job.session_id, expose))
    } else {
        Box::new(SseFramer { next_id: from as u64 })
    }
}

/// `{type, status, display_name, content, metadata}` per output component plus the summary `output`.
fn outputs_of(resp: &RunResponse, only: &[String]) -> (Map<String, Value>, Value) {
    let mut outputs = Map::new();
    let mut texts: Vec<(String, String)> = vec![];
    let mut non_string = false;
    for ro in &resp.outputs {
        for rd in &ro.outputs {
            if !only.is_empty() && !only.contains(&rd.component_id) {
                continue;
            }
            let (kind, content) = match rd.messages.first() {
                Some(m) => {
                    texts.push((rd.component_id.clone(), m.message.clone()));
                    ("message", Value::String(m.message.clone()))
                }
                None => {
                    non_string = true;
                    ("data", Value::Object(rd.results.clone()))
                }
            };
            outputs.insert(
                rd.component_id.clone(),
                json!({"type": kind, "status": "completed", "display_name": rd.component_display_name, "content": content, "metadata": {"duration": rd.duration}}),
            );
        }
    }
    let summary = match texts.len() {
        1 => json!({"reason": "single", "text": texts[0].1, "source": texts[0].0}),
        n if n > 1 => json!({"reason": "multiple", "text": texts.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n\n"), "source": null}),
        _ if non_string => json!({"reason": "non_string", "text": null, "source": null}),
        _ => json!({"reason": "none", "text": null, "source": null}),
    };
    (outputs, summary)
}

/// `WorkflowExecutionResponse`.
#[allow(clippy::too_many_arguments)]
fn execution_response(flow_id: &str, session_id: &str, job_id: Option<&str>, created: &str, status: &str, input_value: &str, outcome: &Outcome, only: &[String]) -> Value {
    let (outputs, output, errors) = match (&outcome.response, &outcome.error) {
        (Some(r), _) => {
            let (o, s) = outputs_of(r, only);
            (o, s, vec![])
        }
        (None, Some((_, msg))) => (Map::new(), json!({"reason": "failed", "text": null, "source": null}), vec![json!({"error": msg, "code": "RUN_FAILED", "details": null})]),
        (None, None) => (Map::new(), json!({"reason": "none", "text": null, "source": null}), vec![]),
    };
    let mut errors = errors;
    for (vertex, msg) in &outcome.failed_vertices {
        errors.push(json!({"error": msg, "code": "VERTEX_FAILED", "details": {"vertex_id": vertex}}));
    }
    let output = if outcome.paused.is_some() { json!({"reason": "suspended", "text": null, "source": null}) } else { output };
    let mut v = json!({
        "flow_id": flow_id, "session_id": session_id, "job_id": job_id, "object": "response", "created_timestamp": created, "status": status,
        "output": output, "has_errors": !errors.is_empty(), "errors": errors, "warnings": [], "inputs": {"input_value": input_value}, "globals": {}, "outputs": outputs,
    });
    if let Some(p) = &outcome.paused {
        v["pending_request"] = p.to_json();
    }
    v
}

fn status_of(outcome: &Outcome) -> &'static str {
    if outcome.paused.is_some() {
        "suspended"
    } else if outcome.cancelled {
        "cancelled"
    } else if outcome.error.is_some() {
        "failed"
    } else {
        "completed"
    }
}

/// Create the durable row of a stream/background job and follow the run to record its final state.
async fn persist_job(st: &AppState, job: &Arc<Job>, mode: &str, dedupe_key: Option<&str>, input_value: String, only: Vec<String>) -> ApiResult<()> {
    let row = JobRow {
        job_id: job.id.clone(),
        flow_id: job.flow_id.clone(),
        user_id: job.user_id.clone(),
        status: "queued".into(),
        kind: "workflow".into(),
        created_timestamp: job.created.clone(),
        finished_timestamp: None,
        dedupe_key: dedupe_key.map(str::to_owned),
        job_metadata: Some(json!({"session_id": job.session_id, "mode": mode})),
        result: None,
        error: None,
        checkpoint: None,
        resume_state: None,
    };
    st.store.create_job(&row).await?;
    // written before the run starts, so a fast pause (`suspended`) is never overwritten
    st.store.update_job(&job.id, "in_progress", None, None, None).await?;
    job.set_meta(|m| {
        m.mode = mode.to_owned();
        m.only = only;
        m.input_value = input_value;
        m.durable = true;
    });
    follow_job(st, job);
    Ok(())
}

/// Record the final state of a durable job once its run ends (a pause was already stored by the run).
pub(crate) fn follow_job(st: &AppState, job: &Arc<Job>) {
    let (st, job) = (st.clone(), job.clone());
    tokio::spawn(async move {
        job.log.wait_done().await;
        let outcome = job.log.outcome().unwrap_or_default();
        if outcome.paused.is_some() {
            return;
        }
        let meta = job.meta();
        let status = status_of(&outcome);
        let result = execution_response(&job.flow_id, &job.session_id, Some(&job.id), &job.created, status, &meta.input_value, &outcome, &meta.only);
        let error = outcome.error.as_ref().map(|(_, m)| json!({"type": "run_failed", "message": m}));
        if let Err(e) = st.store.update_job(&job.id, status, Some(&now()), Some(&result), error.as_ref()).await {
            tracing::warn!("could not finish job {}: {e}", job.id);
        }
    });
}

async fn run_workflow(State(st): State<AppState>, ExecAuth(p): ExecAuth, body: Bytes) -> ApiResult<Response> {
    let req: WorkflowRequest = serde_json::from_slice(&body).map_err(|e| ApiError::unprocessable(format!("invalid request body: {e}")))?;
    let mode = req.mode.clone().unwrap_or_else(|| "sync".into());
    if !["sync", "stream", "background"].contains(&mode.as_str()) {
        return Err(ApiError::unprocessable("mode must be one of sync, stream, background"));
    }
    let protocol = req.stream_protocol.clone().unwrap_or_else(|| "langflow".into());
    if !PROTOCOLS.contains(&protocol.as_str()) {
        return Err(ApiError::with_detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": format!("unknown stream_protocol '{protocol}'"), "code": "UNKNOWN_STREAM_PROTOCOL", "available": PROTOCOLS}),
        ));
    }
    let mut globals = std::collections::HashMap::new();
    if let Some(g) = &req.globals {
        if g.len() > 256 {
            return Err(ApiError::unprocessable("globals may hold at most 256 keys"));
        }
        for (k, v) in g {
            let s = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            if s.len() > 64 * 1024 {
                return Err(ApiError::unprocessable(format!("global '{k}' exceeds 64KB")));
            }
            globals.insert(k.to_uppercase(), s);
        }
    }
    if req.idempotency_key.as_ref().is_some_and(|k| k.len() > 255) {
        return Err(ApiError::unprocessable("idempotency_key may be at most 255 characters"));
    }
    let flow: Flow = find_runnable_head(&st, &p, &req.flow_id).await.map_err(|_| ApiError::not_found(format!("Flow {} not found", req.flow_id)))?;
    crate::workers::guard_replacement_graph(&st, &p.user_id, &flow.user_id, req.data.as_ref().is_some_and(|d| !d.is_null()))?;
    let data = match req.data.clone().filter(|d| !d.is_null()) {
        Some(d) => std::sync::Arc::new(exec::flow_graph(&flow, Some(d))?),
        None => exec::stored_graph(&st, &flow).await?,
    };
    let session = req.session_id.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| flow.id.clone());
    let input_value = req.input_value.clone().unwrap_or_default();
    let input = RunInput {
        input_value: Some(input_value.clone()),
        input_type: "any".into(),
        output_type: "any".into(),
        session_id: Some(session.clone()),
        tweaks: req.tweaks.as_ref().map(tweaks_from_value).unwrap_or_default(),
        request_variables: globals,
        start_component_id: req.start_component_id.clone().filter(|s| !s.is_empty()),
        stop_component_id: req.stop_component_id.clone().filter(|s| !s.is_empty()),
        ..RunInput::default()
    };
    let mut files = vec![];
    for id in req.files.clone().unwrap_or_default() {
        let f = st.store.get_file(&flow.user_id, &id).await?.ok_or_else(|| ApiError::unprocessable(format!("file {id} not found")))?;
        files.push(f.id);
    }
    let mut input = input;
    input.files = files;
    let only = req.output_ids.clone().unwrap_or_default();
    let expose = req.expose_graph_state.unwrap_or(false);
    match mode.as_str() {
        "sync" => {
            let created = now();
            let meta = JobMeta { mode: "sync".into(), only: only.clone(), input_value: input_value.clone(), durable: false };
            let (outcome, job) = exec::run_outcome(&st, &flow, data, input, meta).await;
            if let Some((status, msg)) = &outcome.error {
                if *status == StatusCode::BAD_REQUEST {
                    return Err(ApiError::new(*status, msg.clone()));
                }
            }
            // a suspended sync run is a durable job: report its id so the client can resume it
            let job_id = outcome.paused.is_some().then_some(job.id.as_str());
            Ok(Json(execution_response(&flow.id, &session, job_id, &created, status_of(&outcome), &input_value, &outcome, &only)).into_response())
        }
        "stream" => {
            let job = Job::new(&flow.id, &flow.user_id, &session, JobKind::Workflow);
            st.jobs.insert(job.clone());
            persist_job(&st, &job, "stream", None, input_value, only).await?;
            let opts = SinkOptions { job_events: true, outputs: Some(expose), ..SinkOptions::default() };
            exec::spawn_run_with(&st, job.clone(), flow.id.clone(), data, input, ExecMode::Run, opts);
            let framer = framer_for(&protocol, &job, expose, 0);
            let body = exec::framed_body(job.log.clone(), 0, framer, Some(job.cancel.clone()));
            let mut r = exec::stream_response("text/event-stream", body);
            if let Ok(v) = HeaderValue::from_str(&job.id) {
                r.headers_mut().insert("x-job-id", v);
            }
            Ok(r)
        }
        _ => {
            if let Some(k) = &req.idempotency_key {
                if let Some(existing) = st.jobs.by_idempotency_key(&flow.user_id, k) {
                    return Ok((StatusCode::ACCEPTED, Json(job_response(&existing.id, &existing.flow_id, &existing.created, existing.status().as_str()))).into_response());
                }
                if let Some(row) = st.store.find_job_by_dedupe(&flow.user_id, k).await? {
                    return Ok((StatusCode::ACCEPTED, Json(job_response(&row.job_id, &row.flow_id, &row.created_timestamp, &row.status))).into_response());
                }
            }
            let job = Job::new(&flow.id, &flow.user_id, &session, JobKind::Workflow);
            match persist_job(&st, &job, "background", req.idempotency_key.as_deref(), input_value, only).await {
                Ok(()) => {}
                // a concurrent request with the same key won the race
                Err(e) if e.status == StatusCode::CONFLICT => {
                    if let Some(row) = st.store.find_job_by_dedupe(&flow.user_id, req.idempotency_key.as_deref().unwrap_or_default()).await? {
                        return Ok((StatusCode::ACCEPTED, Json(job_response(&row.job_id, &row.flow_id, &row.created_timestamp, &row.status))).into_response());
                    }
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
            st.jobs.insert(job.clone());
            if let Some(k) = &req.idempotency_key {
                st.jobs.remember_key(k, &job);
            }
            let opts = SinkOptions { job_events: true, outputs: Some(expose), ..SinkOptions::default() };
            exec::spawn_run_with(&st, job.clone(), flow.id.clone(), data, input, ExecMode::Run, opts);
            Ok((StatusCode::ACCEPTED, Json(job_response(&job.id, &job.flow_id, &job.created, job.status().as_str()))).into_response())
        }
    }
}

/// `WorkflowJobResponse`.
fn job_response(id: &str, flow_id: &str, created: &str, status: &str) -> Value {
    json!({
        "job_id": id, "flow_id": flow_id, "object": "job", "created_timestamp": created, "status": status,
        "links": {
            "status": format!("/api/v2/workflows?job_id={id}"),
            "events": format!("/api/v2/workflows/{id}/events"),
            "stop": "/api/v2/workflows/stop",
        },
    })
}

#[derive(Deserialize)]
struct JobQuery {
    job_id: Option<String>,
}

/// The stored row of a job of the caller (jobs from before a restart, or evicted from memory).
async fn stored_job(st: &AppState, p: &Principal, id: &str) -> ApiResult<JobRow> {
    st.store.get_job(&p.user_id, id).await?.ok_or_else(|| ApiError::not_found("Job not found"))
}

fn session_of(row: &JobRow) -> String {
    row.job_metadata.as_ref().and_then(|m| m.get("session_id")).and_then(Value::as_str).unwrap_or(&row.flow_id).to_owned()
}

async fn job_status(State(st): State<AppState>, ExecAuth(p): ExecAuth, Query(q): Query<JobQuery>) -> ApiResult<Json<Value>> {
    let id = q.job_id.ok_or_else(|| ApiError::unprocessable("query parameter job_id is required"))?;
    // a suspended job lives in the database (it may have been cancelled, expired or resumed elsewhere)
    if let Some(job) = st.jobs.get_owned(&id, &p.user_id).filter(|j| j.status() != JobStatus::Suspended) {
        let outcome = job.log.outcome().unwrap_or_default();
        return Ok(Json(execution_response(&job.flow_id, &job.session_id, Some(&job.id), &job.created, job.status().as_str(), "", &outcome, &[])));
    }
    let row = stored_job(&st, &p, &id).await?;
    if row.status == "suspended" {
        let outcome = Outcome { paused: crate::hitl::pending_request(&row), ..Outcome::default() };
        let input = row.job_metadata.as_ref().and_then(|m| m.get("input_value")).and_then(Value::as_str).unwrap_or_default().to_owned();
        return Ok(Json(execution_response(&row.flow_id, &session_of(&row), Some(&row.job_id), &row.created_timestamp, "suspended", &input, &outcome, &[])));
    }
    if let Some(mut result) = row.result.clone() {
        result["status"] = Value::String(row.status.clone());
        return Ok(Json(result));
    }
    let outcome = match &row.error {
        Some(e) => Outcome { error: Some((StatusCode::INTERNAL_SERVER_ERROR, e.get("message").and_then(Value::as_str).unwrap_or("the job failed").to_owned())), ..Outcome::default() },
        None => Outcome::default(),
    };
    let mut v = execution_response(&row.flow_id, &session_of(&row), Some(&row.job_id), &row.created_timestamp, &row.status, "", &outcome, &[]);
    if let (Some(e), Some(first)) = (&row.error, v["errors"].get_mut(0)) {
        first["details"] = e.clone();
    }
    Ok(Json(v))
}

#[derive(Deserialize)]
struct StopBody {
    job_id: String,
}

async fn stop_job(State(st): State<AppState>, ExecAuth(p): ExecAuth, ApiJson(b): ApiJson<StopBody>) -> ApiResult<Json<Value>> {
    if st.jobs.get_owned(&b.job_id, &p.user_id).is_none_or(|j| j.status() == JobStatus::Suspended) && crate::hitl::cancel_suspended(&st, &p.user_id, &b.job_id).await? {
        return Ok(Json(json!({"job_id": b.job_id, "message": "Job cancelled successfully"})));
    }
    let Some(job) = st.jobs.get_owned(&b.job_id, &p.user_id) else {
        // a stored job of this user is necessarily over (running jobs are in memory)
        stored_job(&st, &p, &b.job_id).await?;
        return Ok(Json(json!({"job_id": b.job_id, "message": "Job already finished"})));
    };
    if job.status().is_final() {
        return Ok(Json(json!({"job_id": job.id, "message": "Job already finished"})));
    }
    job.cancel.cancel();
    Ok(Json(json!({"job_id": job.id, "message": "Job cancelled successfully"})))
}

#[derive(Deserialize)]
struct PendingQuery {
    flow_id: Option<String>,
}

/// With `flow_id` (Langflow's shape): the caller's pending human-input requests of that flow (suspended
/// jobs, also from before a restart). Without: `{jobs: [...]}`, the caller's unfinished workflow jobs.
async fn pending_jobs(State(st): State<AppState>, ExecAuth(p): ExecAuth, Query(q): Query<PendingQuery>) -> ApiResult<Json<Value>> {
    if let Some(flow_id) = q.flow_id.filter(|f| !f.is_empty()) {
        return Ok(Json(Value::Array(crate::hitl::pending(&st, &p.user_id, Some(&flow_id)).await?)));
    }
    let jobs: Vec<Value> = st.jobs.pending(&p.user_id).iter().filter(|j| j.kind == JobKind::Workflow).map(|j| json!({"job_id": j.id, "flow_id": j.flow_id, "status": j.status().as_str()})).collect();
    Ok(Json(json!({"jobs": jobs})))
}

async fn resume_job(State(st): State<AppState>, ExecAuth(p): ExecAuth, Path(id): Path<String>, ApiJson(b): ApiJson<crate::hitl::ResumeBody>) -> ApiResult<Json<Value>> {
    Ok(Json(crate::hitl::resume(&st, &p.user_id, &id, b).await?))
}

#[derive(Deserialize)]
struct EventsQuery {
    stream_protocol: Option<String>,
    last_event_id: Option<u64>,
}

async fn job_events(State(st): State<AppState>, ExecAuth(p): ExecAuth, Path(id): Path<String>, Query(q): Query<EventsQuery>, headers: HeaderMap) -> ApiResult<Response> {
    let protocol = q.stream_protocol.unwrap_or_else(|| "langflow".into());
    if !PROTOCOLS.contains(&protocol.as_str()) {
        return Err(ApiError::with_detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": format!("unknown stream_protocol '{protocol}'"), "code": "UNKNOWN_STREAM_PROTOCOL", "available": PROTOCOLS}),
        ));
    }
    let last = headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok()).or(q.last_event_id).unwrap_or(0);
    if let Some(job) = st.jobs.get_owned(&id, &p.user_id) {
        if protocol == "agui" {
            // AG-UI translation is stateful: it always starts from the beginning of the live log
            let framer = framer_for(&protocol, &job, false, 0);
            return Ok(exec::stream_response("text/event-stream", exec::framed_body(job.log.clone(), 0, framer, None)));
        }
        // a resumed job: events before the pause come from the database, then the live log
        if last < job.seq_base {
            let stored = st.store.list_job_events(&job.id, last as i64).await?;
            let prefix: String = stored.iter().filter(|(seq, _)| (*seq as u64) <= job.seq_base).map(|(seq, v)| format!("id: {seq}\ndata: {v}\n\n")).collect();
            let framer = SseFramer { next_id: job.seq_base };
            return Ok(exec::stream_response("text/event-stream", exec::prefixed_body(prefix, job.log.clone(), 0, framer)));
        }
        let from = (last - job.seq_base) as usize;
        let framer = SseFramer { next_id: last };
        return Ok(exec::stream_response("text/event-stream", exec::framed_body(job.log.clone(), from, framer, None)));
    }
    let row = stored_job(&st, &p, &id).await?;
    if protocol == "agui" {
        return Err(ApiError::new(StatusCode::CONFLICT, "AG-UI replay is only available while the job is held in memory; use stream_protocol=langflow"));
    }
    let events = st.store.list_job_events(&row.job_id, last as i64).await?;
    let text: String = events.iter().map(|(seq, v)| format!("id: {seq}\ndata: {v}\n\n")).collect();
    Ok(exec::stream_response("text/event-stream", axum::body::Body::from(text)))
}
