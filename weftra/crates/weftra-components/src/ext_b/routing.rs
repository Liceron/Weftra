//! `NotDiamond` (model router) and the TwelveLabs embeddings.
//!
//! Not Diamond: `POST https://api.notdiamond.ai/v2/modelRouter/modelSelect` as in Langflow's `notdiamond.py`.
//!
//! TwelveLabs (vendor docs, v1.3, [verify] confirmed):
//! * text: `POST https://api.twelvelabs.io/v1.3/embed` multipart `model_name`, `text`; response
//!   `text_embedding.segments[0].float` (<https://docs.twelvelabs.io/v1.3/api-reference/create-embeddings-v1/text-image-audio-embeddings/create-text-image-audio-embeddings>);
//! * video: `POST /v1.3/embed/tasks` multipart `model_name`, `video_file` | `video_url`, `video_embedding_scope`
//!   (`_id` back), `GET /v1.3/embed/tasks/{id}/status` (`processing` / `ready` / `failed`), then
//!   `GET /v1.3/embed/tasks/{id}` -> `video_embedding.segments[].{float, embedding_scope}`
//!   (<https://docs.twelvelabs.io/v1.3/api-reference/create-embeddings-v1/video-embeddings/create-video-embedding-task>).
//!
//! Auth header `x-api-key`. The docs list `marengo3.0` as the current model; Langflow's `Marengo-retrieval-2.7` stays the
//! default and is sent as typed.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nexura_core::http::HttpRequest;
use nexura_core::{ChatModel, EmbedPurpose, EmbeddingModel, EmbeddingResult, ExecutionContext, NexuraError};
use weftra_core::value::LfMessage;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Value};

use super::http::{multipart, scrub, send_json};
use crate::models::run_chat;
use crate::options::BuiltinOptions;
use crate::util::*;

const ND_URL: &str = "https://api.notdiamond.ai/v2/modelRouter/modelSelect";
const TL_BASE: &str = "https://api.twelvelabs.io/v1.3";

/// Langflow's `ND_MODEL_MAPPING`: connected model name -> Not Diamond provider / model.
fn nd_mapping(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "gpt-4o" => ("openai", "gpt-4o"),
        "gpt-4o-mini" => ("openai", "gpt-4o-mini"),
        "gpt-4-turbo" => ("openai", "gpt-4-turbo-2024-04-09"),
        "claude-3-5-haiku-20241022" | "anthropic.claude-3-5-haiku-20241022-v1:0" => ("anthropic", "claude-3-5-haiku-20241022"),
        "claude-3-5-sonnet-20241022" | "anthropic.claude-3-5-sonnet-20241022-v2:0" => ("anthropic", "claude-3-5-sonnet-20241022"),
        "gemini-1.5-pro" => ("google", "gemini-1.5-pro-latest"),
        "gemini-1.5-flash" => ("google", "gemini-1.5-flash-latest"),
        "llama-3.1-sonar-large-128k-online" => ("perplexity", "llama-3.1-sonar-large-128k-online"),
        "meta-llama/Meta-Llama-3.1-70B-Instruct-Turbo" => ("togetherai", "Meta-Llama-3.1-70B-Instruct-Turbo"),
        "meta-llama/Meta-Llama-3.1-405B-Instruct-Turbo" => ("togetherai", "Meta-Llama-3.1-405B-Instruct-Turbo"),
        "mistral-large-latest" => ("mistral", "mistral-large-2407"),
        _ => return None,
    })
}

/// A model id as the provider reports it, with an optional `provider:` prefix removed.
fn model_key(id: &str) -> &str {
    match id.split_once(':') {
        Some((p, rest)) if !p.contains('.') && !p.contains('/') && nd_mapping(id).is_none() => rest,
        _ => id,
    }
}

/// `NotDiamond`.
pub struct NotDiamond {
    opts: BuiltinOptions,
}

