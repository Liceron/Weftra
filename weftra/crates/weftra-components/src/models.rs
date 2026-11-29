//! Language models: provider construction, the unified `LanguageModelComponent` and the per-provider components.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use nexura_core::{BoxDeltaStream, ChatModel, ExecutionContext, GenerationRequest, Message, ModelResponse, ProviderCapabilities, StreamDelta, Usage};
use weftra_core::value::LfMessage;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use nexura_llm::{ModelSettings, ProviderOptions};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use crate::options::BuiltinOptions;
use crate::util::*;

/// A model provider known to the components.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    /// OpenAI.
    OpenAI,
    /// Anthropic.
    Anthropic,
    /// Google Generative AI (Gemini).
    Google,
    /// Ollama.
    Ollama,
    /// Groq (OpenAI-compatible).
    Groq,
    /// Mistral (OpenAI-compatible).
    Mistral,
    /// DeepSeek (OpenAI-compatible).
    DeepSeek,
    /// OpenRouter (OpenAI-compatible).
    OpenRouter,
    /// Amazon Bedrock.
    Bedrock,
    /// Cohere.
    Cohere,
    /// The offline provider served by the model registry (`fake:`).
    Fake,
}

impl Provider {
    /// Every provider.
    pub const ALL: [Provider; 11] = [
        Provider::OpenAI,
        Provider::Anthropic,
        Provider::Google,
        Provider::Ollama,
        Provider::Groq,
        Provider::Mistral,
        Provider::DeepSeek,
        Provider::OpenRouter,
        Provider::Bedrock,
        Provider::Cohere,
        Provider::Fake,
    ];

    /// Display name used in the provider dropdown.
    pub fn label(self) -> &'static str {
        match self {
            Provider::OpenAI => "OpenAI",
            Provider::Anthropic => "Anthropic",
            Provider::Google => "Google Generative AI",
            Provider::Ollama => "Ollama",
            Provider::Groq => "Groq",
            Provider::Mistral => "Mistral",
            Provider::DeepSeek => "DeepSeek",
            Provider::OpenRouter => "OpenRouter",
            Provider::Bedrock => "Amazon Bedrock",
            Provider::Cohere => "Cohere",
            Provider::Fake => "Fake",
        }
    }

    /// Parse a provider name (case-insensitive, common spellings).
    pub fn parse(s: &str) -> Option<Provider> {
        let l = s.trim().to_ascii_lowercase();
        Some(match l.as_str() {
            // Langflow's "OpenAI Compatible": the OpenAI wire protocol at a custom base URL
            "openai" | "azure openai" | "openai compatible" | "openai-compatible" | "openai_compatible" => Provider::OpenAI,
            "anthropic" => Provider::Anthropic,
            "google" | "google generative ai" | "googlegenerativeai" | "gemini" => Provider::Google,
            "ollama" => Provider::Ollama,
            "groq" => Provider::Groq,
            "mistral" | "mistralai" => Provider::Mistral,
            "deepseek" => Provider::DeepSeek,
            "openrouter" => Provider::OpenRouter,
            "amazon bedrock" | "bedrock" | "aws" | "amazon" => Provider::Bedrock,
            "cohere" => Provider::Cohere,
            "fake" => Provider::Fake,
            _ => return None,
        })
    }

    /// Providers whose client is compiled into this build.
    pub fn available() -> Vec<Provider> {
        Provider::ALL.into_iter().filter(|p| p.compiled()).collect()
    }

    fn compiled(self) -> bool {
        match self {
            Provider::OpenAI | Provider::Groq | Provider::Mistral | Provider::DeepSeek | Provider::OpenRouter => cfg!(feature = "openai"),
            Provider::Anthropic => cfg!(feature = "anthropic"),
            Provider::Google => cfg!(feature = "gemini"),
            Provider::Ollama => cfg!(feature = "ollama"),
            Provider::Bedrock => cfg!(feature = "bedrock"),
            Provider::Cohere => cfg!(feature = "cohere"),
            Provider::Fake => true,
        }
    }

    fn default_chat_model(self) -> &'static str {
        match self {
            Provider::OpenAI => "gpt-4o-mini",
            Provider::Anthropic => "claude-sonnet-4-5",
            Provider::Google => "gemini-2.5-flash",
            Provider::Ollama => "llama3.2",
            Provider::Groq => "llama-3.3-70b-versatile",
            Provider::Mistral => "mistral-large-latest",
            Provider::DeepSeek => "deepseek-chat",
            Provider::OpenRouter => "openai/gpt-4o-mini",
            Provider::Bedrock => "anthropic.claude-3-haiku-20240307-v1:0",
            Provider::Cohere => "command-a-03-2025",
            Provider::Fake => "fake-model",
        }
    }

    fn default_embedding_model(self) -> &'static str {
        match self {
            Provider::OpenAI | Provider::Mistral => "text-embedding-3-small",
            Provider::Google => "gemini-embedding-001",
            Provider::Ollama => "nomic-embed-text",
            Provider::Cohere => "embed-english-v3.0",
            Provider::Bedrock => "amazon.titan-embed-text-v2:0",
            _ => "fake-embedding",
        }
    }
}

/// Everything needed to construct a chat or embedding client.
#[derive(Debug, Clone, Default)]
pub struct ModelConfig {
    /// Model name or id.
    pub model: String,
    /// API key (never logged).
    pub api_key: Option<String>,
    /// Base URL / endpoint override.
    pub base_url: Option<String>,
    /// Region (Bedrock).
    pub region: Option<String>,
    /// AWS access key id (Bedrock).
    pub aws_access_key_id: Option<String>,
    /// AWS secret access key (Bedrock).
    pub aws_secret_access_key: Option<String>,
    /// AWS session token (Bedrock).
    pub aws_session_token: Option<String>,
    /// Default sampling settings applied to every request.
    pub settings: ModelSettings,
    /// Embedding dimensions.
    pub dimensions: Option<usize>,
    /// Inputs per embeddings request (Langflow `chunk_size`), when the component sets it.
    pub batch_size: Option<usize>,
    /// Provider options such as Ollama `num_ctx`.
    pub options: Map<String, Value>,
}

