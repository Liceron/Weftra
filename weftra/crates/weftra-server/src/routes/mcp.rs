//! MCP exposure: the caller's flows marked `mcp_enabled` as tools over a small local JSON-RPC 2.0
//! implementation, on two transports:
//!
//! * Streamable HTTP (POST only, no server-initiated stream): `POST /api/v1/mcp/streamable`;
//! * legacy SSE: `GET /api/v1/mcp/sse` opens `text/event-stream` whose first event is
//!   `event: endpoint` with `/api/v1/mcp/?session_id=<uuid>`; `POST /api/v1/mcp/?session_id=` takes a
//!   JSON-RPC message (202) and the response arrives on the stream as `event: message`.
//!
//! Per-project servers (`/api/v1/mcp/project/{id}`, `/sse`, `/streamable`, POST messages) expose only
//! that project's MCP-enabled flows; `GET` lists the project's tools and `PATCH` updates them in bulk.
//! Tool calls run through the server run path (messages, build logs and default fields as for `/run`).
//! Supported methods: `initialize`, `ping`, `tools/list`, `tools/call`, `notifications/*`.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use nexura_core::Tool;
use weftra_core::graph::INPUT_TYPES;
use weftra_core::tools::{snake_name, FlowTool};
use weftra_core::tweaks::Tweaks;
use weftra_core::wire::{FlowData, FlowDoc, Maybe, NodeKind};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::auth::{ExecAuth, Principal};
use crate::error::{ApiError, ApiResult};
use crate::exec::{self, RunInput};
use crate::extract::ApiJson;
use crate::model::{Flow, FlowPatch, FlowQuery, FolderPatch};
use crate::routes::both;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/mcp/streamable", post(streamable_global).get(listen_global).delete(end_global).head(ok));
    let r = both(r, "/api/v1/mcp/sse", get(sse_global).head(ok));
    let r = both(r, "/api/v1/mcp", post(messages_global).head(ok));
    let r = both(r, "/api/v1/mcp/project/{id}", get(project_tools).patch(project_settings).post(messages_project).head(ok));
    let r = both(r, "/api/v1/mcp/project/{id}/sse", get(sse_project).head(ok));
    both(r, "/api/v1/mcp/project/{id}/streamable", post(streamable_project).get(listen_project).delete(end_project).head(ok))
}

/// Header carrying the Streamable HTTP session (issued on `initialize`).
const SESSION_HEADER: &str = "mcp-session-id";

/// The Streamable HTTP session named by the request: `Ok(None)` without the header, an error response
/// for an unknown session or one of another user / project (404, so the client re-initializes).
fn http_session(st: &AppState, p: &Principal, project: Option<&str>, headers: &axum::http::HeaderMap) -> Result<Option<String>, UnknownSession> {
    let Some(id) = headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()).map(str::to_owned) else { return Ok(None) };
    match st.mcp_http_sessions.get(&id) {
        Some(s) if s.0 == p.user_id && s.1.as_deref() == project => Ok(Some(id)),
        _ => Err(UnknownSession),
    }
}

/// The request named a session this server does not know (for this caller and scope).
struct UnknownSession;

impl IntoResponse for UnknownSession {
    fn into_response(self) -> Response {
        (StatusCode::NOT_FOUND, Json(rpc_error(Value::Null, -32001, "Session not found"))).into_response()
    }
}

fn is_initialize(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).ok().is_some_and(|v| v.get("method").and_then(Value::as_str) == Some("initialize"))
}

