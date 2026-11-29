//! `/api/v1/run`, `/api/v1/webhook` and the editor build endpoints `/api/v1/build`.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use weftra_core::tweaks::tweaks_from_value;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{ExecAuth, Principal, WebhookAuth};
use crate::error::{ApiError, ApiResult};
use crate::exec::{self, ExecMode, NdjsonFramer, RunInput, RunStreamFramer};
use crate::jobs::{Job, JobKind};
use crate::model::Flow;
use crate::sink::SinkOptions;
use crate::routes::both;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/run/{id}", post(run_flow));
    let r = both(r, "/api/v1/webhook/{id}", post(webhook));
    let r = both(r, "/api/v1/build/{id}/flow", post(start_build));
    let r = both(r, "/api/v1/build/{id}/events", get(build_events));
    both(r, "/api/v1/build/{id}/cancel", post(cancel_build))
}

/// A flow by id or (globally unique) endpoint name that the caller may run: their own, or a PUBLIC one
/// (which then runs as its owner). Anything else answers 404.
pub(crate) async fn find_runnable(st: &AppState, p: &Principal, id_or_name: &str) -> ApiResult<Flow> {
    st.store
        .find_flow(id_or_name)
        .await?
        .filter(|f| f.user_id == p.user_id || f.access_type == "PUBLIC")
        .ok_or_else(|| ApiError::not_found(format!("Flow identifier {id_or_name} not found")))
}

/// [`find_runnable`] without the graph JSON (`data` may be `None`): for callers that take the graph from
/// [`exec::stored_graph`], which parses it once per flow version.
pub(crate) async fn find_runnable_head(st: &AppState, p: &Principal, id_or_name: &str) -> ApiResult<Flow> {
    st.store
        .find_flow_head(id_or_name)
        .await?
        .filter(|f| f.user_id == p.user_id || f.access_type == "PUBLIC")
        .ok_or_else(|| ApiError::not_found(format!("Flow identifier {id_or_name} not found")))
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|v| !v.is_empty())
}

#[derive(Debug, Deserialize)]
struct RunBody {
    #[serde(default)]
    input_value: Option<String>,
    #[serde(default = "chat")]
    input_type: String,
    #[serde(default = "chat")]
    output_type: String,
    #[serde(default)]
    output_component: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    tweaks: Option<Value>,
}

fn chat() -> String {
    "chat".into()
}

const INPUT_TYPES: &[&str] = &["chat", "text", "json", "any"];
const OUTPUT_TYPES: &[&str] = &["chat", "text", "json", "any", "debug"];

fn parse_body(body: &Bytes) -> ApiResult<RunBody> {
    let b: RunBody = if body.iter().all(u8::is_ascii_whitespace) {
        serde_json::from_value(json!({})).map_err(|e| ApiError::internal(e.to_string()))?
    } else {
        serde_json::from_slice(body).map_err(|e| ApiError::unprocessable(format!("invalid request body: {e}")))?
    };
    if !INPUT_TYPES.contains(&b.input_type.as_str()) {
        return Err(ApiError::unprocessable("input_type must be one of chat, text, json, any"));
    }
    if !OUTPUT_TYPES.contains(&b.output_type.as_str()) {
        return Err(ApiError::unprocessable("output_type must be one of chat, text, json, any, debug"));
    }
    Ok(b)
}

#[derive(Deserialize, Default)]
struct StreamQuery {
    #[serde(default)]
    stream: bool,
}

async fn run_flow(State(st): State<AppState>, Path(id): Path<String>, Query(q): Query<StreamQuery>, ExecAuth(p): ExecAuth, headers: HeaderMap, body: Bytes) -> ApiResult<Response> {
    let flow = find_runnable_head(&st, &p, &id).await?;
    let b = parse_body(&body)?;
    let data = exec::stored_graph(&st, &flow).await?;
    let session = non_empty(b.session_id.clone()).unwrap_or_else(|| flow.id.clone());
    let input = RunInput {
        input_value: b.input_value,
        input_type: b.input_type,
        output_type: b.output_type,
        output_component: non_empty(b.output_component),
        session_id: Some(session.clone()),
        tweaks: b.tweaks.as_ref().map(tweaks_from_value).unwrap_or_default(),
        request_variables: exec::global_vars(&headers),
        ..RunInput::default()
    };
    if q.stream {
        let job = Job::new(&flow.id, &flow.user_id, &session, JobKind::Workflow);
        exec::spawn_run(&st, job.clone(), flow.id.clone(), data, input, ExecMode::Run);
        let body = exec::framed_body(job.log.clone(), 0, RunStreamFramer { session_id: session, saw_error: false }, Some(job.cancel.clone()));
        return Ok(exec::stream_response("text/event-stream", body));
    }
    let resp = exec::run_to_end(&st, &flow, data, input).await?;
    Ok(Json(resp).into_response())
}