/// Applies component-level defaults (temperature, max tokens, ...) to requests that leave them unset, so a
/// `model_output` handle keeps the settings chosen on the component when an agent uses it.
pub struct WithDefaults {
    inner: Arc<dyn ChatModel>,
    settings: ModelSettings,
}

impl WithDefaults {
    /// Wrap `inner`.
    pub fn new(inner: Arc<dyn ChatModel>, settings: ModelSettings) -> Self {
        Self { inner, settings }
    }
    fn prepare(&self, mut req: GenerationRequest) -> nexura_core::Result<GenerationRequest> {
        self.settings.apply_defaults_to(&mut req)?;
        Ok(req)
    }
}

#[async_trait]
impl ChatModel for WithDefaults {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }
    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }
    async fn generate(&self, request: GenerationRequest, ctx: &ExecutionContext) -> nexura_core::Result<ModelResponse> {
        self.inner.generate(self.prepare(request)?, ctx).await
    }
    async fn stream(&self, request: GenerationRequest, ctx: &ExecutionContext) -> nexura_core::Result<BoxDeltaStream> {
        self.inner.stream(self.prepare(request)?, ctx).await
    }
}

#[cfg(any(feature = "openai", feature = "gemini"))]
fn missing_key(p: Provider) -> ComponentError {
    ComponentError::build(format!("{} API key is required (set the API key field or a variable)", p.label()))
}

fn not_compiled(p: Provider) -> ComponentError {
    ComponentError::build(format!("provider '{}' is not available in this build (enable its cargo feature)", p.label()))
}

/// Build a chat client for `provider`. All HTTP goes through `opts.transport`.
pub fn build_chat(provider: Provider, cfg: &ModelConfig, opts: &BuiltinOptions) -> Result<Arc<dyn ChatModel>, ComponentError> {
    let model = if cfg.model.trim().is_empty() { provider.default_chat_model().to_owned() } else { cfg.model.trim().to_owned() };
    let _ = &model;
    let inner: Arc<dyn ChatModel> = match provider {
        #[cfg(feature = "openai")]
        Provider::OpenAI | Provider::Groq | Provider::Mistral | Provider::DeepSeek | Provider::OpenRouter => {
            use nexura_openai::{OpenAIChat, OpenAIConfig, Preset};
            let preset = match provider {
                Provider::OpenAI => Preset::OpenAI,
                Provider::Groq => Preset::Groq,
                Provider::Mistral => Preset::Mistral,
                Provider::DeepSeek => Preset::DeepSeek,
                _ => Preset::OpenRouter,
            };
            let key = cfg.api_key.clone().ok_or_else(|| missing_key(provider))?;
            let mut c = OpenAIConfig::for_preset(preset, Some(key));
            if let Some(b) = cfg.base_url.as_deref().filter(|b| !(provider == Provider::Groq && b.trim_end_matches('/') == "https://api.groq.com")) {
                c = c.with_base_url(b);
            }
            Arc::new(OpenAIChat::new(c, model).with_transport(opts.transport_or_default()))
        }
        #[cfg(feature = "anthropic")]
        Provider::Anthropic => {
            let mut b = nexura_anthropic::AnthropicConfig::builder(model).no_env().transport(opts.transport_or_default());
            if let Some(k) = &cfg.api_key {
                b = b.api_key(k.clone());
            }
            if let Some(u) = &cfg.base_url {
                b = b.base_url(u.clone());
            }
            if let Some(m) = cfg.settings.max_tokens {
                b = b.default_max_tokens(m);
            }
            Arc::new(nexura_anthropic::AnthropicChat::new(b.build().map_err(nx)?))
        }
        #[cfg(feature = "gemini")]
        Provider::Google => {
            let key = cfg.api_key.clone().ok_or_else(|| missing_key(provider))?;
            let mut c = nexura_gemini::GeminiConfig::api_key(key);
            if let Some(u) = &cfg.base_url {
                c = c.with_base_url(u.clone());
            }
            Arc::new(nexura_gemini::GeminiChat::new(model, c, opts.transport_or_default()).map_err(nx)?)
        }
        #[cfg(feature = "ollama")]
        Provider::Ollama => {
            let mut b = nexura_ollama::OllamaConfig::builder(model).no_env().transport(opts.transport_or_default());
            if let Some(u) = &cfg.base_url {
                b = b.base_url(u.clone());
            }
            if let Some(k) = &cfg.api_key {
                b = b.api_key(k.clone());
            }
            for (k, v) in &cfg.options {
                b = b.option(k.clone(), v.clone());
            }
            Arc::new(nexura_ollama::OllamaChat::new(b.build().map_err(nx)?))
        }
        #[cfg(feature = "cohere")]
        Provider::Cohere => {
            let mut b = nexura_cohere::CohereConfig::builder(model).no_env().transport(opts.transport_or_default());
            if let Some(k) = &cfg.api_key {
                b = b.api_key(k.clone());
            }
            if let Some(u) = &cfg.base_url {
                b = b.base_url(u.clone());
            }
            Arc::new(nexura_cohere::CohereChat::new(b.build().map_err(nx)?))
        }
        #[cfg(feature = "bedrock")]
        Provider::Bedrock => Arc::new(nexura_bedrock::BedrockChat::new(bedrock_config(model, cfg, opts)?)),
        Provider::Fake => opts.models.init_chat_model(&format!("fake:{model}"), &ProviderOptions::new()).map_err(nx)?,
        #[allow(unreachable_patterns)]
        other => return Err(not_compiled(other)),
    };
    Ok(Arc::new(WithDefaults::new(inner, cfg.settings.clone())))
}