/// The SSE stream of a session: `notifications/tools/list_changed` when the caller's MCP tools change
/// (checked every 5 s), keep-alive comments otherwise. 405 without a session.
async fn listen(st: AppState, p: Principal, project: Option<String>, headers: axum::http::HeaderMap) -> Response {
    let id = match http_session(&st, &p, project.as_deref(), &headers) {
        Ok(Some(id)) => id,
        Ok(None) => return no_stream().await,
        Err(r) => return r.into_response(),
    };
    let names = |tools: Vec<ExposedTool>| tools.into_iter().map(|t| format!("{}:{}", t.name, t.description)).collect::<Vec<_>>();
    let mut last = names(exposed_tools(&st, &p, project.as_deref()).await.unwrap_or_default());
    let stream = async_stream::stream! {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            if !st.mcp_http_sessions.contains_key(&id) {
                break;
            }
            let now = names(exposed_tools(&st, &p, project.as_deref()).await.unwrap_or_default());
            if now != last {
                last = now;
                yield Ok::<Bytes, Infallible>(Bytes::from(format!("event: message\ndata: {}\n\n", json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}))));
            } else {
                yield Ok(Bytes::from_static(b": keep-alive\n\n"));
            }
        }
    };
    exec::stream_response("text/event-stream", Body::from_stream(stream))
}

async fn listen_global(State(st): State<AppState>, ExecAuth(p): ExecAuth, headers: axum::http::HeaderMap) -> Response {
    listen(st, p, None, headers).await
}

async fn listen_project(State(st): State<AppState>, ExecAuth(p): ExecAuth, Path(id): Path<String>, headers: axum::http::HeaderMap) -> ApiResult<Response> {
    mcp_project(&st, &p, &id).await?;
    Ok(listen(st, p, Some(id), headers).await)
}

/// `DELETE` ends the session named by `Mcp-Session-Id`.
fn end(st: &AppState, p: &Principal, project: Option<&str>, headers: &axum::http::HeaderMap) -> Response {
    match http_session(st, p, project, headers) {
        Ok(Some(id)) => {
            st.mcp_http_sessions.remove(&id);
            StatusCode::OK.into_response()
        }
        Ok(None) => (StatusCode::BAD_REQUEST, Json(rpc_error(Value::Null, -32600, "Mcp-Session-Id header is required"))).into_response(),
        Err(r) => r.into_response(),
    }
}

async fn end_global(State(st): State<AppState>, ExecAuth(p): ExecAuth, headers: axum::http::HeaderMap) -> Response {
    end(&st, &p, None, &headers)
}

async fn end_project(State(st): State<AppState>, ExecAuth(p): ExecAuth, Path(id): Path<String>, headers: axum::http::HeaderMap) -> ApiResult<Response> {
    mcp_project(&st, &p, &id).await?;
    Ok(end(&st, &p, Some(&id), &headers))
}

const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_TOOL_NAME: usize = 46;

async fn ok() -> StatusCode {
    StatusCode::OK
}

