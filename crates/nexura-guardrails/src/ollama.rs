//! Ollama transport for local classifiers and judges, over [`HttpTransport`].
//!
//! * [`OllamaGenerate`]: a [`SafetyBackend`] over `POST /api/generate` with `raw: true`, so the documented
//!   safety-model prompt is sent exactly (no chat template), `stream: false`, temperature 0, `num_predict`
//!   and `num_ctx` set, and `truncate` / `shift` off so an over-long prompt fails instead of losing its
//!   middle. Log probabilities are requested when the check wants them.
//! * [`OllamaChatModel`]: a [`ChatModel`] over the native `POST /api/chat` for judges. Only the native API
//!   takes a per-request context size: `options.num_ctx` is set to `context_tokens`, so the prompt-size cap a
//!   judge enforces is the context the server really uses. The verdict's JSON schema goes in `format`.
//!
//! Transport is the same hardened client as the other guard calls: no redirects (the default transport does
//! not follow them), no compressed bodies, a 256 KB reply cap, and a reply from a different model is refused.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nexura_core::http::HttpTransport;
use nexura_core::{ChatModel, ExecutionContext, GenerationRequest, Message, ModelResponse, NexuraError, ProviderCapabilities, Result, Role};
use serde_json::{json, Value};

use crate::classifier::{clean_base_url, parse_ollama, same_model, Completion, CompleteOptions, GuardCall, SafetyBackend, DEFAULT_OLLAMA_URL, TOP_LOGPROBS};
use crate::guard_http::{post_json, CallError};

fn model_name(model: &str) -> Result<String> {
    let name = model.trim().strip_prefix("ollama:").unwrap_or_else(|| model.trim()).trim().to_string();
    if name.is_empty() {
        Err(NexuraError::Validation("an Ollama model tag is required.".into()))
    } else {
        Ok(name)
    }
}

/// A safety-model backend over Ollama's native `/api/generate` (raw prompts).
pub struct OllamaGenerate {
    transport: Arc<dyn HttpTransport>,
    model: String,
    base_url: String,
    keep_alive: Option<Value>,
}

impl OllamaGenerate {
    /// Backend for the Ollama tag `model` (a leading `ollama:` is removed) at `base_url` (empty = `http://localhost:11434`).
    pub fn new(transport: Arc<dyn HttpTransport>, model: &str, base_url: &str) -> Result<Self> {
        Ok(Self { transport, model: model_name(model)?, base_url: clean_base_url(base_url, DEFAULT_OLLAMA_URL)?, keep_alive: None })
    }
    /// Ollama's `keep_alive` (for example `"10m"` or `-1`); not sent by default.
    pub fn with_keep_alive(mut self, v: Value) -> Self {
        self.keep_alive = Some(v);
        self
    }
    /// The `/api/generate` request body (public for tests and audits).
    pub fn payload(&self, prompt: &str, o: &CompleteOptions) -> Value {
        let mut p = json!({
            "model": self.model,
            "prompt": prompt,
            "raw": true,
            "stream": false,
            // Never truncate or shift: an over-long prompt must fail, not lose its middle.
            "truncate": false,
            "shift": false,
            "options": {"temperature": 0, "num_predict": o.max_output_tokens, "num_ctx": o.context_tokens},
        });
        if o.logprobs {
            p["logprobs"] = json!(true);
            p["top_logprobs"] = json!(TOP_LOGPROBS);
        }
        if let Some(k) = &self.keep_alive {
            p["keep_alive"] = k.clone();
        }
        p
    }
}