#[cfg(feature = "bedrock")]
fn bedrock_config(model: String, cfg: &ModelConfig, opts: &BuiltinOptions) -> Result<nexura_bedrock::BedrockConfig, ComponentError> {
    let mut b = nexura_bedrock::BedrockConfig::builder(model).no_env().transport(opts.transport_or_default());
    if let Some(r) = &cfg.region {
        b = b.region(r.clone());
    }
    if let Some(u) = &cfg.base_url {
        b = b.base_url(u.clone());
    }
    if let (Some(ak), Some(sk)) = (&cfg.aws_access_key_id, &cfg.aws_secret_access_key) {
        let mut c = nexura_bedrock::AwsCredentials::new(ak.clone(), sk.clone());
        if let Some(t) = &cfg.aws_session_token {
            c = c.with_session_token(t.clone());
        }
        b = b.credentials(c);
    } else if let Some(k) = &cfg.api_key {
        b = b.bearer_token(k.clone());
    }
    b.build().map_err(nx)
}

/// Build an embedding client for `provider`.
pub fn build_embeddings(provider: Provider, cfg: &ModelConfig, opts: &BuiltinOptions) -> Result<Arc<dyn nexura_core::EmbeddingModel>, ComponentError> {
    let model = if cfg.model.trim().is_empty() { provider.default_embedding_model().to_owned() } else { cfg.model.trim().to_owned() };
    let _ = &model;
    Ok(match provider {
        #[cfg(feature = "openai")]
        Provider::OpenAI | Provider::Mistral => {
            use nexura_openai::{OpenAIConfig, OpenAIEmbeddings, Preset};
            let key = cfg.api_key.clone().ok_or_else(|| missing_key(provider))?;
            let mut c = OpenAIConfig::for_preset(if provider == Provider::Mistral { Preset::Mistral } else { Preset::OpenAI }, Some(key));
            if let Some(b) = &cfg.base_url {
                c = c.with_base_url(b.clone());
            }
            let mut e = OpenAIEmbeddings::new(c, model).with_transport(opts.transport_or_default());
            if let Some(d) = cfg.dimensions {
                e = e.with_dimensions(d);
            }
            if let Some(n) = cfg.batch_size {
                e = e.with_batch_size(n);
            }
            Arc::new(e)
        }
        #[cfg(feature = "gemini")]
        Provider::Google => {
            let key = cfg.api_key.clone().ok_or_else(|| missing_key(provider))?;
            let mut c = nexura_gemini::GeminiConfig::api_key(key);
            if let Some(u) = &cfg.base_url {
                c = c.with_base_url(u.clone());
            }
            let mut e = nexura_gemini::GeminiEmbeddings::new(model, c, opts.transport_or_default()).map_err(nx)?;
            if let Some(d) = cfg.dimensions {
                e = e.with_dimensions(d);
            }
            Arc::new(e)
        }
        #[cfg(feature = "ollama")]
        Provider::Ollama => {
            let mut b = nexura_ollama::OllamaConfig::builder(model).no_env().transport(opts.transport_or_default());
            if let Some(u) = &cfg.base_url {
                b = b.base_url(u.clone());
            }
            if let Some(k) = &cfg.api_key {
                b = b.api_key(k.clone());
            }
            Arc::new(nexura_ollama::OllamaEmbeddings::new(b.build().map_err(nx)?))
        }
        #[cfg(feature = "cohere")]
        Provider::Cohere => {
            let mut b = nexura_cohere::CohereConfig::builder(model).no_env().transport(opts.transport_or_default());
            if let Some(k) = &cfg.api_key {
                b = b.api_key(k.clone());
            }
            if let Some(u) = &cfg.base_url {
                b = b.base_url(u.clone());
            }
            Arc::new(nexura_cohere::CohereEmbeddings::new(b.build().map_err(nx)?))
        }
        #[cfg(feature = "bedrock")]
        Provider::Bedrock => {
            let mut e = nexura_bedrock::BedrockEmbeddings::new(bedrock_config(model, cfg, opts)?).map_err(nx)?;
            if let Some(d) = cfg.dimensions {
                e = e.with_dimensions(d);
            }
            Arc::new(e)
        }
        Provider::Fake => {
            let mut o = ProviderOptions::new();
            if let Some(d) = cfg.dimensions {
                o = o.extra("dimensions", json!(d));
            }
            opts.models.init_embedding_model(&format!("fake:{model}"), &o).map_err(nx)?
        }
        other => return Err(not_compiled(other)),
    })
}

// ---------------------------------------------------------------------------------------------
// Running a model
// ---------------------------------------------------------------------------------------------

/// Generate a reply to `input`, streaming through `ctx.stream_message` when `stream` is set and the model can.
pub async fn run_chat(ctx: &ComponentContext, model: &Arc<dyn ChatModel>, input: &str, system: Option<&str>, stream: bool) -> Result<LfMessage, ComponentError> {
    run_chat_with_images(ctx, model, input, system, stream, Vec::new()).await
}

/// MIME type of an image file name / URL, `None` for anything else.
fn image_mime(name: &str) -> Option<&'static str> {
    let path = name.split(['?', '#']).next().unwrap_or(name);
    match path.rsplit('.').next().map(str::to_ascii_lowercase).as_deref() {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    }
}