/// Server-initiated streams are not offered on the Streamable HTTP endpoint.
async fn no_stream() -> Response {
    let mut r = StatusCode::METHOD_NOT_ALLOWED.into_response();
    r.headers_mut().insert(header::ALLOW, HeaderValue::from_static("POST"));
    r
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// Which property of the tool arguments sets which node field.
struct ArgMap {
    property: String,
    node_id: String,
    field: String,
}

struct ExposedTool {
    name: String,
    description: String,
    schema: Value,
    flow: Flow,
    args: Vec<ArgMap>,
}

/// The argument mapping `FlowTool` derives its schema from: visible, non-advanced fields of the input nodes.
fn arg_map(data: &FlowData) -> Vec<ArgMap> {
    let mut seen: Vec<String> = vec!["input_value".into(), "session_id".into()];
    let mut out = vec![];
    for n in &data.nodes {
        let ty = n.component_type();
        let prefix = n.id.split('-').next().unwrap_or("");
        if n.kind() != NodeKind::Generic || !(INPUT_TYPES.contains(&ty.as_str()) || INPUT_TYPES.contains(&prefix)) {
            continue;
        }
        for (fname, f) in n.data.frontend().fields() {
            if fname == "code" || fname == "input_value" || fname == "session_id" || !f.show.is_true() || f.advanced.is_true() {
                continue;
            }
            let prop = if seen.contains(fname) { format!("{}__{}", n.id, fname) } else { fname.clone() };
            seen.push(prop.clone());
            out.push(ArgMap { property: prop, node_id: n.id.clone(), field: fname.clone() });
        }
    }
    out
}

/// One tool per MCP-enabled flow of the caller (optionally of one project). The same map serves
/// `tools/list` and `tools/call`.
async fn exposed_tools(st: &AppState, p: &Principal, project: Option<&str>) -> Result<Vec<ExposedTool>, String> {
    let q = FlowQuery { user_id: Some(p.user_id.clone()), folder_id: project.map(str::to_owned), mcp_enabled: Some(true), flows_only: true, ..FlowQuery::default() };
    let (flows, _) = st.store.list_flows(&q).await.map_err(|e| e.to_string())?;
    let mut used: Vec<String> = vec![];
    let mut out = vec![];
    for f in flows {
        let Some(data) = f.data.clone().and_then(|d| serde_json::from_value::<FlowData>(d).ok()) else {
            tracing::warn!("flow {} is MCP-enabled but has no valid graph; skipped", f.id);
            continue;
        };
        let mut base: String = snake_name(f.action_name.as_deref().filter(|n| !n.is_empty()).unwrap_or(&f.name)).chars().take(MAX_TOOL_NAME).collect();
        if base.is_empty() {
            base = "flow".into();
        }
        let mut name = base.clone();
        let mut n = 2;
        while used.contains(&name) {
            let suffix = format!("_{n}");
            name = format!("{}{suffix}", base.chars().take(MAX_TOOL_NAME - suffix.len()).collect::<String>());
            n += 1;
        }
        used.push(name.clone());
        let desc = f.action_description.clone().filter(|d| !d.is_empty()).or_else(|| f.description.clone().filter(|d| !d.is_empty())).unwrap_or_else(|| format!("Run the flow '{}'", f.name));
        let description = format!("{}: {desc}", f.id);
        let args = arg_map(&data);
        let mut doc = FlowDoc::from_graph(&f.name, data);
        doc.id = Maybe::Value(f.id.clone());
        // the schema is the one FlowTool advertises; calls go through the server run path below
        let spec = FlowTool::new(st.engine.clone(), Arc::new(doc), Some(&name), Some(&description)).spec();
        out.push(ExposedTool { name: spec.name, description: spec.description, schema: spec.parameters, flow: f, args });
    }
    Ok(out)
}

/// Run a tool as a normal (persisted) run of its flow and return its text output.
async fn call_tool(st: &AppState, t: &ExposedTool, arguments: Value) -> Result<String, String> {
    let Value::Object(mut args) = arguments else { return Err("tool arguments must be a JSON object".into()) };
    let input_value = match args.remove("input_value") {
        Some(Value::String(s)) => s,
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let session = args.remove("session_id").and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.is_empty()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut tweaks = Tweaks::new();
    for a in &t.args {
        if let Some(v) = args.remove(&a.property) {
            tweaks.entry(a.node_id.clone()).or_default().insert(a.field.clone(), v);
        }
    }
    if let Some((k, _)) = args.iter().next() {
        return Err(format!("unknown argument '{k}'"));
    }
    let detail = |e: ApiError| e.detail.as_str().map(str::to_owned).unwrap_or_else(|| e.detail.to_string());
    let data = exec::flow_graph(&t.flow, None).map_err(detail)?;
    let input = RunInput { input_value: Some(input_value), input_type: "any".into(), output_type: "any".into(), session_id: Some(session), tweaks, ..RunInput::default() };
    exec::run_to_end(st, &t.flow, data, input).await.map(|r| r.text()).map_err(detail)
}

/// Handle one JSON-RPC message; `None` for notifications and client responses.
async fn handle_message(st: &AppState, p: &Principal, project: Option<&str>, msg: Value) -> Option<Value> {
    let Some(obj) = msg.as_object() else { return Some(rpc_error(Value::Null, -32600, "Invalid Request")) };
    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return if obj.contains_key("result") || obj.contains_key("error") { None } else { Some(rpc_error(id.unwrap_or(Value::Null), -32600, "Invalid Request")) };
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return id.map(|id| rpc_error(id, -32600, "Invalid Request: jsonrpc must be \"2.0\""));
    }
    let id = id?; // no id: notification
    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let version = SUPPORTED_VERSIONS.iter().find(|v| **v == requested).copied().unwrap_or(SUPPORTED_VERSIONS[0]);
            rpc_result(id, json!({"protocolVersion": version, "capabilities": {"tools": {"listChanged": false}}, "serverInfo": {"name": "weftra", "version": env!("CARGO_PKG_VERSION")}}))
        }
        "ping" => rpc_result(id, json!({})),
        "tools/list" => match exposed_tools(st, p, project).await {
            Ok(tools) => rpc_result(id, json!({"tools": tools.iter().map(|t| json!({"name": t.name, "description": t.description, "inputSchema": t.schema})).collect::<Vec<_>>()})),
            Err(e) => {
                tracing::error!("mcp tools/list failed: {e}");
                rpc_error(id, -32603, "Internal error")
            }
        },
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else { return Some(rpc_error(id, -32602, "Invalid params: 'name' is required")) };
            let arguments = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(a @ Value::Object(_)) => a.clone(),
                Some(_) => return Some(rpc_error(id, -32602, "Invalid params: 'arguments' must be an object")),
            };
            let tools = match exposed_tools(st, p, project).await {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!("mcp tools/call failed: {e}");
                    return Some(rpc_error(id, -32603, "Internal error"));
                }
            };
            let Some(t) = tools.iter().find(|t| t.name == name) else { return Some(rpc_error(id, -32602, &format!("Unknown tool: {name}"))) };
            match call_tool(st, t, arguments).await {
                Ok(text) => rpc_result(id, json!({"content": [{"type": "text", "text": text}], "isError": false})),
                Err(e) => rpc_result(id, json!({"content": [{"type": "text", "text": e}], "isError": true})),
            }
        }
        m if m.starts_with("notifications/") => return None,
        _ => rpc_error(id, -32601, "Method not found"),
    })
}

