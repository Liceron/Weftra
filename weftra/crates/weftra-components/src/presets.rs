//! Provider presets: `AzureOpenAIModel`, `xAIModel`, `PerplexityModel`, `NVIDIAModelComponent`, `HuggingFaceModel` and
//! `VertexAiModel`, plus the matching embeddings components (`AzureOpenAIEmbeddings`, `NVIDIAEmbeddingsComponent`,
//! `VertexAIEmbeddings`).
//!
//! The OpenAI-compatible presets come from `nexura-openai` and Vertex AI from `nexura-gemini`. Templates are always
//! available so exported flows render; each provider constructor exists only with its cargo feature (`azure`, `xai`,
//! `perplexity`, `nvidia`, `huggingface`, `vertex`).

use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::{ChatModel, EmbeddingModel};
#[cfg(feature = "nvidia")]
use nexura_core::{EmbedPurpose, EmbeddingResult, ExecutionContext};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use nexura_llm::ModelSettings;
use serde_json::{json, Value};

use crate::models::{base_inputs, base_outputs, common_settings, run_model_component};
use crate::options::BuiltinOptions;
use crate::util::*;

/// Azure OpenAI API version default (matches `nexura_openai::DEFAULT_AZURE_API_VERSION`).
const AZURE_API_VERSION: &str = "2024-10-21";
/// NVIDIA NIM hosted catalog (Langflow default).
const NVIDIA_BASE_URL: &str = "https://integrate.api.nvidia.com/v1";
/// Hugging Face model used when none is selected (Langflow default).
const HF_DEFAULT_MODEL: &str = "meta-llama/Llama-3.3-70B-Instruct";

#[allow(dead_code)]
fn not_compiled(label: &str, feature: &str) -> ComponentError {
    ComponentError::build(format!("{label} support is not compiled in (enable the `{feature}` feature)"))
}

/// Define a provider constructor that exists only with its cargo feature.
macro_rules! gated {
    ($feature:literal, $label:literal, fn $name:ident($($arg:ident : $ty:ty),*) -> $ret:ty $body:block) => {
        #[cfg(feature = $feature)]
        fn $name($($arg: $ty),*) -> $ret $body

        #[cfg(not(feature = $feature))]
        #[allow(unused_variables)]
        fn $name($($arg: $ty),*) -> $ret {
            Err(not_compiled($label, $feature))
        }
    };
}

/// Required text input. (Used only by the enabled providers.)
#[allow(dead_code)]
fn required(ctx: &ComponentContext, name: &str, label: &str) -> Result<String, ComponentError> {
    opt(ctx, name)?.ok_or_else(|| ComponentError::build(format!("{label} is required")))
}

/// Required secret input. (Used only by the enabled providers.)
#[allow(dead_code)]
fn required_secret(ctx: &ComponentContext, name: &str, label: &str) -> Result<String, ComponentError> {
    secret_opt(ctx, name).ok_or_else(|| ComponentError::build(format!("{label} is required")))
}

/// Copy the `model_kwargs` dict into the request settings (sent as extra body fields).
pub(crate) fn with_model_kwargs(ctx: &ComponentContext, mut settings: ModelSettings) -> ModelSettings {
    if let Some(Value::Object(m)) = ctx.input("model_kwargs").map(FlowValue::to_json_value) {
        for (k, v) in m {
            settings = settings.extra_field(k, v);
        }
    }
    settings
}

