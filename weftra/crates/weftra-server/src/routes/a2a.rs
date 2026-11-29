//! A2A (spec 10, 2.13): flows with `a2a_enabled` as A2A agents, on `nexura-a2a`'s protocol types.
//!
//! * `GET /api/v1/a2a/agents`: the caller's A2A flows.
//! * `GET /api/v1/a2a/{flow_id}/.well-known/agent-card.json`: a `nexura_a2a::AgentCard` (one skill, the
//!   JSON-RPC URL, streaming) merged with `a2a_card_overrides`; anonymous only for PUBLIC flows.
//! * `POST /api/v1/a2a/{flow_id}/jsonrpc`: `message/send`, `message/stream`, `tasks/get`, `tasks/cancel`
//!   (and the 1.0 names `SendMessage`, ...). Text (or JSON-serialised data) parts become the flow input,
//!   `contextId` the session. A run that pauses for human input parks the task as `input-required` with
//!   the prompt; a follow-up message on that task resumes the run, its text naming one of the offered
//!   actions (id or label). Failures report "Flow execution failed" without internals (as Langflow).
//!   Tasks live in `a2a_task`, keyed by `(task id, caller)`, through a `nexura_a2a::TaskStore`.

use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use nexura_a2a::{code, A2aError, AgentCapabilities, AgentCard, AgentInterface, AgentSkill, Artifact, Message, Part, StreamResponse, Task, TaskArtifactUpdateEvent, TaskFilter, TaskRecord, TaskState, TaskStatus, TaskStatusUpdateEvent, TaskStore};
use serde_json::{json, Map, Value};

use crate::auth::{ExecAuth, Principal};
use crate::error::{ApiError, ApiResult};
use crate::exec::{self, RunInput};
use crate::jobs::{JobMeta, Outcome};
use crate::model::Flow;
use crate::routes::both;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/a2a/agents", get(list_agents));
    let r = r.route("/api/v1/a2a/{flow_id}/.well-known/agent-card.json", get(agent_card));
    both(r, "/api/v1/a2a/{flow_id}/jsonrpc", post(jsonrpc))
}

fn jsonrpc_url(st: &AppState, flow_id: &str) -> String {
    format!("{}/api/v1/a2a/{flow_id}/jsonrpc", st.config.base_url())
}

fn card_url(st: &AppState, flow_id: &str) -> String {
    format!("{}/api/v1/a2a/{flow_id}/.well-known/agent-card.json", st.config.base_url())
}

async fn list_agents(State(st): State<AppState>, p: Principal) -> ApiResult<Json<Vec<Value>>> {
    let q = crate::model::FlowQuery { user_id: Some(p.user_id.clone()), flows_only: true, ..Default::default() };
    let (flows, _) = st.store.list_flows(&q).await?;
    Ok(Json(flows.iter().filter(|f| f.a2a_enabled).map(|f| json!({"flow_id": f.id, "name": f.name, "description": f.description, "card_url": card_url(&st, &f.id)})).collect()))
}

/// An A2A-enabled flow the caller may use: their own, or a PUBLIC one.
async fn agent_flow(st: &AppState, user: Option<&str>, flow_id: &str) -> ApiResult<Flow> {
    let f = st.store.get_flow_global(flow_id).await?.filter(|f| f.a2a_enabled && (f.access_type == "PUBLIC" || user == Some(f.user_id.as_str())));
    f.ok_or_else(|| ApiError::not_found("Agent not found"))
}