/// Responses to a single message or a batch (`None` when nothing needs an answer).
async fn dispatch(st: &AppState, p: &Principal, project: Option<&str>, body: &[u8]) -> Result<Option<Value>, Value> {
    let parsed: Value = serde_json::from_slice(body).map_err(|_| rpc_error(Value::Null, -32700, "Parse error"))?;
    match parsed {
        Value::Array(items) => {
            if items.is_empty() {
                return Err(rpc_error(Value::Null, -32600, "Invalid Request: empty batch"));
            }
            let mut out = vec![];
            for item in items {
                if let Some(r) = handle_message(st, p, project, item).await {
                    out.push(r);
                }
            }
            Ok((!out.is_empty()).then_some(Value::Array(out)))
        }
        single => Ok(handle_message(st, p, project, single).await),
    }
}

/// One Streamable HTTP POST. `initialize` issues an `Mcp-Session-Id`; later requests may carry it (an
/// unknown or foreign session answers 404). Requests without the header are still served (stateless).
async fn streamable(st: &AppState, p: &Principal, project: Option<&str>, headers: &axum::http::HeaderMap, body: &[u8]) -> Response {
    if let Err(r) = http_session(st, p, project, headers) {
        return r.into_response();
    }
    let init = is_initialize(body);
    let mut resp = match dispatch(st, p, project, body).await {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => StatusCode::ACCEPTED.into_response(),
        Err(e) => return (StatusCode::BAD_REQUEST, Json(e)).into_response(),
    };
    if init {
        if st.mcp_http_sessions.len() > 10_000 {
            st.mcp_http_sessions.clear();
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        st.mcp_http_sessions.insert(id.clone(), (p.user_id.clone(), project.map(str::to_owned)));
        if let Ok(v) = HeaderValue::from_str(&id) {
            resp.headers_mut().insert(SESSION_HEADER, v);
        }
    }
    resp
}

async fn streamable_global(State(st): State<AppState>, ExecAuth(p): ExecAuth, headers: axum::http::HeaderMap, body: Bytes) -> Response {
    streamable(&st, &p, None, &headers, &body).await
}

/// The caller's project (404 for anyone else).
async fn project_of(st: &AppState, p: &Principal, id: &str) -> ApiResult<crate::model::Folder> {
    st.store.get_folder(&p.user_id, id).await?.ok_or_else(|| ApiError::not_found("Project not found"))
}

/// The project whose MCP server is being used: `auth_settings.auth_type = "apikey"` requires real
/// credentials (an auto-login caller without any is refused).
async fn mcp_project(st: &AppState, p: &Principal, id: &str) -> ApiResult<crate::model::Folder> {
    let f = project_of(st, p, id).await?;
    let needs_key = f.auth_settings.as_ref().and_then(|a| a.get("auth_type")).and_then(Value::as_str) == Some("apikey");
    if needs_key && p.via == crate::auth::Via::AutoLogin {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "An API key must be passed as query or header"));
    }
    Ok(f)
}

