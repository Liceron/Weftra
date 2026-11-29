//! `POST /api/v1/responses`: OpenAI Responses-shaped flow runs (Langflow `openai_responses.py`).
//!
//! `model` is a flow id or endpoint name the caller may run; `input` goes to the ChatInput. The session
//! (and the response id) is `previous_response_id` when given, else a fresh UUID, so a follow-up call
//! continues the conversation. Errors use OpenAI's `{error: {message, type, code}}` body. Streaming
//! sends `response.chunk` deltas (tokens, or a complete message's unsent text), a final chunk with
//! `finish_reason: stop`, `event: response.completed` and `data: [DONE]`.

use std::collections::HashSet;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Json;
use weftra_core::events::BuildEvent;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::ExecAuth;
use crate::exec::{self, ExecMode, Framer, RunInput};
use crate::jobs::{Job, JobKind, JobMeta, Outcome};
use crate::routes::both;
use crate::routes::run::find_runnable;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    both(axum::Router::new(), "/api/v1/responses", post(create_response))
}

#[derive(Debug, Deserialize)]
struct ResponsesRequest {
    model: String,
    input: String,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    #[allow(dead_code)]
    background: bool,
    #[serde(default)]
    tools: Option<Vec<Value>>,
    #[serde(default)]
    previous_response_id: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    include: Option<Vec<String>>,
}

fn openai_error(status: StatusCode, message: impl Into<String>, kind: &str, code: Option<&str>) -> Response {
    let mut err = json!({"message": message.into(), "type": kind});
    if let Some(c) = code {
        err["code"] = json!(c);
    }
    (status, Json(json!({"error": err}))).into_response()
}

fn has_node(data: &Option<Value>, kind: &str) -> bool {
    data.as_ref().and_then(|d| d.get("nodes")).and_then(Value::as_array).is_some_and(|nodes| {
        nodes.iter().any(|n| n.pointer("/data/type").and_then(Value::as_str) == Some(kind) || n.get("id").and_then(Value::as_str).is_some_and(|id| id.starts_with(&format!("{kind}-"))))
    })
}

fn response_body(id: &str, created: i64, model: &str, text: &str, previous: Option<&str>) -> Value {
    json!({
        "id": id, "object": "response", "created_at": created, "status": "completed", "error": null, "incomplete_details": null,
        "instructions": null, "max_output_tokens": null, "model": model,
        "output": [{"type": "message", "id": format!("msg_{id}"), "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": text, "annotations": []}]}],
        "parallel_tool_calls": true, "previous_response_id": previous, "reasoning": {"effort": null, "summary": null}, "store": true,
        "temperature": 1.0, "text": {"format": {"type": "text"}}, "tool_choice": "auto", "tools": [], "top_p": 1.0, "truncation": "disabled",
        "usage": null, "user": null, "metadata": {},
    })
}

async fn create_response(State(st): State<AppState>, ExecAuth(p): ExecAuth, headers: HeaderMap, body: Bytes) -> Response {
    let req: ResponsesRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return openai_error(StatusCode::UNPROCESSABLE_ENTITY, format!("invalid request body: {e}"), "invalid_request_error", None),
    };
    if req.tools.as_ref().is_some_and(|t| !t.is_empty()) {
        return openai_error(StatusCode::BAD_REQUEST, "Tools are not supported yet", "invalid_request_error", Some("tools_not_supported"));
    }
    let flow = match find_runnable(&st, &p, &req.model).await {
        Ok(f) => f,
        Err(_) => return openai_error(StatusCode::NOT_FOUND, format!("Flow with id '{}' not found", req.model), "invalid_request_error", Some("flow_not_found")),
    };
    if !has_node(&flow.data, "ChatInput") {
        return openai_error(StatusCode::BAD_REQUEST, "Flow must have a ChatInput component to be compatible with OpenAI Responses API", "invalid_request_error", None);
    }
    if !has_node(&flow.data, "ChatOutput") {
        return openai_error(StatusCode::BAD_REQUEST, "Flow must have a ChatOutput component to be compatible with OpenAI Responses API", "invalid_request_error", None);
    }
    let data = match exec::flow_graph(&flow, None) {
        Ok(d) => d,
        Err(e) => return openai_error(StatusCode::BAD_REQUEST, e.detail.as_str().unwrap_or("invalid flow").to_owned(), "invalid_request_error", None),
    };
    let session = req.previous_response_id.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let created = chrono::Utc::now().timestamp();
    let input = RunInput { input_value: Some(req.input.clone()), session_id: Some(session.clone()), request_variables: exec::global_vars(&headers), ..RunInput::default() };
    let previous = req.previous_response_id.clone();
    if !req.stream {
        let meta = JobMeta { mode: "responses".into(), input_value: req.input.clone(), ..JobMeta::default() };
        let (outcome, _) = exec::run_outcome(&st, &flow, data, input, meta).await;
        if outcome.paused.is_some() {
            return openai_error(StatusCode::CONFLICT, "The flow paused for human input; resume it through /api/v2/workflows", "invalid_request_error", Some("human_input_required"));
        }
        return match (outcome.response, outcome.error) {
            (Some(r), _) => Json(response_body(&session, created, &req.model, &r.text(), previous.as_deref())).into_response(),
            (None, Some((_, msg))) => openai_error(StatusCode::INTERNAL_SERVER_ERROR, msg, "processing_error", None),
            (None, None) => openai_error(StatusCode::INTERNAL_SERVER_ERROR, "the flow produced no result", "processing_error", None),
        };
    }
    let job = Job::new(&flow.id, &flow.user_id, &session, JobKind::Workflow);
    exec::spawn_run(&st, job.clone(), flow.id.clone(), data, input, ExecMode::Run);
    let framer = ResponsesFramer { id: session, created, model: req.model, sent: String::new(), streamed: HashSet::new(), done: false };
    exec::stream_response("text/event-stream", exec::framed_body(job.log.clone(), 0, framer, Some(job.cancel.clone())))
}

