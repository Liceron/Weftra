//! Embedding components: the unified `EmbeddingModel` and one component per provider.

use async_trait::async_trait;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use nexura_llm::ProviderOptions;
use serde_json::json;

use crate::models::{build_embeddings, parse_model_value, ModelConfig, Provider};
use crate::options::BuiltinOptions;
use crate::util::*;

fn embeddings_output() -> OutputDef {
    OutputDef::new("embeddings", "Embeddings", &["Embeddings"]).method("build_embeddings").no_tool()
}

/// Unified `EmbeddingModel` component.
pub struct EmbeddingModelComponent {
    opts: BuiltinOptions,
}

impl EmbeddingModelComponent {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for EmbeddingModelComponent {
    fn template(&self) -> ComponentTemplate {
        let labels: Vec<&str> = Provider::available().into_iter().filter(|p| !matches!(p, Provider::Anthropic | Provider::Groq | Provider::DeepSeek | Provider::OpenRouter)).map(Provider::label).collect();
        let mut model = InputSpec::new("model", "Embedding Model", InputKind::Model { model_type: "embedding".into() }).required().real_time_refresh().with_input_types(&["Embeddings"]).info("Select your model provider");
        model.value = Some(json!([{"name": "text-embedding-3-small", "icon": "OpenAI", "provider": "OpenAI", "metadata": {}}]));
        ComponentTemplate::new("EmbeddingModel", "Embedding Model", "models_and_agents")
            .description("Generate embeddings using a specified provider.")
            .icon("binary")
            .input(model)
            .input(InputSpec::str("model_name", "Model Name Override").advanced())
            .input(InputSpec::dropdown("provider", "Provider Override", &labels).value(json!("")).advanced())
            .input(InputSpec::secret("api_key", "API Key").real_time_refresh().info("Model Provider API key"))
            .input(InputSpec::message_text("api_base", "API Base URL").advanced().info("Base URL for the API. Leave empty for default."))
            .input(InputSpec::int("dimensions", "Dimensions").advanced().info("The number of dimensions the resulting output embeddings should have."))
            .input(InputSpec::int("chunk_size", "Chunk Size").advanced())
            .input(InputSpec::float("request_timeout", "Request Timeout").advanced())
            .input(InputSpec::int("max_retries", "Max Retries").advanced())
            .output(embeddings_output())
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        if let Some(FlowValue::Embeddings(e)) = ctx.input("model") {
            return Ok(FlowValue::Embeddings(e.clone()));
        }
        let (p_val, m_val) = match ctx.input("model").map(FlowValue::to_json_value) {
            Some(v) => parse_model_value(&v),
            None => (None, None),
        };
        if let Some(r) = self.opts.override_embeddings(ctx, &opt(ctx, "model_name")?.or(m_val.clone()).unwrap_or_default()) {
            return Ok(FlowValue::Embeddings(r?));
        }
        let label = opt(ctx, "provider")?.or(p_val);
        let model = opt(ctx, "model_name")?.or(m_val).unwrap_or_default();
        let provider = match label.as_deref() {
            Some(l) => Provider::parse(l),
            None => Some(Provider::OpenAI),
        };
        let Some(provider) = provider else {
            let spec = format!("{}:{}", label.unwrap_or_default().to_ascii_lowercase(), model);
            return Ok(FlowValue::Embeddings(self.opts.models.init_embedding_model(&spec, &ProviderOptions::new()).map_err(nx)?));
        };
        let cfg = ModelConfig {
            model,
            api_key: secret_opt(ctx, "api_key"),
            base_url: opt(ctx, "api_base")?,
            dimensions: int_opt(ctx, "dimensions")?.filter(|d| *d > 0).map(|d| d as usize),
            batch_size: int_opt(ctx, "chunk_size")?.filter(|n| *n > 0).map(|n| n as usize),
            ..ModelConfig::default()
        };
        Ok(FlowValue::Embeddings(build_embeddings(provider, &cfg, &self.opts)?))
    }
}

/// A per-provider embeddings component.
pub struct ProviderEmbeddings {
    opts: BuiltinOptions,
    provider: Provider,
}

impl ProviderEmbeddings {
    /// Create the component of `provider` (OpenAI, Google, Ollama, Cohere or Bedrock).
    pub fn new(opts: BuiltinOptions, provider: Provider) -> Self {
        Self { opts, provider }
    }
}

#[async_trait]
impl Component for ProviderEmbeddings {
    fn template(&self) -> ComponentTemplate {
        let t = match self.provider {
            Provider::OpenAI => ComponentTemplate::new("OpenAIEmbeddings", "OpenAI Embeddings", "openai")
                .icon("OpenAI")
                .input(InputSpec::dict("default_headers", "Default Headers").advanced())
                .input(InputSpec::int("chunk_size", "Chunk Size").value(json!(1000)).advanced())
                .input(InputSpec::dropdown("model", "Model", &["text-embedding-3-small", "text-embedding-3-large", "text-embedding-ada-002"]).value(json!("text-embedding-3-small")))
                .input(InputSpec::dict("model_kwargs", "Model Kwargs").advanced())
                .input(InputSpec::str("openai_api_base", "OpenAI API Base URL").advanced())
                .input({ let mut k = InputSpec::secret("openai_api_key", "OpenAI API Key").required(); k.value = Some(json!("OPENAI_API_KEY")); k })
                .input(InputSpec::message_text("openai_organization", "OpenAI Organization").advanced())
                .input(InputSpec::float("request_timeout", "Request Timeout").advanced())
                .input(InputSpec::int("max_retries", "Max Retries").value(json!(3)).advanced())
                .input(InputSpec::int("dimensions", "Dimensions").advanced().info("The number of dimensions the resulting output embeddings should have. Only supported by certain models.")),
            Provider::Google => ComponentTemplate::new("Google Generative AI Embeddings", "Google Generative AI Embeddings", "google")
                .icon("GoogleGenerativeAI")
                .input(InputSpec::secret("api_key", "Google Generative AI API Key").required())
                .input(InputSpec::str("model_name", "Model Name").value(json!("gemini-embedding-001")).advanced()),
            Provider::Ollama => ComponentTemplate::new("OllamaEmbeddings", "Ollama Embeddings", "ollama")
                .icon("Ollama")
                .input(InputSpec::dropdown("model_name", "Ollama Model", &[]).value(json!("nomic-embed-text")).real_time_refresh())
                .input(InputSpec::str("base_url", "Ollama Base URL").value(json!("http://localhost:11434")).required())
                .input({ let mut k = InputSpec::secret("api_key", "Ollama API Key").real_time_refresh(); k.load_from_db = false; k }),
            Provider::Cohere => ComponentTemplate::new("CohereEmbeddings", "Cohere Embeddings", "cohere")
                .icon("Cohere")
                .input(InputSpec::secret("api_key", "Cohere API Key").required())
                .input(InputSpec::dropdown("model_name", "Model", &["embed-english-v3.0", "embed-multilingual-v3.0", "embed-english-light-v3.0"]).value(json!("embed-english-v3.0")))
                .input(InputSpec::str("truncate", "Truncate").advanced())
                .input(InputSpec::int("max_retries", "Max Retries").value(json!(3)).advanced()),
            _ => ComponentTemplate::new("AmazonBedrockEmbeddings", "Amazon Bedrock Embeddings", "amazon")
                .icon("Amazon")
                .input(InputSpec::dropdown("model_id", "Model Id", &["amazon.titan-embed-text-v2:0", "amazon.titan-embed-text-v1", "cohere.embed-english-v3"]).value(json!("amazon.titan-embed-text-v2:0")))
                .input(InputSpec::secret("aws_access_key_id", "AWS Access Key ID").value(json!("AWS_ACCESS_KEY_ID")))
                .input(InputSpec::secret("aws_secret_access_key", "AWS Secret Access Key").value(json!("AWS_SECRET_ACCESS_KEY")))
                .input(InputSpec::secret("aws_session_token", "AWS Session Token"))
                .input(InputSpec::secret("credentials_profile_name", "Credentials Profile Name").advanced())
                .input(InputSpec::dropdown("region_name", "Region Name", &["us-east-1", "us-west-2", "eu-west-1", "eu-central-1"]).value(json!("us-east-1")))
                .input(InputSpec::message_text("endpoint_url", "Endpoint URL").advanced()),
        };
        t.description("Generate embeddings using a provider.").output(embeddings_output())
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let p = self.provider;
        let stored = opt(ctx, "model")?.or(opt(ctx, "model_name")?).or(opt(ctx, "model_id")?).unwrap_or_default();
        if let Some(r) = self.opts.override_embeddings(ctx, &stored) {
            return Ok(FlowValue::Embeddings(r?));
        }
        let mut cfg = ModelConfig::default();
        match p {
            Provider::OpenAI => {
                cfg.model = opt(ctx, "model")?.unwrap_or_default();
                cfg.api_key = secret_opt(ctx, "openai_api_key");
                cfg.base_url = opt(ctx, "openai_api_base")?;
                cfg.dimensions = int_opt(ctx, "dimensions")?.filter(|d| *d > 0).map(|d| d as usize);
                // Langflow `chunk_size`: inputs per embeddings request (LangChain's OpenAIEmbeddings.chunk_size)
                cfg.batch_size = int_opt(ctx, "chunk_size")?.filter(|n| *n > 0).map(|n| n as usize);
            }
            Provider::Google => {
                cfg.model = opt(ctx, "model_name")?.unwrap_or_default();
                cfg.api_key = secret_opt(ctx, "api_key");
            }
            Provider::Ollama => {
                cfg.model = opt(ctx, "model_name")?.unwrap_or_default();
                cfg.api_key = secret_opt(ctx, "api_key");
                cfg.base_url = opt(ctx, "base_url")?;
            }
            Provider::Cohere => {
                cfg.model = opt(ctx, "model_name")?.unwrap_or_default();
                cfg.api_key = secret_opt(ctx, "api_key");
            }
            _ => {
                cfg.model = opt(ctx, "model_id")?.unwrap_or_default();
                cfg.region = opt(ctx, "region_name")?;
                cfg.base_url = opt(ctx, "endpoint_url")?;
                cfg.aws_access_key_id = secret_opt(ctx, "aws_access_key_id");
                cfg.aws_secret_access_key = secret_opt(ctx, "aws_secret_access_key");
                cfg.aws_session_token = secret_opt(ctx, "aws_session_token");
            }
        }
        Ok(FlowValue::Embeddings(build_embeddings(p, &cfg, &self.opts)?))
    }
}