/// Image attachments for the files of a `Message` (paths below the file root / host file store, `http(s)` URLs, `data:` URLs
/// and `{path | url | file_path}` objects). Files that are not images are not forwarded; unreadable ones are skipped.
pub(crate) async fn image_attachments(ctx: &ComponentContext, opts: &BuiltinOptions, files: &[Value]) -> Vec<nexura_core::Attachment> {
    use base64::Engine;
    let mut out = Vec::new();
    for f in files {
        let raw = match f {
            Value::String(s) => s.clone(),
            Value::Object(o) => ["path", "file_path", "url"].iter().find_map(|k| o.get(*k).and_then(Value::as_str)).unwrap_or("").to_owned(),
            _ => String::new(),
        };
        if raw.is_empty() {
            continue;
        }
        if let Some(rest) = raw.strip_prefix("data:image/") {
            if let Some((head, data)) = rest.split_once(',') {
                let mime = format!("image/{}", head.trim_end_matches(";base64"));
                out.push(nexura_core::Attachment::base64(mime, data));
            }
            continue;
        }
        let Some(mime) = image_mime(&raw) else { continue };
        if raw.starts_with("http://") || raw.starts_with("https://") {
            out.push(nexura_core::Attachment::url(mime, raw));
            continue;
        }
        let Ok(path) = opts.resolve_user_path(ctx.user_id(), &raw).await else { continue };
        if let Ok(bytes) = tokio::fs::read(&path).await {
            let mut a = nexura_core::Attachment::base64(mime, base64::engine::general_purpose::STANDARD.encode(bytes));
            a.name = path.file_name().map(|n| n.to_string_lossy().into_owned());
            out.push(a);
        }
    }
    out
}

/// Like [`run_chat`] with image attachments on the user message.
pub async fn run_chat_with_images(ctx: &ComponentContext, model: &Arc<dyn ChatModel>, input: &str, system: Option<&str>, stream: bool, images: Vec<nexura_core::Attachment>) -> Result<LfMessage, ComponentError> {
    let mut messages = Vec::new();
    if let Some(s) = system.filter(|s| !s.trim().is_empty()) {
        messages.push(Message::system(s));
    }
    let mut user = Message::user(input);
    for a in images {
        user = user.with_attachment(a);
    }
    messages.push(user);
    let req = GenerationRequest::new(messages);
    let exec = exec_ctx(ctx);
    if stream && model.capabilities().can_stream {
        let deltas = model.stream(req, &exec).await.map_err(nx)?;
        let failure: Arc<Mutex<Option<nexura_core::NexuraError>>> = Arc::new(Mutex::new(None));
        let usage: Arc<Mutex<Option<Usage>>> = Arc::new(Mutex::new(None));
        let (f2, u2) = (failure.clone(), usage.clone());
        let chunks = Box::pin(deltas.filter_map(move |d| {
            let (f, u) = (f2.clone(), u2.clone());
            async move {
                match d {
                    Ok(StreamDelta::TextDelta { text }) => Some(text),
                    Ok(StreamDelta::Usage { usage }) => {
                        *u.lock() = Some(usage);
                        None
                    }
                    Ok(_) => None,
                    Err(e) => {
                        *f.lock() = Some(e);
                        None
                    }
                }
            }
        }));
        let mut m = ctx.stream_message(ai_message(""), chunks).await?;
        if let Some(e) = failure.lock().take() {
            return Err(nx(e));
        }
        if let Some(u) = usage.lock().take() {
            m.properties.insert("usage".into(), serde_json::to_value(u).unwrap_or(Value::Null));
        }
        return Ok(m);
    }
    let resp = model.generate(req, &exec).await.map_err(nx)?;
    let mut m = ai_message(resp.message.text());
    if let Some(u) = &resp.usage {
        m.properties.insert("usage".into(), serde_json::to_value(u).unwrap_or(Value::Null));
    }
    Ok(m)
}

// ---------------------------------------------------------------------------------------------
// Reading model configuration from component inputs
// ---------------------------------------------------------------------------------------------

/// `(provider label, model name)` from a `ModelInput` value: a list of `{name, provider}` objects, one
/// object, or a `provider:model` / `model` string.
pub fn parse_model_value(v: &Value) -> (Option<String>, Option<String>) {
    match v {
        Value::Array(a) => a.first().map(parse_model_value).unwrap_or((None, None)),
        Value::Object(o) => (
            o.get("provider").and_then(Value::as_str).map(str::to_owned).filter(|s| !s.is_empty()),
            o.get("name").or_else(|| o.get("id")).or_else(|| o.get("model_name")).and_then(Value::as_str).map(str::to_owned).filter(|s| !s.is_empty()),
        ),
        Value::String(s) if !s.trim().is_empty() => match s.split_once(':') {
            Some((p, m)) if Provider::parse(p).is_some() => (Some(p.to_owned()), Some(m.to_owned())),
            _ => (None, Some(s.trim().to_owned())),
        },
        _ => (None, None),
    }
}

fn model_value(ctx: &ComponentContext) -> (Option<String>, Option<String>) {
    match ctx.input("model") {
        Some(FlowValue::Json(v)) => parse_model_value(v),
        Some(FlowValue::List(l)) => l.first().map(|x| parse_model_value(&x.to_json_value())).unwrap_or((None, None)),
        Some(FlowValue::Text(s)) => serde_json::from_str::<Value>(s).map(|v| parse_model_value(&v)).unwrap_or_else(|_| parse_model_value(&Value::String(s.clone()))),
        Some(FlowValue::Message(m)) => parse_model_value(&Value::String(m.text.clone())),
        _ => (None, None),
    }
}