fn build_card(st: &AppState, f: &Flow) -> Value {
    let url = jsonrpc_url(st, &f.id);
    let desc = f.description.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| format!("Runs the flow '{}'", f.name));
    let mut skill = AgentSkill::new(f.id.clone(), f.name.clone(), desc.clone(), f.tags.clone());
    skill.input_modes = vec!["text/plain".into(), "application/json".into()];
    skill.output_modes = vec!["text/plain".into(), "application/json".into()];
    let (schemes, reqs) = AgentCard::bearer_security();
    let mut extra = Map::new();
    extra.insert("url".into(), json!(url));
    extra.insert("protocolVersion".into(), json!("0.3.0"));
    extra.insert("preferredTransport".into(), json!("JSONRPC"));
    let card = AgentCard {
        name: f.name.clone(),
        description: desc,
        version: "1.0.0".into(),
        supported_interfaces: vec![AgentInterface::jsonrpc(url)],
        documentation_url: None,
        capabilities: AgentCapabilities { streaming: Some(true), push_notifications: Some(false), ..AgentCapabilities::default() },
        security_schemes: if f.access_type == "PUBLIC" { Map::new() } else { schemes },
        security_requirements: if f.access_type == "PUBLIC" { vec![] } else { reqs },
        default_input_modes: vec!["text/plain".into(), "application/json".into()],
        default_output_modes: vec!["text/plain".into(), "application/json".into()],
        skills: vec![skill],
        signatures: vec![],
        extra,
    };
    let mut v = serde_json::to_value(card).unwrap_or(Value::Null);
    if let (Value::Object(base), Some(Value::Object(over))) = (&mut v, &f.a2a_card_overrides) {
        for (k, val) in over {
            base.insert(k.clone(), val.clone());
        }
    }
    v
}

async fn agent_card(State(st): State<AppState>, p: Option<Principal>, Path(flow_id): Path<String>) -> ApiResult<Json<Value>> {
    let f = agent_flow(&st, p.as_ref().map(|p| p.user_id.as_str()), &flow_id).await?;
    Ok(Json(build_card(&st, &f)))
}

// ---- task store ----------------------------------------------------------------------------------

/// `a2a_task` rows of one caller as a `nexura_a2a::TaskStore` (tasks of a flow run never carry an
/// agent interruption: a paused flow is resumed through its suspended job).
pub(crate) struct OwnedTaskStore {
    st: AppState,
    owner: String,
    flow_id: String,
}

fn backend(e: impl std::fmt::Display) -> nexura_a2a::StoreError {
    nexura_a2a::StoreError::Backend(e.to_string())
}

#[async_trait]
impl TaskStore for OwnedTaskStore {
    async fn get(&self, id: &str) -> Result<Option<TaskRecord>, nexura_a2a::StoreError> {
        let Some((_, task, _)) = self.st.store.get_a2a_task(&self.owner, id).await.map_err(backend)? else { return Ok(None) };
        let task: Task = serde_json::from_value(task).map_err(backend)?;
        Ok(Some(TaskRecord { task, interruption: None }))
    }
    async fn put(&self, record: TaskRecord) -> Result<(), nexura_a2a::StoreError> {
        let t = &record.task;
        let v = serde_json::to_value(t).map_err(backend)?;
        self.st.store.put_a2a_task(&self.owner, &self.flow_id, &t.id, &t.context_id, t.status.state.short(), &v, None).await.map_err(backend)
    }
    async fn delete(&self, id: &str) -> Result<(), nexura_a2a::StoreError> {
        self.st.store.delete_a2a_task(&self.owner, id).await.map_err(backend)
    }
    async fn list(&self, filter: &TaskFilter) -> Result<Vec<TaskRecord>, nexura_a2a::StoreError> {
        let mut out = vec![];
        for v in self.st.store.list_a2a_tasks(&self.owner).await.map_err(backend)? {
            let Ok(task) = serde_json::from_value::<Task>(v) else { continue };
            if filter.context_id.as_ref().is_some_and(|c| *c != task.context_id) || filter.state.is_some_and(|s| s != task.status.state) {
                continue;
            }
            out.push(TaskRecord { task, interruption: None });
        }
        Ok(out)
    }
}

// ---- JSON-RPC ------------------------------------------------------------------------------------

