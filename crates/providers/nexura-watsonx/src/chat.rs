//! [`WatsonxChat`]: [`ChatModel`] over `POST {base}/ml/v1/text/chat?version=..` and `/text/chat_stream`.
//!
//! Docs: <https://cloud.ibm.com/apidocs/watsonx-ai> (`TextChatRequest`: `model_id`, `project_id` | `space_id`,
//! `messages`, `tools`, `tool_choice_option` (`auto` | `none` | `required`), `tool_choice`
//! (`{"type":"function","function":{"name":..}}`), `max_tokens` (deprecated) / `max_completion_tokens`,
//! `temperature`, `top_p`, `frequency_penalty`, `presence_penalty`, `stop`, `seed`, `reasoning_effort`,
//! `response_format`; the response and the SSE chunks are OpenAI-shaped). The docs page lists the
//! request fields only; the response/SSE shapes and the `/ml/v1/text/chat(_stream)` path for non-deployed models are
//! taken from the LiteLLM reference. Deployed models use `/ml/v1/deployments/{id}/text/chat[_stream]`
//! with no `model_id` / project / space in the body.
//!
//! `max_tokens` is sent by default because it is accepted by every pinned `version`; opt into
//! `max_completion_tokens` (the documented replacement) with `use_max_completion_tokens(true)`.

use async_trait::async_trait;
use futures::StreamExt;
use nexura_core::context::ExecutionContext;
use nexura_core::error::{NexuraError, Result};
use nexura_core::http::{sse_stream, SseEvent};
use nexura_core::message::{AttachmentSource, Message, ModelResponse, Role, ToolCall, Usage};
use nexura_core::model::{BoxDeltaStream, ChatModel, GenerationRequest, ProviderCapabilities, StreamDelta, ToolChoice};
use serde_json::{json, Map, Value};

use crate::config::WatsonxConfig;
use crate::error::PROVIDER;

/// `Message::provider_data` key holding the model's `reasoning_content`.
pub const REASONING_KEY: &str = "watsonx_reasoning_content";

/// watsonx.ai chat model.
#[derive(Debug, Clone)]
pub struct WatsonxChat {
    cfg: WatsonxConfig,
    model_id: String,
}

impl WatsonxChat {
    /// Create a model from a finished configuration.
    pub fn new(cfg: WatsonxConfig) -> Self {
        let model_id = format!("watsonx:{}", cfg.model);
        Self { cfg, model_id }
    }

    /// Default config for `model` from `WATSONX_*` / `WX_*` environment variables.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(WatsonxConfig::builder(model).build()?))
    }

    /// The configuration in use.
    pub fn config(&self) -> &WatsonxConfig {
        &self.cfg
    }

    fn path(&self, stream: bool) -> String {
        let suffix = if stream { "chat_stream" } else { "chat" };
        match self.cfg.model.strip_prefix("deployment/") {
            Some(id) => format!("/ml/v1/deployments/{id}/text/{suffix}"),
            None => format!("/ml/v1/text/{suffix}"),
        }
    }
}

fn bad(msg: impl Into<String>) -> NexuraError {
    NexuraError::Validation(format!("watsonx: {}", msg.into()))
}

fn resp_err(msg: impl Into<String>) -> NexuraError {
    NexuraError::ProviderResponse { provider: PROVIDER.into(), message: msg.into() }
}

/// watsonx rejects `additionalProperties`; drop it recursively from a tool schema.
fn strip_additional_properties(v: &mut Value) {
    match v {
        Value::Object(o) => {
            o.remove("additionalProperties");
            o.values_mut().for_each(strip_additional_properties);
        }
        Value::Array(a) => a.iter_mut().for_each(strip_additional_properties),
        _ => {}
    }
}

fn user_content(m: &Message) -> Result<Value> {
    if m.attachments.is_empty() {
        return Ok(Value::String(m.text().to_string()));
    }
    let mut parts = Vec::new();
    if !m.text().is_empty() {
        parts.push(json!({"type":"text","text": m.text()}));
    }
    for a in &m.attachments {
        if a.kind() != "image" {
            return Err(bad(format!("unsupported attachment type '{}' (only images)", a.mime_type)));
        }
        let url = match &a.source {
            AttachmentSource::Base64 { data } => format!("data:{};base64,{}", a.mime_type, data),
            AttachmentSource::Url { url } => url.clone(),
            AttachmentSource::FileId { .. } => return Err(bad("file-id attachments are not supported")),
        };
        parts.push(json!({"type":"image_url","image_url":{"url": url}}));
    }
    Ok(Value::Array(parts))
}