/// Vertex AI configuration: the service account key (JSON text, or a path under the file root), the project
/// (the key's `project_id` unless set) and the location.
#[cfg(feature = "vertex")]
pub(crate) fn vertex_config(opts: &BuiltinOptions, ctx: &ComponentContext) -> Result<nexura_gemini::GeminiConfig, ComponentError> {
    // The credential is a secret: failures are reported with this fixed text, never with the value or a path built from it.
    const BAD_CREDENTIALS: &str = "Credentials must be the service account key JSON, or a path to the key file under the file root";
    let raw = required_secret(ctx, "credentials", "Credentials (service account key)")?;
    let json_text = if raw.starts_with('{') {
        raw
    } else {
        let path = opts.resolve_server_path(&raw).map_err(|_| ComponentError::build(BAD_CREDENTIALS))?;
        std::fs::read_to_string(&path).map_err(|_| ComponentError::build(BAD_CREDENTIALS))?
    };
    let key = nexura_gemini::ServiceAccountKey::from_json(&json_text).map_err(|_| ComponentError::build(BAD_CREDENTIALS))?;
    let tokens = nexura_gemini::ServiceAccountTokenProvider::new(key, opts.transport_or_default()).map_err(|_| ComponentError::build(BAD_CREDENTIALS))?;
    let project = match opt(ctx, "project")? {
        Some(p) => p,
        None => tokens.project_id().map(str::to_owned).ok_or_else(|| ComponentError::build("Project is required (the service account key has no project_id)"))?,
    };
    let location = opt(ctx, "location")?.unwrap_or_else(|| "us-central1".to_owned());
    Ok(nexura_gemini::GeminiConfig::vertex(project, location, Arc::new(tokens)))
}

gated!("azure", "Azure OpenAI", fn azure_chat(opts: &BuiltinOptions, ctx: &ComponentContext, settings: ModelSettings) -> Result<Arc<dyn ChatModel>, ComponentError> {
    use crate::models::WithDefaults;
    use nexura_openai::{OpenAIChat, OpenAIConfig};
    let endpoint = required(ctx, "azure_endpoint", "Azure Endpoint")?;
    let deployment = required(ctx, "azure_deployment", "Deployment Name")?;
    let key = required_secret(ctx, "api_key", "Azure Chat OpenAI API Key")?;
    let api_version = opt(ctx, "api_version")?.unwrap_or_else(|| AZURE_API_VERSION.to_owned());
    let cfg = OpenAIConfig::azure_openai(endpoint, deployment.clone(), api_version, key);
    let inner: Arc<dyn ChatModel> = Arc::new(OpenAIChat::new(cfg, deployment).with_transport(opts.transport_or_default()));
    Ok(Arc::new(WithDefaults::new(inner, settings)))
});

gated!("xai", "xAI", fn xai_chat(opts: &BuiltinOptions, ctx: &ComponentContext, settings: ModelSettings) -> Result<Arc<dyn ChatModel>, ComponentError> {
    use crate::models::WithDefaults;
    use nexura_openai::{OpenAIChat, OpenAIConfig};
    let key = required_secret(ctx, "api_key", "xAI API Key")?;
    let mut cfg = OpenAIConfig::xai(key);
    if let Some(b) = opt(ctx, "base_url")? {
        cfg = cfg.with_base_url(b);
    }
    let model = opt(ctx, "model_name")?.unwrap_or_else(|| "grok-2-latest".to_owned());
    let inner: Arc<dyn ChatModel> = Arc::new(OpenAIChat::new(cfg, model).with_transport(opts.transport_or_default()));
    Ok(Arc::new(WithDefaults::new(inner, settings)))
});

gated!("perplexity", "Perplexity", fn perplexity_chat(opts: &BuiltinOptions, ctx: &ComponentContext, settings: ModelSettings) -> Result<Arc<dyn ChatModel>, ComponentError> {
    use crate::models::WithDefaults;
    use nexura_openai::{OpenAIChat, OpenAIConfig};
    let key = required_secret(ctx, "api_key", "Perplexity API Key")?;
    let model = opt(ctx, "model_name")?.unwrap_or_else(|| "llama-3.1-sonar-small-128k-online".to_owned());
    let inner: Arc<dyn ChatModel> = Arc::new(OpenAIChat::new(OpenAIConfig::perplexity(key), model).with_transport(opts.transport_or_default()));
    Ok(Arc::new(WithDefaults::new(inner, settings)))
});

/// Prepends the NIM `detailed thinking on` system message to every request.
#[cfg(feature = "nvidia")]
struct DetailedThinking {
    inner: Arc<dyn ChatModel>,
}

#[cfg(feature = "nvidia")]
impl DetailedThinking {
    fn prepare(mut req: nexura_core::GenerationRequest) -> nexura_core::GenerationRequest {
        req.messages.insert(0, nexura_core::Message::system("detailed thinking on"));
        req
    }
}

