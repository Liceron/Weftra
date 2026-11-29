//! Anonymous playground builds of PUBLIC flows (`/api/v1/build_public_tmp/*`) and the live
//! `/api/v1/webhook-events/{flow}` SSE stream of webhook-triggered runs.

use std::convert::Infallible;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;

use crate::auth::{cookies, ExecAuth};
use crate::error::{ApiError, ApiResult};
use crate::exec::{self, ExecMode, NdjsonFramer, RunInput};
use crate::jobs::{Job, JobKind};
use crate::routes::both;
use crate::state::AppState;

/// Anonymous client cookie of the shareable playground.
pub const CLIENT_COOKIE: &str = "client_id";
/// Idle time after which the webhook stream sends a heartbeat.
const HEARTBEAT: Duration = Duration::from_secs(30);

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/build_public_tmp/{id}/flow", post(start_public_build));
    let r = both(r, "/api/v1/build_public_tmp/{id}/events", get(public_build_events));
    let r = both(r, "/api/v2/workflows/public", post(public_workflow));
    both(r, "/api/v1/webhook-events/{flow}", get(webhook_events))
}

#[derive(Debug, Deserialize, Default)]
struct PublicBody {
    #[serde(default)]
    inputs: Option<PublicInputs>,
}

#[derive(Debug, Deserialize, Default)]
struct PublicInputs {
    #[serde(default)]
    input_value: Option<String>,
    #[serde(default)]
    session: Option<String>,
}

/// The anonymous playground client of a request (cookie `client_id`).
pub(crate) fn client_id(headers: &HeaderMap) -> Option<String> {
    // only ids this server issues (UUIDs): a chosen value could match an owner's own session prefix
    cookies::read(headers, CLIENT_COOKIE).and_then(|c| uuid::Uuid::parse_str(&c).ok()).map(|u| u.to_string())
}

/// Build the stored graph of a PUBLIC flow as its owner. The session id is namespaced by the anonymous
/// `client_id` cookie (set when absent); the request cannot replace the graph. 10 starts per minute per client.
async fn start_public_build(State(st): State<AppState>, Path(flow_id): Path<String>, req: Request) -> ApiResult<Response> {
    let addr = crate::auth::client_addr(req.extensions()).map(|a| format!("public-ip:{}", a.ip()));
    let headers = req.headers().clone();
    let body: Bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024).await.map_err(|_| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"))?;
    let flow = st.store.get_flow_global(&flow_id).await?.ok_or_else(|| ApiError::not_found("Flow not found"))?;
    if flow.access_type != "PUBLIC" {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "Flow is not public"));
    }
    let (client, fresh) = match client_id(&headers) {
        Some(c) => (c, false),
        None => (uuid::Uuid::new_v4().to_string(), true),
    };
    // per client cookie and per address (a client without the cookie gets a fresh id every time)
    let keys: Vec<String> = std::iter::once(format!("public:{client}")).chain(addr).collect();
    if keys.iter().any(|k| st.public_limiter.blocked(k)) {
        return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "Too many builds. Try again later."));
    }
    for k in &keys {
        st.public_limiter.fail(k);
    }
    let b: PublicBody = crate::extract::optional_json(&body)?;
    let inputs = b.inputs.unwrap_or_default();
    let data = exec::flow_graph(&flow, None)?;
    let session = format!("{client}_{}", inputs.session.filter(|s| !s.is_empty()).unwrap_or_else(|| flow.id.clone()));
    let input = RunInput { input_value: inputs.input_value, output_type: "any".into(), session_id: Some(session.clone()), ..RunInput::default() };
    let job = Job::new(&flow.id, &flow.user_id, &session, JobKind::Build);
    st.jobs.insert(job.clone());
    if st.public_jobs.len() > 1000 {
        // the job registry evicts finished jobs; forget their public readers too
        st.public_jobs.retain(|id, _| st.jobs.get(id).is_some());
    }
    st.public_jobs.insert(job.id.clone(), client.clone());
    exec::spawn_run(&st, job.clone(), flow.id.clone(), data, input, ExecMode::Build);
    let mut r = Json(json!({"job_id": job.id})).into_response();
    if fresh {
        if let Ok(v) = HeaderValue::from_str(&format!("{CLIENT_COOKIE}={client}; Path=/; SameSite=Lax; HttpOnly; Max-Age=31536000")) {
            r.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    Ok(r)
}

/// Rate-limit an anonymous start (10 per minute per client cookie and per address); returns the client
/// id and whether it is new (cookie to set).
fn admit_public(st: &AppState, headers: &HeaderMap, addr: Option<String>) -> ApiResult<(String, bool)> {
    let (client, fresh) = match client_id(headers) {
        Some(c) => (c, false),
        None => (uuid::Uuid::new_v4().to_string(), true),
    };
    let keys: Vec<String> = std::iter::once(format!("public:{client}")).chain(addr).collect();
    if keys.iter().any(|k| st.public_limiter.blocked(k)) {
        return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "Too many builds. Try again later."));
    }
    for k in &keys {
        st.public_limiter.fail(k);
    }
    Ok((client, fresh))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicWorkflow {
    flow_id: String,
    #[serde(default)]
    input_value: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    stream_protocol: Option<String>,
}