fn map_message(m: &Message) -> Result<Value> {
    Ok(match m.role {
        Role::System => json!({"role":"system","content": m.text()}),
        Role::User => json!({"role":"user","content": user_content(m)?}),
        Role::Assistant => {
            let mut o = Map::new();
            o.insert("role".into(), "assistant".into());
            if m.tool_calls.is_empty() || !m.text().is_empty() {
                o.insert("content".into(), m.text().into());
            }
            if !m.tool_calls.is_empty() {
                let calls: Vec<Value> = m
                    .tool_calls
                    .iter()
                    .map(|tc| json!({"id": tc.id, "type":"function","function":{"name": tc.name, "arguments": tc.arguments_string()}}))
                    .collect();
                o.insert("tool_calls".into(), Value::Array(calls));
            }
            Value::Object(o)
        }
        Role::Tool => {
            let id = m.tool_call_id.as_deref().ok_or_else(|| bad("tool message without tool_call_id"))?;
            json!({"role":"tool","tool_call_id": id,"content": m.text()})
        }
    })
}

/// Build the chat JSON body for the configured model.
pub(crate) fn build_body(cfg: &WatsonxConfig, req: &GenerationRequest) -> Result<Value> {
    let mut body = Map::new();
    if !cfg.model.starts_with("deployment/") {
        cfg.scope_fields(&mut body)?;
    }
    let msgs: Result<Vec<Value>> = req.messages.iter().map(map_message).collect();
    body.insert("messages".into(), Value::Array(msgs?));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                let mut p = t.parameters.clone();
                strip_additional_properties(&mut p);
                json!({"type":"function","function":{"name": t.name, "description": t.description, "parameters": p}})
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    match &req.tool_choice {
        Some(ToolChoice::Auto) => {
            body.insert("tool_choice_option".into(), "auto".into());
        }
        Some(ToolChoice::None) => {
            body.insert("tool_choice_option".into(), "none".into());
        }
        Some(ToolChoice::Required) => {
            body.insert("tool_choice_option".into(), "required".into());
        }
        Some(ToolChoice::Tool(name)) => {
            if !req.tools.iter().any(|t| &t.name == name) {
                return Err(bad(format!("tool_choice names unknown tool '{name}'")));
            }
            body.insert("tool_choice".into(), json!({"type":"function","function":{"name": name}}));
        }
        None => {}
    }
    if let Some(schema) = &req.schema {
        body.insert(
            "response_format".into(),
            json!({"type":"json_schema","json_schema":{"name": req.schema_name.clone().unwrap_or_else(|| "response".into()), "schema": schema}}),
        );
    }
    if let Some(n) = req.max_tokens {
        body.insert((if cfg.use_max_completion_tokens { "max_completion_tokens" } else { "max_tokens" }).into(), n.into());
    }
    if let Some(v) = req.temperature {
        body.insert("temperature".into(), json!(v));
    }
    if let Some(v) = req.top_p {
        body.insert("top_p".into(), json!(v));
    }
    if let Some(v) = req.frequency_penalty {
        body.insert("frequency_penalty".into(), json!(v));
    }
    if let Some(v) = req.presence_penalty {
        body.insert("presence_penalty".into(), json!(v));
    }
    if let Some(v) = req.seed {
        body.insert("seed".into(), v.into());
    }
    if !req.stop_sequences.is_empty() {
        body.insert("stop".into(), json!(req.stop_sequences));
    }
    if let Some(v) = &req.reasoning_effort {
        body.insert("reasoning_effort".into(), v.clone().into());
    }
    for (k, v) in req.extra.iter().flatten() {
        body.insert(k.clone(), v.clone());
    }
    Ok(Value::Object(body))
}

/// Parse an OpenAI-shaped `usage` object.
pub fn parse_usage(u: &Value) -> Option<Usage> {
    let g = |k: &str| u.get(k).and_then(Value::as_u64);
    let (p, c, t) = (g("prompt_tokens"), g("completion_tokens"), g("total_tokens"));
    if p.is_none() && c.is_none() && t.is_none() {
        return None;
    }
    let mut usage = Usage { prompt_tokens: p, completion_tokens: c, total_tokens: t.or(p.zip(c).map(|(a, b)| a + b)), ..Default::default() };
    usage.is_complete = p.is_some() && c.is_some();
    Some(usage)
}

fn parse_tool_call(tc: &Value) -> Result<ToolCall> {
    let f = tc.get("function").ok_or_else(|| resp_err("tool call without function"))?;
    let name = f.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    let raw = f.get("arguments").and_then(Value::as_str).unwrap_or("{}");
    let raw = if raw.trim().is_empty() { "{}" } else { raw };
    let args: Value = serde_json::from_str(raw).map_err(|e| NexuraError::MalformedToolCallArguments { tool: name.clone(), message: e.to_string() })?;
    if !args.is_object() {
        return Err(NexuraError::MalformedToolCallArguments { tool: name, message: "arguments must be a JSON object".into() });
    }
    Ok(ToolCall { id: tc.get("id").and_then(Value::as_str).unwrap_or_default().to_string(), name, arguments: args, raw_arguments: Some(raw.to_string()) })
}