#[cfg(feature = "nvidia")]
#[async_trait]
impl ChatModel for DetailedThinking {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }
    fn capabilities(&self) -> nexura_core::ProviderCapabilities {
        self.inner.capabilities()
    }
    async fn generate(&self, request: nexura_core::GenerationRequest, ctx: &ExecutionContext) -> nexura_core::Result<nexura_core::ModelResponse> {
        self.inner.generate(Self::prepare(request), ctx).await
    }
    async fn stream(&self, request: nexura_core::GenerationRequest, ctx: &ExecutionContext) -> nexura_core::Result<nexura_core::BoxDeltaStream> {
        self.inner.stream(Self::prepare(request), ctx).await
    }
}

gated!("nvidia", "NVIDIA", fn nvidia_chat(opts: &BuiltinOptions, ctx: &ComponentContext, settings: ModelSettings) -> Result<Arc<dyn ChatModel>, ComponentError> {
    use crate::models::WithDefaults;
    use nexura_openai::{OpenAIChat, OpenAIConfig};
    let model = required(ctx, "model_name", "Model Name")?;
    let mut cfg = OpenAIConfig::nvidia_nim(secret_opt(ctx, "api_key").unwrap_or_default());
    cfg = cfg.with_base_url(opt(ctx, "base_url")?.unwrap_or_else(|| NVIDIA_BASE_URL.to_owned()));
    let mut inner: Arc<dyn ChatModel> = Arc::new(OpenAIChat::new(cfg, model).with_transport(opts.transport_or_default()));
    if bool_or(ctx, "detailed_thinking", false)? {
        inner = Arc::new(DetailedThinking { inner });
    }
    Ok(Arc::new(WithDefaults::new(inner, settings)))
});

gated!("huggingface", "Hugging Face", fn huggingface_chat(opts: &BuiltinOptions, ctx: &ComponentContext, settings: ModelSettings) -> Result<Arc<dyn ChatModel>, ComponentError> {
    use crate::models::WithDefaults;
    use nexura_openai::{OpenAIChat, OpenAIConfig};
    let token = required_secret(ctx, "huggingfacehub_api_token", "HuggingFace HubAPI Token")?;
    let model = match opt(ctx, "custom_model")? {
        Some(m) => m,
        None => opt(ctx, "model_id")?.unwrap_or_else(|| HF_DEFAULT_MODEL.to_owned()),
    };
    let inner: Arc<dyn ChatModel> = Arc::new(OpenAIChat::new(OpenAIConfig::huggingface_router(token), model).with_transport(opts.transport_or_default()));
    Ok(Arc::new(WithDefaults::new(inner, settings)))
});

gated!("vertex", "Vertex AI", fn vertex_chat(opts: &BuiltinOptions, ctx: &ComponentContext, settings: ModelSettings) -> Result<Arc<dyn ChatModel>, ComponentError> {
    use crate::models::WithDefaults;
    let cfg = vertex_config(opts, ctx)?;
    let model = opt(ctx, "model_name")?.unwrap_or_else(|| "gemini-1.5-pro".to_owned());
    let inner: Arc<dyn ChatModel> = Arc::new(nexura_gemini::GeminiChat::new(model, cfg, opts.transport_or_default()).map_err(nx)?);
    Ok(Arc::new(WithDefaults::new(inner, settings)))
});

/// Preset language model families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetModelKind {
    /// Azure OpenAI deployments (`AzureOpenAIModel`).
    Azure,
    /// xAI Grok (`xAIModel`).
    XAi,
    /// Perplexity Sonar (`PerplexityModel`).
    Perplexity,
    /// NVIDIA NIM (`NVIDIAModelComponent`).
    Nvidia,
    /// Hugging Face Inference Providers router (`HuggingFaceModel`).
    HuggingFace,
    /// Vertex AI Gemini (`VertexAiModel`).
    Vertex,
}