fn ok(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn fail(id: &Value, e: &A2aError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": e.to_value()})
}

fn task_wire(t: &Task, v03: bool, wrap: bool) -> Value {
    if v03 {
        t.to_v03()
    } else if wrap {
        json!({"task": t})
    } else {
        serde_json::to_value(t).unwrap_or(Value::Null)
    }
}

fn event_wire(e: &StreamResponse, v03: bool) -> Value {
    if v03 {
        e.to_v03()
    } else {
        serde_json::to_value(e).unwrap_or(Value::Null)
    }
}

/// The flow input of a message: its text parts, else its data parts as JSON.
fn input_text(m: &Message) -> String {
    let text = m.text();
    if !text.is_empty() {
        return text;
    }
    let data: Vec<&Value> = m.parts.iter().filter_map(|p| p.data.as_ref()).collect();
    match data.len() {
        0 => String::new(),
        1 => data[0].to_string(),
        _ => Value::Array(data.into_iter().cloned().collect()).to_string(),
    }
}

async fn jsonrpc(State(st): State<AppState>, ExecAuth(p): ExecAuth, Path(flow_id): Path<String>, body: Bytes) -> Response {
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return Json(fail(&Value::Null, &A2aError::new(code::PARSE_ERROR, "Invalid JSON payload"))).into_response(),
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(Value::as_str).unwrap_or_default().to_owned();
    if req.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_empty() {
        return Json(fail(&id, &A2aError::new(code::INVALID_REQUEST, "Request payload validation error"))).into_response();
    }
    let flow = match agent_flow(&st, Some(&p.user_id), &flow_id).await {
        Ok(f) => f,
        Err(e) => return e.into_response(),
    };
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
    let Some((m, v03)) = nexura_a2a::RpcMethod::parse(&method) else {
        return Json(fail(&id, &A2aError::new(code::METHOD_NOT_FOUND, "Method not found"))).into_response();
    };
    let store = Arc::new(OwnedTaskStore { st: st.clone(), owner: p.user_id.clone(), flow_id: flow.id.clone() });
    use nexura_a2a::RpcMethod as M;
    match m {
        M::SendMessage => match send(&st, &flow, &store, &params, v03).await {
            Ok(t) => Json(ok(&id, task_wire(&t, v03, true))).into_response(),
            Err(e) => Json(fail(&id, &e)).into_response(),
        },
        M::SendStreamingMessage => stream(st, flow, store, params, v03, id),
        M::GetTask => {
            let tid = params.get("id").and_then(Value::as_str).unwrap_or_default();
            match store.get(tid).await {
                Ok(Some(r)) => Json(ok(&id, task_wire(&r.task, v03, false))).into_response(),
                Ok(None) => Json(fail(&id, &A2aError::task_not_found())).into_response(),
                Err(e) => Json(fail(&id, &A2aError::internal(e.to_string()))).into_response(),
            }
        }
        M::CancelTask => {
            let tid = params.get("id").and_then(Value::as_str).unwrap_or_default();
            match cancel(&st, &store, tid).await {
                Ok(t) => Json(ok(&id, task_wire(&t, v03, false))).into_response(),
                Err(e) => Json(fail(&id, &e)).into_response(),
            }
        }
        _ => Json(fail(&id, &A2aError::unsupported("This method is not supported by weftra agents"))).into_response(),
    }
}

/// The task a message starts or continues, with the user message appended.
async fn prepare(store: &OwnedTaskStore, params: &Value, v03: bool) -> Result<(Task, Message, bool), A2aError> {
    let raw = params.get("message").ok_or_else(|| A2aError::invalid_params("'message' is required."))?;
    let msg = Message::from_wire_client(raw, v03)?;
    if let Some(tid) = &msg.task_id {
        let rec = store.get(tid).await.map_err(|e| A2aError::internal(e.to_string()))?.ok_or_else(A2aError::task_not_found)?;
        let mut task = rec.task;
        if task.status.state != TaskState::InputRequired {
            return Err(A2aError::unsupported("Task is not waiting for input; start a new task instead."));
        }
        if msg.context_id.as_ref().is_some_and(|c| *c != task.context_id) {
            return Err(A2aError::invalid_params("contextId does not match the task."));
        }
        let mut m = msg.clone();
        m.context_id = Some(task.context_id.clone());
        task.history.push(m.clone());
        return Ok((task, m, true));
    }
    let context = msg.context_id.clone().unwrap_or_else(nexura_a2a::new_id);
    let task_id = nexura_a2a::new_id();
    let mut m = msg.clone();
    m.context_id = Some(context.clone());
    m.task_id = Some(task_id.clone());
    let task = Task { id: task_id, context_id: context, status: TaskStatus::new(TaskState::Submitted, None), artifacts: vec![], history: vec![m.clone()], metadata: None };
    Ok((task, m, false))
}

/// Run (or resume) the flow and finish the task.
async fn execute(st: &AppState, flow: &Flow, store: &OwnedTaskStore, mut task: Task, msg: &Message, resuming: bool) -> Result<Task, A2aError> {
    let text = input_text(msg);
    let job_id = store.st.store.get_a2a_task(&store.owner, &task.id).await.ok().flatten().and_then(|(_, _, j)| j);
    let outcome: Outcome = if resuming {
        let job_id = job_id.ok_or_else(|| A2aError::internal("the paused run of this task is missing"))?;
        let row = st.store.get_job(&flow.user_id, &job_id).await.map_err(|e| A2aError::internal(e.to_string()))?.ok_or_else(A2aError::task_not_found)?;
        let pending = crate::hitl::pending_request(&row).ok_or_else(|| A2aError::unsupported("the task is no longer waiting for input"))?;
        let wanted = text.trim().to_lowercase();
        let action = pending.options.iter().find(|o| o.action_id.to_lowercase() == wanted || o.label.to_lowercase() == wanted).map(|o| o.action_id.clone());
        let action = action.ok_or_else(|| A2aError::invalid_params(format!("reply with one of: {}", pending.options.iter().map(|o| o.action_id.as_str()).collect::<Vec<_>>().join(", "))))?;
        let body = crate::hitl::ResumeBody { request_id: pending.request_id.clone(), decision: Some(json!({"action_id": action})) };
        crate::hitl::resume(st, &flow.user_id, &job_id, body).await.map_err(|e| A2aError::invalid_params(e.detail.to_string()))?;
        let job = st.jobs.get(&job_id).ok_or_else(|| A2aError::internal("the resumed run is missing"))?;
        job.log.wait_done().await;
        job.log.outcome().unwrap_or_default()
    } else {
        let data = exec::flow_graph(flow, None).map_err(|_| A2aError::internal("Flow execution failed"))?;
        let input = RunInput { input_value: Some(text.clone()), session_id: Some(task.context_id.clone()), ..RunInput::default() };
        let meta = JobMeta { mode: "a2a".into(), input_value: text, ..JobMeta::default() };
        let (outcome, job) = exec::run_outcome(st, flow, data, input, meta).await;
        if outcome.paused.is_some() {
            store.st.store.put_a2a_task(&store.owner, &flow.id, &task.id, &task.context_id, "input-required", &serde_json::to_value(&task).unwrap_or(Value::Null), Some(&job.id)).await.map_err(|e| A2aError::internal(e.to_string()))?;
        }
        outcome
    };
    if let Some(req) = &outcome.paused {
        let prompt = if req.prompt.is_empty() { "Input required".to_owned() } else { req.prompt.clone() };
        let options: Vec<String> = req.options.iter().map(|o| o.action_id.clone()).collect();
        let mut agent = Message::agent(vec![Part::text(prompt)], &task.context_id, &task.id);
        agent.metadata = Some(json!({"options": options}).as_object().cloned().unwrap_or_default());
        task.status = TaskStatus::new(TaskState::InputRequired, Some(agent.clone()));
        task.history.push(agent);
    } else if outcome.cancelled {
        task.status = TaskStatus::new(TaskState::Canceled, None);
    } else if let Some(r) = outcome.response.as_ref().filter(|_| outcome.error.is_none()) {
        task.artifacts = vec![Artifact { artifact_id: nexura_a2a::new_id(), name: Some("result".into()), description: None, parts: vec![Part::text(r.text())], metadata: None }];
        task.status = TaskStatus::new(TaskState::Completed, None);
    } else {
        if let Some((_, e)) = &outcome.error {
            tracing::warn!("A2A flow run failed for task {}: {}", task.id, nexura_core::http::safe_error_snippet(e, &[]));
        }
        let agent = Message::agent(vec![Part::text("Flow execution failed")], &task.context_id, &task.id);
        task.status = TaskStatus::new(TaskState::Failed, Some(agent));
    }
    store.put(TaskRecord { task: task.clone(), interruption: None }).await.map_err(|e| A2aError::internal(e.to_string()))?;
    Ok(task)
}

async fn send(st: &AppState, flow: &Flow, store: &Arc<OwnedTaskStore>, params: &Value, v03: bool) -> Result<Task, A2aError> {
    let (mut task, msg, resuming) = prepare(store, params, v03).await?;
    let waiting = task.clone();
    task.status = TaskStatus::new(TaskState::Working, None);
    store.put(TaskRecord { task: task.clone(), interruption: None }).await.map_err(|e| A2aError::internal(e.to_string()))?;
    let r = execute(st, flow, store, task, &msg, resuming).await;
    if r.is_err() && resuming {
        // a rejected answer leaves the task waiting for a valid one
        let mut t = waiting;
        t.history.pop();
        let _ = store.put(TaskRecord { task: t, interruption: None }).await;
    }
    r
}

/// `message/stream`: the submitted task, `working`, then the artifact and the final status as SSE.
fn stream(st: AppState, flow: Flow, store: Arc<OwnedTaskStore>, params: Value, v03: bool, id: Value) -> Response {
    let frame = move |v: Value| format!("data: {}\n\n", ok(&id, v));
    let body = async_stream::stream! {
        let prepared = prepare(&store, &params, v03).await;
        let (task, msg, resuming) = match prepared {
            Ok(x) => x,
            Err(e) => {
                yield Ok::<Bytes, Infallible>(Bytes::from(format!("data: {}\n\n", json!({"jsonrpc": "2.0", "error": e.to_value()}))));
                return;
            }
        };
        yield Ok(Bytes::from(frame(event_wire(&StreamResponse::Task(task.clone()), v03))));
        let waiting = task.clone();
        let mut task = task;
        task.status = TaskStatus::new(TaskState::Working, None);
        let _ = store.put(TaskRecord { task: task.clone(), interruption: None }).await;
        let working = TaskStatusUpdateEvent { task_id: task.id.clone(), context_id: task.context_id.clone(), status: task.status.clone(), metadata: None };
        yield Ok(Bytes::from(frame(event_wire(&StreamResponse::StatusUpdate(working), v03))));
        match execute(&st, &flow, &store, task.clone(), &msg, resuming).await {
            Ok(done) => {
                for a in &done.artifacts {
                    let ev = TaskArtifactUpdateEvent { task_id: done.id.clone(), context_id: done.context_id.clone(), artifact: a.clone(), append: false, last_chunk: true, metadata: None };
                    yield Ok(Bytes::from(frame(event_wire(&StreamResponse::ArtifactUpdate(ev), v03))));
                }
                let ev = TaskStatusUpdateEvent { task_id: done.id.clone(), context_id: done.context_id.clone(), status: done.status.clone(), metadata: None };
                yield Ok(Bytes::from(frame(event_wire(&StreamResponse::StatusUpdate(ev), v03))));
            }
            Err(e) => {
                if resuming {
                    let mut t = waiting;
                    t.history.pop();
                    let _ = store.put(TaskRecord { task: t, interruption: None }).await;
                }
                yield Ok(Bytes::from(format!("data: {}\n\n", json!({"jsonrpc": "2.0", "error": e.to_value()}))));
            }
        }
    };
    exec::stream_response("text/event-stream", Body::from_stream(body))
}

async fn cancel(st: &AppState, store: &OwnedTaskStore, tid: &str) -> Result<Task, A2aError> {
    let rec = store.get(tid).await.map_err(|e| A2aError::internal(e.to_string()))?.ok_or_else(A2aError::task_not_found)?;
    let mut task = rec.task;
    if task.status.state.is_terminal() {
        return Err(A2aError::new(code::TASK_NOT_CANCELABLE, "Task cannot be canceled"));
    }
    if let Some((_, _, Some(job_id))) = st.store.get_a2a_task(&store.owner, tid).await.map_err(|e| A2aError::internal(e.to_string()))? {
        if let Some(job) = st.jobs.get(&job_id) {
            job.cancel.cancel();
        }
        if let Some(row) = st.store.get_job(&store.st.store.get_flow_global(&store.flow_id).await.ok().flatten().map(|f| f.user_id).unwrap_or_default(), &job_id).await.ok().flatten() {
            let _ = crate::hitl::cancel_suspended(st, &row.user_id, &row.job_id).await;
        }
    }
    task.status = TaskStatus::new(TaskState::Canceled, None);
    store.put(TaskRecord { task: task.clone(), interruption: None }).await.map_err(|e| A2aError::internal(e.to_string()))?;
    Ok(task)
}