/// Settings from the common `temperature` / `max_tokens` fields (blank means unset).
pub(crate) fn common_settings(ctx: &ComponentContext, max_tokens_field: &str) -> Result<ModelSettings, ComponentError> {
    let mut s = ModelSettings::new();
    if let Some(t) = float_opt(ctx, "temperature")? {
        s = s.temperature(t as f32);
    }
    if let Some(m) = int_opt(ctx, max_tokens_field)?.filter(|m| *m > 0) {
        s = s.max_tokens(m as u32);
    }
    if let Some(p) = float_opt(ctx, "top_p")? {
        s = s.top_p(p as f32);
    }
    if let Some(seed) = int_opt(ctx, "seed")?.or(int_opt(ctx, "random_seed")?) {
        s = s.seed(seed);
    }
    Ok(s)
}

/// Model picker labels served by the OpenAI-compatible provider catalog: `(label, catalog slug)`.
pub(crate) const CATALOG_PROVIDERS: &[(&str, &str)] = &[("AI/ML API", "aiml"), ("CometAPI", "cometapi"), ("EmpirioLabs AI", "empiriolabs"), ("MariTalk", "maritalk"), ("Novita AI", "novita"), ("SambaNova", "sambanova")];

/// The catalog slug of a picker label (case-insensitive; also the slug itself).
pub(crate) fn catalog_slug(label: &str) -> Option<&'static str> {
    let l = label.trim().to_ascii_lowercase();
    CATALOG_PROVIDERS.iter().find(|(name, slug)| name.to_ascii_lowercase() == l || *slug == l).map(|(_, slug)| *slug)
}

/// Provider labels offered next to [`Provider::available`] in the model pickers.
pub(crate) fn extra_provider_labels() -> Vec<&'static str> {
    if cfg!(feature = "openai") {
        CATALOG_PROVIDERS.iter().map(|(l, _)| *l).collect()
    } else {
        Vec::new()
    }
}

/// A chat client from a provider catalog row (no environment lookups).
#[cfg(feature = "openai")]
fn catalog_chat(slug: &str, model: &str, key: Option<String>, base: Option<String>, settings: ModelSettings, opts: &BuiltinOptions) -> Result<Arc<dyn ChatModel>, ComponentError> {
    use nexura_openai::{OpenAIChat, OpenAIConfig, ProviderCatalog, SpecOptions};
    let spec = ProviderCatalog::builtin().get(slug).ok_or_else(|| ComponentError::build(format!("provider catalog has no '{slug}' row")))?;
    if model.is_empty() {
        return Err(ComponentError::build(format!("{slug}: select a model")));
    }
    let cfg = OpenAIConfig::from_provider_spec_with(spec, model, SpecOptions { api_key: key, api_base: base, ..SpecOptions::default() }, |_| None).map_err(nx)?;
    let inner: Arc<dyn ChatModel> = Arc::new(OpenAIChat::new(cfg, model).with_transport(opts.transport_or_default()));
    Ok(Arc::new(WithDefaults::new(inner, settings)))
}

#[cfg(not(feature = "openai"))]
fn catalog_chat(slug: &str, _model: &str, _key: Option<String>, _base: Option<String>, _settings: ModelSettings, _opts: &BuiltinOptions) -> Result<Arc<dyn ChatModel>, ComponentError> {
    Err(ComponentError::build(format!("provider '{slug}' is not available in this build (enable the `openai` feature)")))
}

/// Resolve the language model of a component: a connected `LanguageModel` handle wins, otherwise the
/// `model` / `provider` / `model_name` / `api_key` fields are used.
pub fn resolve_language_model(ctx: &ComponentContext, opts: &BuiltinOptions) -> Result<Arc<dyn ChatModel>, ComponentError> {
    if let Some(FlowValue::Model(m)) = ctx.input("model") {
        return Ok(m.clone());
    }
    if let Some(r) = opts.override_chat_model(ctx, &stored_model_name(ctx)) {
        return r;
    }
    let (p_val, m_val) = model_value(ctx);
    let provider_label = opt(ctx, "provider")?.or(p_val);
    let model_name = opt(ctx, "model_name")?.or(m_val);
    let provider = match provider_label.as_deref() {
        Some(l) => Provider::parse(l),
        None => Some(Provider::OpenAI),
    };
    let Some(provider) = provider else {
        let label = provider_label.unwrap_or_default();
        // providers of the model picker that map onto the OpenAI-compatible provider catalog (spec 10, 1.6(b))
        if let Some(slug) = catalog_slug(&label) {
            let settings = common_settings(ctx, "max_tokens")?;
            return catalog_chat(slug, model_name.as_deref().unwrap_or_default(), secret_opt(ctx, "api_key"), opt(ctx, "base_url")?, settings, opts);
        }
        // a provider registered by the host in the model registry
        let spec = format!("{}:{}", label.to_ascii_lowercase(), model_name.unwrap_or_default());
        return opts.models.init_chat_model(&spec, &ProviderOptions::new()).map_err(nx);
    };
    let cfg = ModelConfig {
        model: model_name.unwrap_or_default(),
        api_key: secret_opt(ctx, "api_key"),
        base_url: if provider == Provider::Ollama { opt(ctx, "ollama_base_url")?.or(opt(ctx, "base_url")?) } else { opt(ctx, "base_url")?.or(opt(ctx, "api_base")?) },
        settings: common_settings(ctx, "max_tokens")?,
        ..ModelConfig::default()
    };
    build_chat(provider, &cfg, opts)
}

pub(crate) fn base_inputs() -> Vec<InputSpec> {
    vec![
        InputSpec::message("input_value", "Input").tool_mode(),
        InputSpec::multiline("system_message", "System Message").info("System message to pass to the model.").advanced(),
        InputSpec::bool("stream", "Stream").value(json!(false)).info("Stream the response from the model. Streaming works only in Chat.").advanced(),
    ]
}