async fn streamable_project(State(st): State<AppState>, ExecAuth(p): ExecAuth, Path(id): Path<String>, headers: axum::http::HeaderMap, body: Bytes) -> ApiResult<Response> {
    mcp_project(&st, &p, &id).await?;
    Ok(streamable(&st, &p, Some(&id), &headers, &body).await)
}

// ---- legacy SSE transport ------------------------------------------------------------------------

/// An open SSE session: owner, project scope and the stream's sender.
pub struct McpSession {
    user_id: String,
    project: Option<String>,
    tx: mpsc::UnboundedSender<Value>,
}

/// Removes the session when the stream is dropped (client went away).
struct SessionGuard {
    st: AppState,
    id: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.st.mcp_sessions.remove(&self.id);
    }
}

fn open_sse(st: &AppState, p: &Principal, project: Option<String>, endpoint: String) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    st.mcp_sessions.insert(id.clone(), McpSession { user_id: p.user_id.clone(), project, tx });
    let guard = SessionGuard { st: st.clone(), id: id.clone() };
    let first = format!("event: endpoint\ndata: {endpoint}?session_id={id}\n\n");
    let stream = async_stream::stream! {
        let _guard = guard;
        yield Ok::<Bytes, Infallible>(Bytes::from(first));
        while let Some(msg) = rx.recv().await {
            yield Ok(Bytes::from(format!("event: message\ndata: {msg}\n\n")));
        }
    };
    exec::stream_response("text/event-stream", Body::from_stream(stream))
}

async fn sse_global(State(st): State<AppState>, ExecAuth(p): ExecAuth) -> Response {
    open_sse(&st, &p, None, "/api/v1/mcp/".into())
}

async fn sse_project(State(st): State<AppState>, ExecAuth(p): ExecAuth, Path(id): Path<String>) -> ApiResult<Response> {
    mcp_project(&st, &p, &id).await?;
    Ok(open_sse(&st, &p, Some(id.clone()), format!("/api/v1/mcp/project/{id}/")))
}

#[derive(Deserialize)]
struct SessionQuery {
    session_id: Option<String>,
}

async fn post_to_session(st: &AppState, p: &Principal, project: Option<&str>, session: Option<String>, body: &[u8]) -> ApiResult<StatusCode> {
    let sid = session.ok_or_else(|| ApiError::bad_request("session_id is required"))?;
    let tx = {
        let s = st.mcp_sessions.get(&sid).filter(|s| s.user_id == p.user_id && s.project.as_deref() == project).ok_or_else(|| ApiError::not_found("Could not find session"))?;
        s.tx.clone()
    };
    let reply = match dispatch(st, p, project, body).await {
        Ok(r) => r,
        Err(e) => Some(e),
    };
    if let Some(r) = reply {
        let _ = tx.send(r);
    }
    Ok(StatusCode::ACCEPTED)
}

async fn messages_global(State(st): State<AppState>, ExecAuth(p): ExecAuth, Query(q): Query<SessionQuery>, body: Bytes) -> ApiResult<StatusCode> {
    post_to_session(&st, &p, None, q.session_id, &body).await
}