impl PresetModelKind {
    fn key(self) -> &'static str {
        match self {
            Self::Azure => "AzureOpenAIModel",
            Self::XAi => "xAIModel",
            Self::Perplexity => "PerplexityModel",
            Self::Nvidia => "NVIDIAModelComponent",
            Self::HuggingFace => "HuggingFaceModel",
            Self::Vertex => "VertexAiModel",
        }
    }
    fn display(self) -> &'static str {
        match self {
            Self::Azure => "Azure OpenAI",
            Self::XAi => "xAI",
            Self::Perplexity => "Perplexity",
            Self::Nvidia => "NVIDIA",
            Self::HuggingFace => "Hugging Face",
            Self::Vertex => "Vertex AI",
        }
    }
    fn icon(self) -> &'static str {
        match self {
            Self::Azure => "Azure",
            Self::XAi => "xAI",
            Self::Perplexity => "Perplexity",
            Self::Nvidia => "NVIDIA",
            Self::HuggingFace => "HuggingFace",
            Self::Vertex => "VertexAI",
        }
    }
    fn inputs(self) -> Vec<InputSpec> {
        match self {
            Self::Azure => vec![
                InputSpec::message_text("azure_endpoint", "Azure Endpoint").required().info("Your Azure OpenAI resource endpoint, e.g. https://<resource>.openai.azure.com"),
                InputSpec::message_text("azure_deployment", "Deployment Name").required(),
                InputSpec::secret("api_key", "Azure Chat OpenAI API Key").required(),
                InputSpec::str("api_version", "API Version").value(json!(AZURE_API_VERSION)).advanced(),
                InputSpec::slider("temperature", "Temperature", 0.0, 2.0, 0.01).value(json!(1.0)),
                InputSpec::int("max_tokens", "Max Tokens").advanced(),
                InputSpec::dict("model_kwargs", "Model Kwargs").advanced(),
            ],
            Self::XAi => vec![
                InputSpec::int("max_tokens", "Max Tokens").advanced(),
                InputSpec::dict("model_kwargs", "Model Kwargs").advanced(),
                InputSpec::dropdown("model_name", "Model Name", &["grok-2-latest"]).value(json!("grok-2-latest")),
                InputSpec::message_text("base_url", "xAI API Base").value(json!("https://api.x.ai/v1")).advanced(),
                InputSpec::secret("api_key", "xAI API Key").value(json!("XAI_API_KEY")).required(),
                InputSpec::slider("temperature", "Temperature", 0.0, 2.0, 0.01).value(json!(0.1)).advanced(),
                InputSpec::int("seed", "Seed").value(json!(1)).advanced(),
            ],
            Self::Perplexity => vec![
                InputSpec::int("max_tokens", "Max Output Tokens"),
                InputSpec::dropdown(
                    "model_name",
                    "Model Name",
                    &[
                        "llama-3.1-sonar-small-128k-online",
                        "llama-3.1-sonar-large-128k-online",
                        "llama-3.1-sonar-huge-128k-online",
                        "llama-3.1-sonar-small-128k-chat",
                        "llama-3.1-sonar-large-128k-chat",
                        "llama-3.1-8b-instruct",
                        "llama-3.1-70b-instruct",
                    ],
                )
                .value(json!("llama-3.1-sonar-small-128k-online")),
                InputSpec::secret("api_key", "Perplexity API Key").required(),
                InputSpec::slider("temperature", "Temperature", 0.0, 2.0, 0.05).value(json!(0.75)),
                InputSpec::float("top_p", "Top P").advanced(),
            ],
            Self::Nvidia => vec![
                InputSpec::int("max_tokens", "Max Tokens").advanced(),
                InputSpec::dropdown("model_name", "Model Name", &[]).real_time_refresh(),
                InputSpec::message_text("base_url", "NVIDIA Base URL").value(json!(NVIDIA_BASE_URL)),
                InputSpec::secret("api_key", "NVIDIA API Key").value(json!("NVIDIA_API_KEY")),
                InputSpec::slider("temperature", "Temperature", 0.0, 1.0, 0.01).value(json!(0.1)).advanced(),
                InputSpec::int("seed", "Seed").value(json!(1)).advanced(),
                InputSpec::bool("detailed_thinking", "Detailed Thinking").value(json!(false)).advanced().info("If true, the model gets the system message `detailed thinking on` (NIM reasoning models)."),
                InputSpec::bool("tool_model_enabled", "Enable Tool Models").value(json!(false)).advanced().info("Accepted for parity; models are filtered by the provider."),
            ],
            Self::HuggingFace => vec![
                InputSpec::dropdown(
                    "model_id",
                    "Model ID",
                    &[
                        HF_DEFAULT_MODEL,
                        "mistralai/Mixtral-8x7B-Instruct-v0.1",
                        "mistralai/Mistral-7B-Instruct-v0.3",
                        "meta-llama/Llama-3.1-8B-Instruct",
                        "Qwen/Qwen2.5-Coder-32B-Instruct",
                        "Qwen/QwQ-32B-Preview",
                        "openai-community/gpt2",
                    ],
                )
                .value(json!(HF_DEFAULT_MODEL)),
                InputSpec::str("custom_model", "Custom Model ID").info("Used instead of Model ID when set."),
                InputSpec::int("max_new_tokens", "Max New Tokens").value(json!(512)),
                InputSpec::float("top_p", "Top P").value(json!(0.95)).advanced(),
                InputSpec::slider("temperature", "Temperature", 0.0, 2.0, 0.01).value(json!(0.8)).advanced(),
                InputSpec::secret("huggingfacehub_api_token", "HuggingFace HubAPI Token").required(),
            ],
            Self::Vertex => vec![
                InputSpec::secret("credentials", "Credentials").info("Service account key JSON, or a path to the key file under the file root."),
                InputSpec::message_text("model_name", "Model Name").value(json!("gemini-1.5-pro")),
                InputSpec::str("project", "Project").advanced().info("Defaults to the project_id of the service account key."),
                InputSpec::str("location", "Location").value(json!("us-central1")).advanced(),
                InputSpec::int("max_output_tokens", "Max Output Tokens").advanced(),
                InputSpec::float("temperature", "Temperature").value(json!(0.0)),
                InputSpec::int("top_k", "Top K").advanced(),
                InputSpec::float("top_p", "Top P").value(json!(0.95)).advanced(),
            ],
        }
    }
    /// Settings field carrying the output-token limit.
    fn max_tokens_field(self) -> &'static str {
        match self {
            Self::Vertex => "max_output_tokens",
            Self::HuggingFace => "max_new_tokens",
            _ => "max_tokens",
        }
    }
}