pub(crate) fn base_outputs() -> Vec<OutputDef> {
    vec![
        OutputDef::new("text_output", "Model Response", &["Message"]).method("text_response"),
        OutputDef::new("model_output", "Language Model", &["LanguageModel"]).method("build_model").no_tool(),
    ]
}

/// Shared run logic of every language-model component.
pub(crate) async fn run_model_component(ctx: &ComponentContext, opts: &BuiltinOptions, output: &str, model: Arc<dyn ChatModel>) -> Result<FlowValue, ComponentError> {
    if output == "model_output" {
        return Ok(FlowValue::Model(model));
    }
    let input = ctx.input("input_value").map(FlowValue::to_text).transpose()?.unwrap_or_default();
    if input.trim().is_empty() {
        return Err(ComponentError::build("The message you want to send to the model is empty."));
    }
    let system = opt(ctx, "system_message")?;
    // image files of the input message (Langflow "Image Sentiment Analysis"): forwarded to providers that accept images
    let images = match ctx.input("input_value") {
        Some(FlowValue::Message(msg)) if !msg.files.is_empty() => image_attachments(ctx, opts, &msg.files).await,
        _ => Vec::new(),
    };
    let m = run_chat_with_images(ctx, &model, &input, system.as_deref(), bool_or(ctx, "stream", false)?, images).await?;
    ctx.set_status(json!(m.text));
    Ok(FlowValue::Message(m))
}

/// `LanguageModelComponent`: one component with a provider dropdown.
pub struct LanguageModel {
    opts: BuiltinOptions,
}