/// Build events -> OpenAI Responses stream chunks.
struct ResponsesFramer {
    id: String,
    created: i64,
    model: String,
    /// Text already sent (deltas are computed against it).
    sent: String,
    /// Ids of messages whose text arrived as tokens.
    streamed: HashSet<String>,
    done: bool,
}

impl ResponsesFramer {
    fn chunk(&self, delta: Value, status: Option<&str>, finish: Option<&str>) -> String {
        let v = json!({"id": self.id, "object": "response.chunk", "created": self.created, "model": self.model, "delta": delta, "status": status, "finish_reason": finish});
        format!("data: {v}\n\n")
    }
    fn error(&mut self, msg: &str) -> Vec<String> {
        self.done = true;
        vec![self.chunk(json!({"content": msg}), Some("failed"), Some("error")), "data: [DONE]\n\n".to_owned()]
    }
}

impl Framer for ResponsesFramer {
    fn start(&mut self) -> Vec<String> {
        vec![self.chunk(json!({"content": ""}), None, None)]
    }
    fn event(&mut self, ev: &BuildEvent) -> Vec<String> {
        if self.done {
            return vec![];
        }
        let v = ev.to_value();
        let data = &v["data"];
        match ev.name() {
            "token" => {
                let chunk = data.get("chunk").and_then(Value::as_str).unwrap_or_default();
                if let Some(id) = data.get("id").and_then(Value::as_str) {
                    self.streamed.insert(id.to_owned());
                }
                if chunk.is_empty() {
                    return vec![];
                }
                self.sent.push_str(chunk);
                vec![self.chunk(json!({"content": chunk}), None, None)]
            }
            "add_message" => {
                let machine = data.get("sender").and_then(Value::as_str) == Some("Machine");
                let complete = data.pointer("/properties/state").and_then(Value::as_str).is_none_or(|s| s == "complete");
                let id = data.get("id").and_then(Value::as_str).unwrap_or_default();
                let text = data.get("text").and_then(Value::as_str).unwrap_or_default();
                if !machine || !complete || text.is_empty() || self.streamed.contains(id) {
                    return vec![];
                }
                // only the part the client does not have yet
                let delta = text.strip_prefix(self.sent.as_str()).unwrap_or(text).to_owned();
                if delta.is_empty() {
                    return vec![];
                }
                self.sent.push_str(&delta);
                vec![self.chunk(json!({"content": delta}), None, None)]
            }
            "error" => {
                let msg = data.get("text").and_then(Value::as_str).or_else(|| data.get("error").and_then(Value::as_str)).unwrap_or("Unknown error").to_owned();
                self.error(&msg)
            }
            _ => vec![],
        }
    }
    fn finish(&mut self, outcome: &Outcome) -> Vec<String> {
        if self.done {
            return vec![];
        }
        if let Some((_, msg)) = &outcome.error {
            return self.error(msg);
        }
        if outcome.paused.is_some() {
            return self.error("The flow paused for human input; resume it through /api/v2/workflows");
        }
        let completed = json!({"type": "response.completed", "response": {"id": self.id, "object": "response", "created_at": self.created, "status": "completed", "model": self.model, "usage": null}});
        vec![self.chunk(json!({}), Some("completed"), Some("stop")), format!("event: response.completed\ndata: {completed}\n\n"), "data: [DONE]\n\n".to_owned()]
    }
}