async fn messages_project(State(st): State<AppState>, ExecAuth(p): ExecAuth, Path(id): Path<String>, Query(q): Query<SessionQuery>, body: Bytes) -> ApiResult<StatusCode> {
    mcp_project(&st, &p, &id).await?;
    post_to_session(&st, &p, Some(&id), q.session_id, &body).await
}

// ---- per-project settings ------------------------------------------------------------------------

#[derive(Deserialize)]
struct ToolsQuery {
    mcp_enabled: Option<bool>,
}

/// `{tools: [{id, name, description, action_name, action_description, mcp_enabled, input_schema}], auth_settings, server_name}`.
async fn project_tools(State(st): State<AppState>, ExecAuth(p): ExecAuth, Path(id): Path<String>, Query(q): Query<ToolsQuery>) -> ApiResult<Json<Value>> {
    let folder = project_of(&st, &p, &id).await?;
    let fq = FlowQuery { user_id: Some(p.user_id.clone()), folder_id: Some(id.clone()), flows_only: true, mcp_enabled: q.mcp_enabled, ..FlowQuery::default() };
    let (flows, _) = st.store.list_flows(&fq).await?;
    let schemas: HashMap<String, Value> = exposed_tools(&st, &p, Some(&id)).await.map_err(ApiError::internal)?.into_iter().map(|t| (t.flow.id.clone(), t.schema)).collect();
    let tools: Vec<Value> = flows
        .iter()
        .map(|f| {
            let name = snake_name(f.action_name.as_deref().filter(|n| !n.is_empty()).unwrap_or(&f.name));
            json!({
                "id": f.id, "name": f.name, "description": f.description, "action_name": f.action_name.clone().unwrap_or(name),
                "action_description": f.action_description.clone().or_else(|| f.description.clone()), "mcp_enabled": f.mcp_enabled,
                "input_schema": schemas.get(&f.id).cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    Ok(Json(json!({"tools": tools, "auth_settings": folder.auth_settings, "server_name": format!("lf-{}", snake_name(&folder.name))})))
}

#[derive(Deserialize)]
struct ToolSetting {
    id: String,
    #[serde(default)]
    mcp_enabled: Option<bool>,
    #[serde(default)]
    action_name: Option<String>,
    #[serde(default)]
    action_description: Option<String>,
}

#[derive(Deserialize)]
struct SettingsBody {
    #[serde(default)]
    settings: Vec<ToolSetting>,
    #[serde(default)]
    auth_settings: Option<Value>,
}

/// Bulk update of the project's tool flags and names, plus `auth_settings` (`none` or `apikey`).
async fn project_settings(State(st): State<AppState>, ExecAuth(p): ExecAuth, Path(id): Path<String>, ApiJson(b): ApiJson<SettingsBody>) -> ApiResult<Json<Value>> {
    project_of(&st, &p, &id).await?;
    if let Some(a) = &b.auth_settings {
        let kind = a.get("auth_type").and_then(Value::as_str).unwrap_or("none");
        if !matches!(kind, "none" | "apikey") {
            return Err(ApiError::unprocessable("auth_type must be 'none' or 'apikey'"));
        }
        st.store.update_folder(&p.user_id, &id, FolderPatch { auth_settings: Some(Some(a.clone())), ..FolderPatch::default() }).await?;
    }
    let mut updated = 0;
    for s in b.settings {
        let flow = st.store.get_flow(&p.user_id, &s.id).await?.filter(|f| f.folder_id.as_deref() == Some(id.as_str())).ok_or_else(|| ApiError::not_found(format!("Flow {} not found in this project", s.id)))?;
        let patch = FlowPatch { mcp_enabled: s.mcp_enabled, action_name: s.action_name.map(Some), action_description: s.action_description.map(Some), ..FlowPatch::default() };
        st.store.update_flow(&p.user_id, &flow.id, patch).await?;
        updated += 1;
    }
    Ok(Json(json!({"message": format!("Updated MCP settings for {updated} flows"), "updated": updated})))
}