/// Parse a non-streaming response.
pub(crate) fn parse_response(data: &Value) -> Result<ModelResponse> {
    let choice = data.pointer("/choices/0").ok_or_else(|| resp_err("response has no choices"))?;
    let msg = choice.get("message").ok_or_else(|| resp_err("choice has no message"))?;
    let text = msg.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
    let calls: Result<Vec<ToolCall>> = msg.get("tool_calls").and_then(Value::as_array).into_iter().flatten().map(parse_tool_call).collect();
    let mut message = Message::assistant_tool_calls(text, calls?);
    if let Some(r) = msg.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        message.provider_data = Some(json!({ REASONING_KEY: r }));
    }
    Ok(ModelResponse {
        message,
        usage: data.get("usage").and_then(parse_usage),
        finish_reason: choice.get("finish_reason").and_then(Value::as_str).map(String::from),
        response_id: data.get("id").and_then(Value::as_str).map(String::from),
        response_model: data.get("model_id").or_else(|| data.get("model")).and_then(Value::as_str).map(String::from),
    })
}

#[derive(Default)]
pub(crate) struct StreamState {
    finish: Option<String>,
    usage: Option<Usage>,
    id: Option<String>,
    model: Option<String>,
}

impl StreamState {
    pub(crate) fn handle(&mut self, ev: &Value) -> Vec<StreamDelta> {
        let mut out = Vec::new();
        if let Some(id) = ev.get("id").and_then(Value::as_str) {
            self.id = Some(id.to_string());
        }
        if let Some(m) = ev.get("model_id").or_else(|| ev.get("model")).and_then(Value::as_str) {
            self.model = Some(m.to_string());
        }
        if let Some(u) = ev.get("usage").and_then(parse_usage) {
            self.usage = Some(u);
        }
        let Some(choice) = ev.pointer("/choices/0") else { return out };
        let delta = choice.get("delta");
        if let Some(t) = delta.and_then(|d| d.get("reasoning_content")).and_then(Value::as_str).filter(|t| !t.is_empty()) {
            out.push(StreamDelta::ThinkingDelta { text: t.to_string(), signature: None });
        }
        if let Some(t) = delta.and_then(|d| d.get("content")).and_then(Value::as_str).filter(|t| !t.is_empty()) {
            out.push(StreamDelta::TextDelta { text: t.to_string() });
        }
        for tc in delta.and_then(|d| d.get("tool_calls")).and_then(Value::as_array).into_iter().flatten() {
            out.push(StreamDelta::ToolCallDelta {
                index: tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize,
                id: tc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from),
                name: tc.pointer("/function/name").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from),
                arguments_delta: tc.pointer("/function/arguments").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from),
            });
        }
        if let Some(r) = choice.get("finish_reason").and_then(Value::as_str).filter(|r| !r.is_empty() && *r != "null") {
            self.finish = Some(r.to_string());
        }
        out
    }

    pub(crate) fn finish(self, saw_done: bool) -> Result<Vec<StreamDelta>> {
        if self.finish.is_none() && !saw_done {
            return Err(resp_err("stream ended before a finish_reason"));
        }
        let mut out = Vec::new();
        if let Some(u) = self.usage {
            out.push(StreamDelta::Usage { usage: u });
        }
        out.push(StreamDelta::Finish { reason: self.finish, response_id: self.id, response_model: self.model });
        Ok(out)
    }
}

#[async_trait]
impl ChatModel for WatsonxChat {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::full_chat()
    }

    async fn generate(&self, request: GenerationRequest, ctx: &ExecutionContext) -> Result<ModelResponse> {
        ctx.check_cancelled()?;
        let body = build_body(&self.cfg, &request)?;
        let resp = self.cfg.post(self.cfg.url(&self.path(false)), &body, &request.extra_headers, request.timeout, false, ctx).await?;
        let data = resp.json().await.map_err(|e| resp_err(format!("failed to read watsonx JSON response: {e}")))?;
        parse_response(&data)
    }

    async fn stream(&self, request: GenerationRequest, ctx: &ExecutionContext) -> Result<BoxDeltaStream> {
        ctx.check_cancelled()?;
        let body = build_body(&self.cfg, &request)?;
        let resp = self.cfg.post(self.cfg.url(&self.path(true)), &body, &request.extra_headers, request.timeout, true, ctx).await?;
        let cancel = ctx.cancel.clone();
        Ok(Box::pin(async_stream::try_stream! {
            let mut events = sse_stream(resp.body);
            let mut state = StreamState::default();
            let mut saw_done = false;
            loop {
                let next: Option<Result<SseEvent>> = tokio::select! {
                    biased;
                    () = cancel.cancelled() => Some(Err(NexuraError::StreamCancelled("cancelled by caller".into()))),
                    e = events.next() => e,
                };
                let Some(event) = next else { break };
                let event = event?;
                let data = event.data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    saw_done = true;
                    break;
                }
                let Ok(value) = serde_json::from_str::<Value>(data) else { continue };
                if value.get("errors").is_some() {
                    Err(crate::error::from_http_error(500, None, data, &[]))?;
                }
                for d in state.handle(&value) {
                    yield d;
                }
            }
            for d in state.finish(saw_done)? {
                yield d;
            }
        }))
    }
}