/// `POST /api/v2/workflows/public` (stream only): a PUBLIC flow run anonymously as its owner, events in
/// the v2 langflow SSE protocol. Sessions are namespaced by the `client_id` cookie; rate limited like
/// `build_public_tmp`; the request cannot replace the graph or pass tweaks.
async fn public_workflow(State(st): State<AppState>, req: Request) -> ApiResult<Response> {
    let addr = crate::auth::client_addr(req.extensions()).map(|a| format!("public-ip:{}", a.ip()));
    let headers = req.headers().clone();
    let body: Bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024).await.map_err(|_| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"))?;
    let b: PublicWorkflow = serde_json::from_slice(&body).map_err(|e| ApiError::unprocessable(format!("invalid request body: {e}")))?;
    if b.mode.as_deref().is_some_and(|m| m != "stream") {
        return Err(ApiError::unprocessable("public workflows only support mode=stream"));
    }
    if b.stream_protocol.as_deref().is_some_and(|p| p != "langflow") {
        return Err(ApiError::unprocessable("public workflows only support stream_protocol=langflow"));
    }
    let flow = st.store.get_flow_global(&b.flow_id).await?.ok_or_else(|| ApiError::not_found("Flow not found"))?;
    if flow.access_type != "PUBLIC" {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "Flow is not public"));
    }
    let (client, fresh) = admit_public(&st, &headers, addr)?;
    let data = exec::flow_graph(&flow, None)?;
    let session = format!("{client}_{}", b.session_id.filter(|s| !s.is_empty()).unwrap_or_else(|| flow.id.clone()));
    let input = RunInput { input_value: b.input_value, input_type: "any".into(), output_type: "any".into(), session_id: Some(session.clone()), ..RunInput::default() };
    let job = Job::new(&flow.id, &flow.user_id, &session, JobKind::Workflow);
    let opts = crate::sink::SinkOptions { outputs: Some(false), ..crate::sink::SinkOptions::default() };
    exec::spawn_run_with(&st, job.clone(), flow.id.clone(), data, input, ExecMode::Run, opts);
    let mut r = exec::stream_response("text/event-stream", exec::framed_body(job.log.clone(), 0, exec::SseFramer { next_id: 0 }, Some(job.cancel.clone())));
    if fresh {
        if let Ok(v) = HeaderValue::from_str(&format!("{CLIENT_COOKIE}={client}; Path=/; SameSite=Lax; HttpOnly; Max-Age=31536000")) {
            r.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    Ok(r)
}

/// NDJSON events of a public build, for the client that started it.
async fn public_build_events(State(st): State<AppState>, Path(job_id): Path<String>, headers: HeaderMap) -> ApiResult<Response> {
    let owner = st.public_jobs.get(&job_id).map(|c| c.clone()).ok_or_else(|| ApiError::not_found("Job not found"))?;
    if client_id(&headers).as_deref() != Some(owner.as_str()) {
        return Err(ApiError::not_found("Job not found"));
    }
    let job = st.jobs.get(&job_id).ok_or_else(|| ApiError::not_found("Job not found"))?;
    Ok(exec::stream_response("application/x-ndjson", exec::framed_body(job.log.clone(), 0, NdjsonFramer, None)))
}

fn sse_frame(event: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

/// Live events of webhook-triggered runs of a flow of the caller: `connected` first, then every build
/// event, a `heartbeat` after 30 s of silence. A subscriber that falls more than 100 events behind loses
/// the oldest ones (logged).
async fn webhook_events(State(st): State<AppState>, ExecAuth(p): ExecAuth, Path(flow): Path<String>) -> ApiResult<Response> {
    let f = st.store.find_flow(&flow).await?.filter(|f| f.user_id == p.user_id).ok_or_else(|| ApiError::not_found("Flow not found"))?;
    let mut rx = st.webhook_subscribe(&f.id);
    let first = sse_frame("connected", &json!({"flow_id": f.id, "flow_name": f.name}));
    let flow_id = f.id.clone();
    let stream = async_stream::stream! {
        yield Ok::<Bytes, Infallible>(first);
        loop {
            match tokio::time::timeout(HEARTBEAT, rx.recv()).await {
                Ok(Ok(ev)) => {
                    let v = ev.to_value();
                    yield Ok(sse_frame(ev.name(), v.get("data").unwrap_or(&Value::Null)));
                }
                Ok(Err(RecvError::Lagged(n))) => tracing::warn!("webhook-events subscriber of flow {flow_id} dropped {n} events (queue full)"),
                Ok(Err(RecvError::Closed)) => break,
                Err(_) => yield Ok(sse_frame("heartbeat", &json!({"timestamp": chrono::Utc::now().timestamp()}))),
            }
        }
    };
    Ok(exec::stream_response("text/event-stream", Body::from_stream(stream)))
}