/// A preset language model component.
pub struct PresetModel {
    opts: BuiltinOptions,
    kind: PresetModelKind,
}

impl PresetModel {
    /// Create the component of `kind`.
    pub fn new(opts: BuiltinOptions, kind: PresetModelKind) -> Self {
        Self { opts, kind }
    }

    fn build(&self, ctx: &ComponentContext) -> Result<Arc<dyn ChatModel>, ComponentError> {
        let mut settings = common_settings(ctx, self.kind.max_tokens_field())?;
        if self.kind == PresetModelKind::Vertex {
            if let Some(k) = int_opt(ctx, "top_k")?.filter(|k| *k > 0) {
                settings.top_k = Some(k as u32);
            }
        }
        if matches!(self.kind, PresetModelKind::Azure | PresetModelKind::XAi) {
            settings = with_model_kwargs(ctx, settings);
        }
        match self.kind {
            PresetModelKind::Azure => azure_chat(&self.opts, ctx, settings),
            PresetModelKind::XAi => xai_chat(&self.opts, ctx, settings),
            PresetModelKind::Perplexity => perplexity_chat(&self.opts, ctx, settings),
            PresetModelKind::Nvidia => nvidia_chat(&self.opts, ctx, settings),
            PresetModelKind::HuggingFace => huggingface_chat(&self.opts, ctx, settings),
            PresetModelKind::Vertex => vertex_chat(&self.opts, ctx, settings),
        }
    }
}