impl LanguageModel {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

fn default_model_value(p: Provider) -> Value {
    json!([{"name": p.default_chat_model(), "icon": p.label(), "provider": p.label(), "metadata": {}}])
}

#[async_trait]
impl Component for LanguageModel {
    fn template(&self) -> ComponentTemplate {
        let mut labels: Vec<&str> = Provider::available().into_iter().map(Provider::label).collect();
        labels.extend(extra_provider_labels());
        let mut model = InputSpec::new("model", "Language Model", InputKind::Model { model_type: "language".into() }).real_time_refresh().with_input_types(&["LanguageModel"]).info("Select your model provider");
        model.value = Some(default_model_value(Provider::OpenAI));
        let mut ollama = InputSpec::str("ollama_base_url", "Ollama API URL").info("Endpoint of the Ollama API.");
        ollama.hidden = true;
        let mut t = ComponentTemplate::new("LanguageModelComponent", "Language Model", "models_and_agents")
            .description("Runs a language model given a specified provider.")
            .icon("brain-circuit")
            .input(model)
            .input(InputSpec::str("model_name", "Model Name Override").advanced().info("Override the model name of the selection."))
            .input(InputSpec::dropdown("provider", "Provider Override", &labels).value(json!("")).advanced().info("Override the provider of the selection."))
            .input(InputSpec::secret("api_key", "API Key").info("Model Provider API key"))
            .input(InputSpec::str("base_url", "Base URL").advanced().info("Endpoint override for OpenAI-compatible providers."))
            .input(ollama);
        for i in base_inputs() {
            t = t.input(i);
        }
        let mut stream = t.inputs.pop().unwrap();
        stream.advanced = false;
        t = t.input(stream).input(InputSpec::slider("temperature", "Temperature", 0.0, 1.0, 0.01).value(json!(0.1)).info("Controls randomness in responses")).input(InputSpec::int("max_tokens", "Max Tokens").advanced().info("Maximum number of tokens to generate."));
        for o in base_outputs() {
            t = t.output(o);
        }
        t
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let model = resolve_language_model(ctx, &self.opts)?;
        run_model_component(ctx, &self.opts, output, model).await
    }
}

/// Which input fields a per-provider component uses.
struct Spec {
    key: &'static str,
    display: &'static str,
    icon: &'static str,
    category: &'static str,
    model_field: &'static str,
    key_field: &'static str,
    base_field: Option<&'static str>,
    max_tokens_field: &'static str,
}

fn spec(p: Provider) -> Spec {
    let s = |key, display, icon, category, model_field, key_field, base_field, max_tokens_field| Spec { key, display, icon, category, model_field, key_field, base_field, max_tokens_field };
    match p {
        Provider::OpenAI => s("OpenAIModel", "OpenAI", "OpenAI", "openai", "model_name", "api_key", Some("openai_api_base"), "max_tokens"),
        Provider::Anthropic => s("AnthropicModel", "Anthropic", "Anthropic", "anthropic", "model_name", "api_key", Some("base_url"), "max_tokens"),
        Provider::Google => s("GoogleGenerativeAIModel", "Google Generative AI", "GoogleGenerativeAI", "google", "model_name", "api_key", None, "max_output_tokens"),
        Provider::Ollama => s("OllamaModel", "Ollama", "Ollama", "ollama", "model_name", "api_key", Some("base_url"), "max_tokens"),
        Provider::Groq => s("GroqModel", "Groq", "Groq", "groq", "model_name", "api_key", Some("base_url"), "max_tokens"),
        Provider::Mistral => s("MistralModel", "MistralAI", "MistralAI", "mistral", "model_name", "api_key", Some("mistral_api_base"), "max_tokens"),
        Provider::DeepSeek => s("DeepSeekModelComponent", "DeepSeek", "DeepSeek", "deepseek", "model_name", "api_key", Some("api_base"), "max_tokens"),
        Provider::OpenRouter => s("OpenRouterComponent", "OpenRouter", "OpenRouter", "openrouter", "model_name", "api_key", None, "max_tokens"),
        Provider::Bedrock => s("AmazonBedrockModel", "Amazon Bedrock", "Amazon", "amazon", "model_id", "aws_secret_access_key", Some("endpoint_url"), "max_tokens"),
        Provider::Cohere => s("CohereModel", "Cohere Language Models", "Cohere", "cohere", "model_name", "cohere_api_key", None, "max_tokens"),
        Provider::Fake => s("FakeModel", "Fake Model", "bot", "models_and_agents", "model_name", "api_key", None, "max_tokens"),
    }
}

fn provider_inputs(p: Provider) -> Vec<InputSpec> {
    let sp = spec(p);
    let model_dd = |default: &str, opts: &[&str]| InputSpec::dropdown(sp.model_field, if p == Provider::Bedrock { "Model ID" } else { "Model Name" }, opts).value(json!(default));
    let key = |display: &str, default: Option<&str>| {
        let mut k = InputSpec::secret(sp.key_field, display);
        if let Some(d) = default {
            k.value = Some(json!(d));
        }
        k
    };
    let temp = |default: f64, max: f64| InputSpec::slider("temperature", "Temperature", 0.0, max, 0.01).value(json!(default));
    let max_tokens = |name: &str, label: &str| InputSpec::int(name, label).advanced().info("The maximum number of tokens to generate. Set to 0 for unlimited tokens.");
    let mut v = match p {
        Provider::OpenAI => vec![
            max_tokens("max_tokens", "Max Tokens"),
            InputSpec::dict("model_kwargs", "Model Kwargs").advanced(),
            InputSpec::bool("json_mode", "JSON Mode").advanced().info("If True, it will output JSON regardless of passing a schema."),
            model_dd("gpt-4o-mini", &["gpt-4o-mini", "gpt-4o", "gpt-4.1", "gpt-4.1-mini", "o3-mini"]),
            InputSpec::str("openai_api_base", "OpenAI API Base").advanced().info("The base URL of the OpenAI API."),
            key("OpenAI API Key", Some("OPENAI_API_KEY")),
            temp(0.1, 2.0),
            InputSpec::int("seed", "Seed").advanced(),
            InputSpec::int("max_retries", "Max Retries").advanced(),
            InputSpec::int("timeout", "Timeout").advanced(),
        ],
        Provider::Anthropic => vec![
            max_tokens("max_tokens", "Max Tokens").value(json!(4096)),
            model_dd("claude-sonnet-4-5", &["claude-sonnet-4-5", "claude-opus-4-1", "claude-3-5-haiku-latest"]),
            key("Anthropic API Key", None).required(),
            temp(0.1, 1.0),
            InputSpec::message_text("base_url", "Anthropic API URL").value(json!("https://api.anthropic.com")).real_time_refresh().info("Endpoint of the Anthropic API."),
            InputSpec::bool("tool_model_enabled", "Enable Tool Models").value(json!(false)),
        ],
        Provider::Google => vec![
            max_tokens("max_output_tokens", "Max Output Tokens"),
            model_dd("gemini-2.5-flash", &["gemini-2.5-pro", "gemini-2.5-flash", "gemini-2.0-flash"]),
            key("Google API Key", None).required(),
            InputSpec::float("top_p", "Top P").advanced(),
            temp(0.1, 2.0),
            InputSpec::int("n", "N").advanced(),
            InputSpec::int("top_k", "Top K").advanced(),
            InputSpec::bool("tool_model_enabled", "Tool Model Enabled").value(json!(false)),
        ],
        Provider::Ollama => vec![
            InputSpec::str("base_url", "Ollama API URL").value(json!("http://localhost:11434")),
            InputSpec::dropdown("model_name", "Model Name", &[]).real_time_refresh().value(json!("llama3.2")),
            { let mut k = InputSpec::secret("api_key", "Ollama API Key").real_time_refresh(); k.load_from_db = false; k },
            temp(0.1, 1.0),
            InputSpec::int("num_ctx", "Context Window Size").advanced(),
            InputSpec::int("num_gpu", "Number of GPUs").advanced(),
            InputSpec::int("num_thread", "Number of Threads").advanced(),
            InputSpec::int("repeat_last_n", "Repeat Last N").advanced(),
            InputSpec::float("repeat_penalty", "Repeat Penalty").advanced(),
            InputSpec::float("top_p", "Top P").advanced(),
            InputSpec::bool("tool_model_enabled", "Tool Model Enabled").value(json!(true)),
        ],
        Provider::Groq => vec![
            key("Groq API Key", None),
            InputSpec::message_text("base_url", "Groq API Base").value(json!("https://api.groq.com")).advanced(),
            max_tokens("max_tokens", "Max Output Tokens"),
            temp(0.1, 1.0),
            InputSpec::int("n", "N").advanced(),
            model_dd("llama-3.3-70b-versatile", &["llama-3.3-70b-versatile", "llama-3.1-8b-instant", "mixtral-8x7b-32768"]),
            InputSpec::bool("tool_model_enabled", "Enable Tool Models").value(json!(false)),
        ],
        Provider::Mistral => vec![
            max_tokens("max_tokens", "Max Tokens"),
            model_dd("mistral-large-latest", &["open-mistral-7b", "mistral-small-latest", "mistral-large-latest", "codestral-latest"]),
            InputSpec::str("mistral_api_base", "Mistral API Base").advanced(),
            key("Mistral API Key", None).required(),
            InputSpec::float("temperature", "Temperature").value(json!(0.1)),
            InputSpec::int("max_retries", "Max Retries").advanced(),
            InputSpec::int("timeout", "Timeout").advanced(),
            InputSpec::float("top_p", "Top P").advanced(),
            InputSpec::int("random_seed", "Random Seed").value(json!(1)),
            InputSpec::bool("safe_mode", "Safe Mode").advanced(),
        ],
        Provider::DeepSeek => vec![
            max_tokens("max_tokens", "Max Tokens"),
            InputSpec::dict("model_kwargs", "Model Kwargs").advanced(),
            InputSpec::bool("json_mode", "JSON Mode").advanced(),
            model_dd("deepseek-chat", &["deepseek-chat", "deepseek-reasoner"]),
            InputSpec::str("api_base", "DeepSeek API Base").advanced(),
            key("DeepSeek API Key", None),
            temp(1.0, 2.0),
            InputSpec::int("seed", "Seed").advanced(),
        ],
        Provider::OpenRouter => vec![
            key("API Key", None).required(),
            InputSpec::dropdown("model_name", "Model", &[]).value(json!("openai/gpt-4o-mini")).real_time_refresh(),
            temp(0.7, 2.0),
            max_tokens("max_tokens", "Max Tokens"),
        ],
        Provider::Bedrock => vec![
            model_dd("anthropic.claude-3-haiku-20240307-v1:0", &["anthropic.claude-3-haiku-20240307-v1:0", "anthropic.claude-3-5-sonnet-20241022-v2:0", "amazon.nova-lite-v1:0"]),
            InputSpec::secret("aws_access_key_id", "AWS Access Key ID").value(json!("AWS_ACCESS_KEY_ID")),
            InputSpec::secret("aws_secret_access_key", "AWS Secret Access Key").value(json!("AWS_SECRET_ACCESS_KEY")),
            InputSpec::secret("aws_session_token", "AWS Session Token").advanced(),
            InputSpec::secret("credentials_profile_name", "Credentials Profile Name").advanced(),
            InputSpec::dropdown("region_name", "Region Name", &["us-east-1", "us-west-2", "eu-west-1", "eu-central-1", "ap-southeast-1"]).value(json!("us-east-1")),
            InputSpec::dict("model_kwargs", "Model Kwargs").advanced(),
            InputSpec::message_text("endpoint_url", "Endpoint URL").advanced(),
            temp(0.7, 1.0),
            max_tokens("max_tokens", "Max Tokens"),
        ],
        Provider::Cohere => vec![
            key("Cohere API Key", Some("COHERE_API_KEY")),
            model_dd("command-a-03-2025", &["command-a-03-2025", "command-r-plus", "command-r"]),
            temp(0.75, 1.0),
            max_tokens("max_tokens", "Max Tokens"),
        ],
        Provider::Fake => vec![model_dd("fake-model", &["fake-model"]), temp(0.1, 2.0), max_tokens("max_tokens", "Max Tokens")],
    };
    v.extend(base_inputs());
    v
}

/// A per-provider language model component (`OpenAIModel`, `AnthropicModel`, ...).
pub struct ProviderModel {
    opts: BuiltinOptions,
    provider: Provider,
}

impl ProviderModel {
    /// Create the component of `provider`.
    pub fn new(opts: BuiltinOptions, provider: Provider) -> Self {
        Self { opts, provider }
    }