impl NotDiamond {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }

    /// Ask the router; the index into the connected models that was chosen (0 = fallback).
    async fn select(&self, ctx: &ComponentContext, models: &[Arc<dyn ChatModel>], input: &str, system: Option<&str>) -> Result<usize, ComponentError> {
        let key = secret_opt(ctx, "api_key").ok_or_else(|| ComponentError::build("Not Diamond API Key is required"))?;
        let mut idx = Vec::new();
        let mut providers = Vec::new();
        for (i, m) in models.iter().enumerate() {
            if let Some((p, n)) = nd_mapping(model_key(m.model_id())) {
                idx.push(i);
                providers.push(json!({"provider": p, "model": n}));
            }
        }
        let mut messages = Vec::new();
        if let Some(s) = system {
            messages.push(json!({"role": "system", "content": s}));
        }
        messages.push(json!({"role": "user", "content": input}));
        let mut payload = json!({"messages": messages, "llm_providers": providers, "hash_content": bool_or(ctx, "hash_content", false)?});
        if let Some(t) = opt(ctx, "tradeoff")?.filter(|t| t != "quality") {
            payload["tradeoff"] = json!(t);
        }
        if let Some(p) = opt(ctx, "preference_id")? {
            payload["preference_id"] = json!(p);
        }
        let req = HttpRequest::post(ND_URL).header("Authorization", format!("Bearer {key}")).header("accept", "application/json").json(&payload);
        // a failed router call falls back to the first model, as in Langflow
        let Ok(resp) = send_json(&self.opts, "Not Diamond", req, &[&key]).await else { return Ok(0) };
        let Some(chosen) = resp.get("providers").and_then(Value::as_array).and_then(|a| a.first()) else { return Ok(0) };
        for (pos, p) in providers.iter().enumerate() {
            if p["provider"] == chosen["provider"] && p["model"] == chosen["model"] {
                return Ok(idx[pos]);
            }
        }
        Ok(0)
    }
}

#[async_trait]
impl Component for NotDiamond {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("NotDiamond", "Not Diamond Router", "notdiamond")
            .icon("NotDiamond")
            .description("Call the right model at the right time with the world's most powerful AI model router.")
            .input(InputSpec::message("input_value", "Input").required())
            .input(InputSpec::message_text("system_message", "System Message").info("System message to pass to the model."))
            .input(InputSpec::handle("models", "Language Models", &["LanguageModel"]).list().required().info("Link the models you want to route between."))
            .input({ let mut k = InputSpec::secret("api_key", "Not Diamond API Key").required().info("The Not Diamond API Key to use for routing."); k.value = Some(json!("NOTDIAMOND_API_KEY")); k })
            .input(InputSpec::str("preference_id", "Preference ID").info("The ID of the router preference that was configured via the Dashboard."))
            .input(InputSpec::dropdown("tradeoff", "Tradeoff", &["quality", "cost", "latency"]).value(json!("quality")).info("The tradeoff between cost and latency for the router to determine the best LLM for a given query."))
            .input(InputSpec::bool("hash_content", "Hash Content").value(json!(false)).info("Whether to hash the content before being sent to the NotDiamond API."))
            .output(OutputDef::new("output", "Output", &["Message"]).method("model_select"))
            .output(OutputDef::new("selected_model", "Selected Model", &["str"]).method("get_selected_model").required_inputs(&["output"]))
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let models: Vec<Arc<dyn ChatModel>> = ctx.list("models").into_iter().filter_map(|v| if let FlowValue::Model(m) = v { Some(m) } else { None }).collect();
        if models.is_empty() {
            return Err(ComponentError::build("Link at least one language model to route between."));
        }
        let input = ctx.input("input_value").map(FlowValue::to_text).transpose()?.unwrap_or_default();
        let system = opt(ctx, "system_message")?;
        if input.trim().is_empty() && system.is_none() {
            return Err(ComponentError::build("The message you want to send to the router is empty."));
        }
        let chosen = self.select(ctx, &models, &input, system.as_deref()).await?;
        let name = models[chosen].model_id().to_owned();
        if output == "selected_model" {
            return Ok(FlowValue::Text(name));
        }
        let m: LfMessage = run_chat(ctx, &models[chosen], &input, system.as_deref(), false).await?;
        ctx.set_status(json!({"selected_model": name}));
        Ok(FlowValue::Message(m))
    }
}