#[async_trait]
impl Component for PresetModel {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new(self.kind.key(), self.kind.display(), "models_and_agents").icon(self.kind.icon()).description(&format!("Generate text using {} models.", self.kind.display()));
        for i in self.kind.inputs() {
            t = t.input(i);
        }
        for i in base_inputs() {
            t = t.input(i);
        }
        for o in base_outputs() {
            t = t.output(o);
        }
        t
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let model = match self.opts.override_chat_model(ctx, &opt(ctx, "model_name")?.unwrap_or_default()) {
            Some(r) => r?,
            None => self.build(ctx)?,
        };
        run_model_component(ctx, &self.opts, output, model).await
    }
}

/// Preset embedding families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetEmbeddingKind {
    /// Azure OpenAI embeddings (`AzureOpenAIEmbeddings`).
    Azure,
    /// NVIDIA NIM embeddings (`NVIDIAEmbeddingsComponent`).
    Nvidia,
    /// Vertex AI text embeddings (`VertexAIEmbeddings`).
    Vertex,
}

gated!("azure", "Azure OpenAI", fn azure_embeddings(opts: &BuiltinOptions, ctx: &ComponentContext) -> Result<Arc<dyn EmbeddingModel>, ComponentError> {
    use nexura_openai::{OpenAIConfig, OpenAIEmbeddings};
    let model = opt(ctx, "model")?.unwrap_or_else(|| "text-embedding-3-small".to_owned());
    let endpoint = required(ctx, "azure_endpoint", "Azure Endpoint")?;
    let deployment = required(ctx, "azure_deployment", "Deployment Name")?;
    let key = required_secret(ctx, "api_key", "Azure OpenAI API Key")?;
    let api_version = opt(ctx, "api_version")?.unwrap_or_else(|| AZURE_API_VERSION.to_owned());
    let mut e = OpenAIEmbeddings::new(OpenAIConfig::azure_openai(endpoint, deployment, api_version, key), model).with_transport(opts.transport_or_default());
    if let Some(d) = int_opt(ctx, "dimensions")?.filter(|d| *d > 0) {
        e = e.with_dimensions(d as usize);
    }
    Ok(Arc::new(e))
});

#[cfg(feature = "nvidia")]
/// NVIDIA embeddings: NIM asks for `input_type` `query` for search queries and `passage` for documents, so one
/// client per type is routed by the purpose of each call.
struct InputTypeEmbeddings {
    model: String,
    query: Arc<dyn EmbeddingModel>,
    passage: Arc<dyn EmbeddingModel>,
}

#[cfg(feature = "nvidia")]
#[async_trait]
impl EmbeddingModel for InputTypeEmbeddings {
    fn model_id(&self) -> &str {
        &self.model
    }
    fn dimensions(&self) -> Option<usize> {
        self.passage.dimensions()
    }
    async fn embed(&self, texts: &[String], purpose: EmbedPurpose, ctx: &ExecutionContext) -> nexura_core::Result<EmbeddingResult> {
        match purpose {
            EmbedPurpose::Query => self.query.embed(texts, purpose, ctx).await,
            EmbedPurpose::Document => self.passage.embed(texts, purpose, ctx).await,
        }
    }
}

gated!("nvidia", "NVIDIA", fn nvidia_embeddings(opts: &BuiltinOptions, ctx: &ComponentContext) -> Result<Arc<dyn EmbeddingModel>, ComponentError> {
    use nexura_openai::{OpenAIConfig, OpenAIEmbeddings};
    let model = required(ctx, "model", "Model")?;
    let base = opt(ctx, "base_url")?.unwrap_or_else(|| NVIDIA_BASE_URL.to_owned());
    let key = required_secret(ctx, "nvidia_api_key", "NVIDIA API Key")?;
    let client = |input_type: &str| {
        let mut extra = serde_json::Map::new();
        extra.insert("input_type".into(), json!(input_type));
        Arc::new(OpenAIEmbeddings::new(OpenAIConfig::nvidia_nim(key.clone()).with_base_url(base.clone()), model.clone()).with_transport(opts.transport_or_default()).with_extra_body(extra))
            as Arc<dyn EmbeddingModel>
    };
    Ok(Arc::new(InputTypeEmbeddings { query: client("query"), passage: client("passage"), model }))
});