async fn webhook(State(st): State<AppState>, Path(id): Path<String>, WebhookAuth(p): WebhookAuth, headers: HeaderMap, body: Bytes) -> ApiResult<(StatusCode, Json<Value>)> {
    let flow = find_runnable_head(&st, &p, &id).await?;
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(ApiError::bad_request("Request body is empty. Send the payload as the request body."));
    }
    let data = exec::stored_graph(&st, &flow).await?;
    let payload = String::from_utf8_lossy(&body).into_owned();
    let mut tweaks = weftra_core::tweaks::Tweaks::new();
    for n in &data.nodes {
        if n.component_type() == "Webhook" || n.id.starts_with("Webhook-") {
            tweaks.entry(n.id.clone()).or_default().insert("data".into(), Value::String(payload.clone()));
        }
    }
    let session = flow.id.clone();
    let input = RunInput { input_type: "any".into(), output_type: "any".into(), session_id: Some(session.clone()), tweaks, request_variables: exec::global_vars(&headers), ..RunInput::default() };
    let job = Job::new_unrecorded(&flow.id, &flow.user_id, &session);
    let opts = SinkOptions { tap: st.webhook_tap(&flow.id), ..SinkOptions::default() };
    exec::spawn_run_with(&st, job, flow.id.clone(), data, input, ExecMode::Run, opts);
    Ok((StatusCode::ACCEPTED, Json(json!({"message": "Task started in the background", "status": "in progress"}))))
}

// ---- editor build ----------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
struct BuildQuery {
    start_component_id: Option<String>,
    stop_component_id: Option<String>,
    event_delivery: Option<String>,
    #[allow(dead_code)]
    log_builds: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
struct BuildBody {
    #[serde(default)]
    inputs: Option<BuildInputs>,
    #[serde(default)]
    data: Option<Value>,
}

#[derive(Debug, Deserialize, Default)]
struct BuildInputs {
    #[serde(default)]
    input_value: Option<String>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    components: Vec<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

async fn start_build(State(st): State<AppState>, p: Principal, Path(id): Path<String>, Query(q): Query<BuildQuery>, headers: HeaderMap, body: Bytes) -> ApiResult<Response> {
    let flow = st.store.get_flow(&p.user_id, &id).await?.ok_or_else(|| ApiError::not_found("Flow not found"))?;
    let b: BuildBody = if body.iter().all(u8::is_ascii_whitespace) { BuildBody::default() } else { serde_json::from_slice(&body).map_err(|e| ApiError::unprocessable(format!("invalid request body: {e}")))? };
    let data = exec::flow_graph(&flow, b.data)?;
    let inputs = b.inputs.unwrap_or_default();
    let session = non_empty(inputs.session.clone()).unwrap_or_else(|| flow.id.clone());
    let input = RunInput {
        input_value: inputs.input_value,
        input_type: inputs.kind.filter(|k| INPUT_TYPES.contains(&k.as_str())).unwrap_or_else(chat),
        output_type: "any".into(),
        input_components: inputs.components,
        session_id: Some(session.clone()),
        start_component_id: non_empty(q.start_component_id),
        stop_component_id: non_empty(q.stop_component_id),
        request_variables: exec::global_vars(&headers),
        ..RunInput::default()
    };
    let job = Job::new(&flow.id, &flow.user_id, &session, JobKind::Build);
    st.jobs.insert(job.clone());
    exec::spawn_run(&st, job.clone(), flow.id.clone(), data, input, ExecMode::Build);
    if q.event_delivery.as_deref() == Some("direct") {
        let body = exec::framed_body(job.log.clone(), 0, NdjsonFramer, Some(job.cancel.clone()));
        let mut r = exec::stream_response("application/x-ndjson", body);
        if let Ok(v) = HeaderValue::from_str(&job.id) {
            r.headers_mut().insert("x-job-id", v);
        }
        return Ok(r);
    }
    Ok(Json(json!({"job_id": job.id})).into_response())
}

#[derive(Debug, Deserialize, Default)]
struct EventsQuery {
    event_delivery: Option<String>,
}

fn job_of(st: &AppState, p: &Principal, id: &str) -> ApiResult<Arc<Job>> {
    st.jobs.get_owned(id, &p.user_id).ok_or_else(|| ApiError::not_found("Job not found"))
}

async fn build_events(State(st): State<AppState>, p: Principal, Path(id): Path<String>, Query(q): Query<EventsQuery>) -> ApiResult<Response> {
    let job = job_of(&st, &p, &id)?;
    if q.event_delivery.as_deref() == Some("polling") {
        let from = job.poll_cursor.load(Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(30), job.log.wait_for(from)).await.ok();
        let events = job.log.since(from);
        job.poll_cursor.store(from + events.len(), Ordering::SeqCst);
        let text: String = events.iter().map(|e| format!("{}\n", exec::v1_event(e).to_value())).collect();
        return Ok(exec::stream_response("application/x-ndjson", axum::body::Body::from(text)));
    }
    let body = exec::framed_body(job.log.clone(), 0, NdjsonFramer, None);
    Ok(exec::stream_response("application/x-ndjson", body))
}

async fn cancel_build(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let job = job_of(&st, &p, &id)?;
    if job.log.is_done() {
        return Ok(Json(json!({"success": false, "message": "Job already finished"})));
    }
    job.cancel.cancel();
    Ok(Json(json!({"success": true, "message": "Job cancelled successfully"})))
}