// ---------------------------------------------------------------------------------------------
// TwelveLabs embeddings
// ---------------------------------------------------------------------------------------------

fn tl_err(what: &str, e: ComponentError) -> NexuraError {
    NexuraError::Http(format!("{what}: {e}"))
}

struct TwelveLabsText {
    opts: BuiltinOptions,
    key: String,
    model: String,
    id: String,
}

#[async_trait]
impl EmbeddingModel for TwelveLabsText {
    fn model_id(&self) -> &str {
        &self.id
    }
    async fn embed(&self, texts: &[String], _purpose: EmbedPurpose, _ctx: &ExecutionContext) -> nexura_core::Result<EmbeddingResult> {
        let mut vectors = Vec::new();
        for t in texts.iter().filter(|t| !t.is_empty()) {
            let (ct, body) = multipart(&[("model_name", &self.model), ("text", t)], &[]);
            let req = HttpRequest::post(format!("{TL_BASE}/embed")).header("x-api-key", self.key.clone()).header("content-type", ct).body(body);
            let v = send_json(&self.opts, "TwelveLabs embed", req, &[&self.key]).await.map_err(|e| tl_err("TwelveLabs text embeddings", e))?;
            // only the first segment is used, as in Langflow
            let seg = v["text_embedding"]["segments"][0]["float"].as_array();
            vectors.push(seg.map(|a| a.iter().filter_map(Value::as_f64).map(|f| f as f32).collect()).unwrap_or_default());
        }
        Ok(EmbeddingResult { vectors, usage: None, model: Some(self.model.clone()) })
    }
}

struct TwelveLabsVideo {
    opts: BuiltinOptions,
    key: String,
    model: String,
    id: String,
    timeout: Duration,
    poll: Duration,
    /// The owner of the flow run: video paths resolve as this user's files.
    user: Option<String>,
}

impl TwelveLabsVideo {
    async fn embed_one(&self, source: &str) -> Result<Vec<f32>, ComponentError> {
        let key = self.key.as_str();
        let (ct, body) = if source.starts_with("http://") || source.starts_with("https://") {
            multipart(&[("model_name", &self.model), ("video_url", source), ("video_embedding_scope", "clip"), ("video_embedding_scope", "video")], &[])
        } else {
            let path = self.opts.resolve_user_path(self.user.as_deref(), source).await?;
            let bytes = std::fs::read(&path).map_err(|e| ComponentError::build(format!("cannot read video file: {e}")))?;
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "video".into());
            multipart(&[("model_name", &self.model), ("video_embedding_scope", "clip"), ("video_embedding_scope", "video")], &[("video_file", &name, bytes)])
        };
        let req = HttpRequest::post(format!("{TL_BASE}/embed/tasks")).header("x-api-key", key).header("content-type", ct).body(body);
        let created = send_json(&self.opts, "TwelveLabs create embedding task", req, &[key]).await?;
        let task = created["_id"].as_str().ok_or_else(|| ComponentError::build("TwelveLabs: task id missing in the response"))?.to_owned();
        let started = std::time::Instant::now();
        loop {
            let st = send_json(&self.opts, "TwelveLabs task status", HttpRequest::get(format!("{TL_BASE}/embed/tasks/{task}/status")).header("x-api-key", key), &[key]).await?;
            match st["status"].as_str() {
                Some("ready") => break,
                Some("failed") => return Err(ComponentError::build("TwelveLabs: the video embedding task failed")),
                _ => {}
            }
            if started.elapsed() > self.timeout {
                return Err(ComponentError::build("TwelveLabs: timed out waiting for the video embedding task"));
            }
            tokio::time::sleep(self.poll).await;
        }
        let res = send_json(&self.opts, "TwelveLabs task result", HttpRequest::get(format!("{TL_BASE}/embed/tasks/{task}")).header("x-api-key", key), &[key]).await?;
        let segs = res["video_embedding"]["segments"].as_array().cloned().unwrap_or_default();
        let pick = |scope: &str| segs.iter().find(|s| s["embedding_scope"] == scope).and_then(|s| s["float"].as_array().cloned());
        // the whole-video embedding first, else the first clip embedding
        let v = pick("video").or_else(|| pick("clip")).ok_or_else(|| ComponentError::build("No embeddings were generated for the video"))?;
        Ok(v.iter().filter_map(Value::as_f64).map(|f| f as f32).collect())
    }
}