    fn config(&self, ctx: &ComponentContext) -> Result<ModelConfig, ComponentError> {
        let sp = spec(self.provider);
        let mut cfg = ModelConfig {
            model: opt(ctx, sp.model_field)?.unwrap_or_default(),
            api_key: secret_opt(ctx, sp.key_field),
            base_url: match sp.base_field {
                Some(f) => opt(ctx, f)?,
                None => None,
            },
            settings: common_settings(ctx, sp.max_tokens_field)?,
            ..ModelConfig::default()
        };
        if let Some(Value::Object(m)) = ctx.input("model_kwargs").map(FlowValue::to_json_value) {
            for (k, v) in m {
                cfg.settings = cfg.settings.extra_field(k, v);
            }
        }
        match self.provider {
            Provider::Bedrock => {
                cfg.api_key = None;
                cfg.region = opt(ctx, "region_name")?;
                cfg.aws_access_key_id = secret_opt(ctx, "aws_access_key_id");
                cfg.aws_secret_access_key = secret_opt(ctx, "aws_secret_access_key");
                cfg.aws_session_token = secret_opt(ctx, "aws_session_token");
            }
            Provider::Ollama => {
                for k in ["num_ctx", "num_gpu", "num_thread", "repeat_last_n"] {
                    if let Some(v) = int_opt(ctx, k)? {
                        cfg.options.insert(k.into(), json!(v));
                    }
                }
                if let Some(v) = float_opt(ctx, "repeat_penalty")? {
                    cfg.options.insert("repeat_penalty".into(), json!(v));
                }
            }
            Provider::Google => {
                if let Some(k) = int_opt(ctx, "top_k")?.filter(|k| *k > 0) {
                    cfg.settings.top_k = Some(k as u32);
                }
            }
            _ => {}
        }
        Ok(cfg)
    }
}

#[async_trait]
impl Component for ProviderModel {
    fn template(&self) -> ComponentTemplate {
        let sp = spec(self.provider);
        let mut t = ComponentTemplate::new(sp.key, sp.display, sp.category).icon(sp.icon).description(&format!("Generate text using {} LLMs.", sp.display));
        t.inputs = provider_inputs(self.provider);
        for o in base_outputs() {
            t = t.output(o);
        }
        t
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let model = match self.opts.override_chat_model(ctx, &opt(ctx, spec(self.provider).model_field)?.unwrap_or_default()) {
            Some(r) => r?,
            None => build_chat(self.provider, &self.config(ctx)?, &self.opts)?,
        };
        run_model_component(ctx, &self.opts, output, model).await
    }
}