gated!("vertex", "Vertex AI", fn vertex_embeddings(opts: &BuiltinOptions, ctx: &ComponentContext) -> Result<Arc<dyn EmbeddingModel>, ComponentError> {
    let cfg = vertex_config(opts, ctx)?;
    let model = required(ctx, "model_name", "Model Name")?;
    let mut e = nexura_gemini::GeminiEmbeddings::new(model, cfg, opts.transport_or_default()).map_err(nx)?;
    if let Some(d) = int_opt(ctx, "dimensions")?.filter(|d| *d > 0) {
        e = e.with_dimensions(d as usize);
    }
    Ok(Arc::new(e))
});

/// A preset embeddings component.
pub struct PresetEmbeddings {
    opts: BuiltinOptions,
    kind: PresetEmbeddingKind,
}

impl PresetEmbeddings {
    /// Create the component of `kind`.
    pub fn new(opts: BuiltinOptions, kind: PresetEmbeddingKind) -> Self {
        Self { opts, kind }
    }
}

#[async_trait]
impl Component for PresetEmbeddings {
    fn template(&self) -> ComponentTemplate {
        let t = match self.kind {
            PresetEmbeddingKind::Azure => ComponentTemplate::new("AzureOpenAIEmbeddings", "Azure OpenAI Embeddings", "embeddings")
                .icon("Azure")
                .description("Generate embeddings using Azure OpenAI models.")
                .input(InputSpec::dropdown("model", "Model", &["text-embedding-3-small", "text-embedding-3-large", "text-embedding-ada-002"]).value(json!("text-embedding-3-small")))
                .input(InputSpec::message_text("azure_endpoint", "Azure Endpoint").required())
                .input(InputSpec::message_text("azure_deployment", "Deployment Name").required())
                .input(InputSpec::str("api_version", "API Version").value(json!(AZURE_API_VERSION)).advanced())
                .input(InputSpec::secret("api_key", "Azure OpenAI API Key").required())
                .input(InputSpec::int("dimensions", "Dimensions").advanced()),
            PresetEmbeddingKind::Nvidia => ComponentTemplate::new("NVIDIAEmbeddingsComponent", "NVIDIA Embeddings", "embeddings")
                .icon("NVIDIA")
                .description("Generate embeddings using NVIDIA models.")
                .input(InputSpec::dropdown("model", "Model", &["nvidia/nv-embed-v1", "snowflake/arctic-embed-I"]).value(json!("nvidia/nv-embed-v1")).required())
                .input(InputSpec::message_text("base_url", "NVIDIA Base URL").value(json!(NVIDIA_BASE_URL)).required())
                .input(InputSpec::secret("nvidia_api_key", "NVIDIA API Key").value(json!("NVIDIA_API_KEY")).required()),
            PresetEmbeddingKind::Vertex => ComponentTemplate::new("VertexAIEmbeddings", "Vertex AI Embeddings", "embeddings")
                .icon("VertexAI")
                .description("Generate embeddings using Google Cloud Vertex AI models.")
                .input(InputSpec::secret("credentials", "Credentials").required().info("Service account key JSON, or a path to the key file under the file root."))
                .input(InputSpec::message_text("location", "Location").value(json!("us-central1")).advanced())
                .input(InputSpec::message_text("project", "Project").advanced())
                .input(InputSpec::message_text("model_name", "Model Name").value(json!("textembedding-gecko")).required())
                .input(InputSpec::int("dimensions", "Dimensions").advanced()),
        };
        t.output(OutputDef::new("embeddings", "Embeddings", &["Embeddings"]).method("build_embeddings").no_tool())
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let stored = opt(ctx, "model")?.or(opt(ctx, "model_name")?).unwrap_or_default();
        let e = match self.opts.override_embeddings(ctx, &stored) {
            Some(r) => r?,
            None => match self.kind {
                PresetEmbeddingKind::Azure => azure_embeddings(&self.opts, ctx)?,
                PresetEmbeddingKind::Nvidia => nvidia_embeddings(&self.opts, ctx)?,
                PresetEmbeddingKind::Vertex => vertex_embeddings(&self.opts, ctx)?,
            },
        };
        Ok(FlowValue::Embeddings(e))
    }
}