#[async_trait]
impl SafetyBackend for OllamaGenerate {
    fn api(&self) -> &str {
        "ollama"
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn base_url(&self) -> String {
        self.base_url.clone()
    }
    async fn complete(&self, _ctx: &ExecutionContext, call: &GuardCall, o: &CompleteOptions) -> std::result::Result<Completion, CallError> {
        let body = post_json(self.transport.as_ref(), &format!("{}/api/generate", self.base_url), &self.payload(&call.prompt, o), o.timeout, None).await?;
        same_model(parse_ollama(&body)?, &self.model)
    }
}

/// A [`ChatModel`] over Ollama's native `/api/chat` (see the module docs).
pub struct OllamaChatModel {
    transport: Arc<dyn HttpTransport>,
    model: String,
    model_id: String,
    base_url: String,
    context_tokens: usize,
    timeout: Duration,
    keep_alive: Option<Value>,
}

impl OllamaChatModel {
    /// Model for the Ollama tag `model` (a leading `ollama:` is removed); 4096 context tokens, 10 s timeout.
    pub fn new(transport: Arc<dyn HttpTransport>, model: &str, base_url: &str) -> Result<Self> {
        let name = model_name(model)?;
        Ok(Self { transport, model_id: format!("ollama:{name}"), model: name, base_url: clean_base_url(base_url, DEFAULT_OLLAMA_URL)?, context_tokens: 4096, timeout: Duration::from_secs(10), keep_alive: None })
    }
    /// Sent as `options.num_ctx`.
    pub fn with_context_tokens(mut self, n: usize) -> Self {
        self.context_tokens = n;
        self
    }
    /// Per-call timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }
    /// Ollama's `keep_alive`.
    pub fn with_keep_alive(mut self, v: Value) -> Self {
        self.keep_alive = Some(v);
        self
    }
    /// The `/api/chat` request body (public for tests and audits).
    pub fn payload(&self, messages: &[Message], schema: Option<&Value>, max_tokens: Option<u32>) -> Value {
        let mut options = json!({"temperature": 0, "num_ctx": self.context_tokens});
        if let Some(n) = max_tokens {
            options["num_predict"] = json!(n);
        }
        let role = |r: Role| match r {
            Role::System => "system",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
            _ => "user",
        };
        let mut body = json!({
            "model": self.model,
            "messages": messages.iter().map(|m| json!({"role": role(m.role), "content": m.content.clone().unwrap_or_default()})).collect::<Vec<_>>(),
            "stream": false,
            "truncate": false,
            "shift": false,
            "options": options,
        });
        if let Some(s) = schema {
            body["format"] = s.clone();
        }
        if let Some(k) = &self.keep_alive {
            body["keep_alive"] = k.clone();
        }
        body
    }
}

fn to_error(model_id: &str, e: CallError) -> NexuraError {
    NexuraError::ProviderResponse { provider: model_id.to_string(), message: format!("{}: {}", e.error_type, e.detail) }
}

#[async_trait]
impl ChatModel for OllamaChatModel {
    fn model_id(&self) -> &str {
        &self.model_id
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities { can_generate: true, can_structured_output: true, reports_usage: true, ..Default::default() }
    }
    async fn generate(&self, request: GenerationRequest, _ctx: &ExecutionContext) -> Result<ModelResponse> {
        let body = self.payload(&request.messages, request.schema.as_ref(), request.max_tokens);
        let timeout = request.timeout.unwrap_or(self.timeout);
        let data = post_json(self.transport.as_ref(), &format!("{}/api/chat", self.base_url), &body, timeout, None).await.map_err(|e| to_error(&self.model_id, e))?;
        let bad = |d: &str| to_error(&self.model_id, CallError::new("MalformedResponse", d));
        let Some(obj) = data.as_object() else { return Err(bad("response body is not a JSON object")) };
        if obj.contains_key("error") {
            return Err(to_error(&self.model_id, CallError::new("ServerError", "the server returned an error")));
        }
        let Some(content) = obj.get("message").and_then(|m| m.get("content")).and_then(Value::as_str) else { return Err(bad("no message content")) };
        if obj.get("done").and_then(Value::as_bool) != Some(true) {
            return Err(bad("response is not complete"));
        }
        if ["truncated", "prompt_truncated"].iter().any(|k| obj.get(*k).and_then(Value::as_bool) == Some(true)) {
            return Err(to_error(&self.model_id, CallError::new("PromptTruncated", "the server truncated the prompt")));
        }
        let reported = obj.get("model").and_then(Value::as_str).filter(|m| !m.is_empty());
        let base = |n: &str| n.strip_suffix(":latest").unwrap_or(n).to_string();
        if let Some(r) = reported {
            if base(r) != base(&self.model) {
                return Err(to_error(&self.model_id, CallError::new("ModelMismatch", "the reply came from a different model")));
            }
        }
        let count = |k: &str| obj.get(k).and_then(Value::as_u64);
        let usage = match (count("prompt_eval_count"), count("eval_count")) {
            (Some(p), Some(c)) => nexura_core::Usage::new(p, c),
            (p, c) => nexura_core::Usage { prompt_tokens: p, completion_tokens: c, is_complete: false, ..Default::default() },
        };
        Ok(ModelResponse { message: Message::assistant(content), usage: Some(usage), finish_reason: obj.get("done_reason").and_then(Value::as_str).map(str::to_string), response_id: None, response_model: reported.map(str::to_string) })
    }
}