#[async_trait]
impl EmbeddingModel for TwelveLabsVideo {
    fn model_id(&self) -> &str {
        &self.id
    }
    async fn embed(&self, texts: &[String], _purpose: EmbedPurpose, _ctx: &ExecutionContext) -> nexura_core::Result<EmbeddingResult> {
        let mut vectors = Vec::new();
        for t in texts {
            vectors.push(self.embed_one(t).await.map_err(|e| tl_err("TwelveLabs video embeddings", ComponentError::build(scrub(&e.to_string(), &[&self.key]))))?);
        }
        Ok(EmbeddingResult { vectors, usage: None, model: Some(self.model.clone()) })
    }
}

/// `TwelveLabsTextEmbeddings` / `TwelveLabsVideoEmbeddings`.
pub struct TwelveLabsEmbeddings {
    opts: BuiltinOptions,
    video: bool,
}

impl TwelveLabsEmbeddings {
    /// The text (`video == false`) or video component.
    pub fn new(opts: BuiltinOptions, video: bool) -> Self {
        Self { opts, video }
    }
}

#[async_trait]
impl Component for TwelveLabsEmbeddings {
    fn template(&self) -> ComponentTemplate {
        let models = ["Marengo-retrieval-2.7", "marengo3.0"];
        let t = if self.video {
            ComponentTemplate::new("TwelveLabsVideoEmbeddings", "TwelveLabs Video Embeddings", "twelvelabs")
                .description("Generate embeddings from videos using TwelveLabs video embedding models.")
                .input(InputSpec::secret("api_key", "TwelveLabs API Key").required())
                .input(InputSpec::dropdown("model_name", "Model", &models).value(json!("Marengo-retrieval-2.7")))
                .input(InputSpec::int("request_timeout", "Request Timeout").advanced())
        } else {
            ComponentTemplate::new("TwelveLabsTextEmbeddings", "TwelveLabs Text Embeddings", "twelvelabs")
                .description("Generate embeddings using TwelveLabs text embedding models.")
                .input({ let mut k = InputSpec::secret("api_key", "TwelveLabs API Key").required(); k.value = Some(json!("TWELVELABS_API_KEY")); k })
                .input(InputSpec::dropdown("model", "Model", &models).value(json!("Marengo-retrieval-2.7")))
                .input(InputSpec::int("max_retries", "Max Retries").value(json!(3)).advanced())
                .input(InputSpec::float("request_timeout", "Request Timeout").advanced())
        };
        t.icon("TwelveLabs").output(OutputDef::new("embeddings", "Embeddings", &["Embeddings"]).method("build_embeddings").no_tool())
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let field = if self.video { "model_name" } else { "model" };
        let model = opt(ctx, field)?.unwrap_or_else(|| "Marengo-retrieval-2.7".to_owned());
        if let Some(r) = self.opts.override_embeddings(ctx, &model) {
            return Ok(FlowValue::Embeddings(r?));
        }
        let key = secret_opt(ctx, "api_key").ok_or_else(|| ComponentError::build("TwelveLabs API Key is required"))?;
        let id = format!("twelvelabs:{model}");
        let e: Arc<dyn EmbeddingModel> = if self.video {
            let secs = int_opt(ctx, "request_timeout")?.filter(|s| *s > 0).unwrap_or(600) as u64;
            Arc::new(TwelveLabsVideo { opts: self.opts.clone(), key, model, id, timeout: Duration::from_secs(secs), poll: Duration::from_secs(5), user: ctx.user_id().map(str::to_owned) })
        } else {
            Arc::new(TwelveLabsText { opts: self.opts.clone(), key, model, id })
        };
        Ok(FlowValue::Embeddings(e))
    }
}
