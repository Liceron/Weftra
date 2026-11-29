//! OpenAI-compatible chat and embedding components (spec 10, 1.6(b)): one table-driven component per Langflow key.
//!
//! Chat: `AIMLModel`, `CometAPIModel`, `EmpirioLabsModel`, `Maritalk`, `NovitaModel`, `SambaNovaModel` (provider
//! catalog rows), `LMStudioModel`, `LiteLLMProxyModel` (presets), `BaiduQianfanChatModel`, `OrcaRouterComponent`
//! (generic preset with a fixed base URL). Embeddings: `AIMLEmbeddings`, `CloudflareWorkersAIEmbeddings` (catalog),
//! `LMStudioEmbeddingsComponent`, `MistalAIEmbeddings` (presets). Clients are always built `no_env`.

use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::{ChatModel, EmbeddingModel};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use nexura_llm::ModelSettings;
use nexura_openai::{OpenAIChat, OpenAIConfig, OpenAIEmbeddings, Preset, ProviderCatalog, SpecOptions};
use serde_json::json;

use crate::models::{base_inputs, base_outputs, common_settings, run_model_component, WithDefaults};
use crate::options::BuiltinOptions;
use crate::presets::with_model_kwargs;
use crate::util::*;

/// Where a component's client comes from.
#[derive(Clone, Copy)]
enum Backend {
    /// A row of the OpenAI-compatible provider catalog.
    Catalog(&'static str),
    /// A preset of `nexura-openai`.
    Preset(Preset),
    /// `Preset::Generic` with a fixed base URL.
    Fixed(&'static str),
}

/// One chat component of the table.
struct ChatDef {
    key: &'static str,
    display: &'static str,
    description: &'static str,
    icon: &'static str,
    category: &'static str,
    backend: Backend,
    model_field: &'static str,
    key_field: &'static str,
    base_field: Option<&'static str>,
    default_model: &'static str,
    /// Key is optional (local servers).
    key_optional: bool,
}

const AIML_MODELS: &[&str] = &["gpt-4o", "gpt-4o-mini", "meta-llama/Llama-3.3-70B-Instruct-Turbo", "deepseek-chat"];
const NOVITA_MODELS: &[&str] = &["deepseek/deepseek-r1", "meta-llama/llama-3.3-70b-instruct", "qwen/qwen-2.5-72b-instruct"];
const SAMBANOVA_MODELS: &[&str] = &["Meta-Llama-3.3-70B-Instruct", "Meta-Llama-3.1-8B-Instruct", "DeepSeek-R1"];

fn defs() -> Vec<ChatDef> {
    let d = |key, display, description, icon, category, backend, model_field, key_field, base_field, default_model, key_optional| ChatDef { key, display, description, icon, category, backend, model_field, key_field, base_field, default_model, key_optional };
    vec![
        d("AIMLModel", "AI/ML API", "Generates text using AI/ML API LLMs.", "AIML", "aiml", Backend::Catalog("aiml"), "model_name", "api_key", Some("aiml_api_base"), "gpt-4o", false),
        d("CometAPIModel", "CometAPI", "All AI Models in One API 500+ AI Models", "CometAPI", "cometapi", Backend::Catalog("cometapi"), "model_name", "api_key", None, "gpt-5-mini", false),
        d("EmpirioLabsModel", "EmpirioLabs AI", "Generates text using EmpirioLabs AI LLMs (OpenAI compatible).", "EmpirioLabs", "empiriolabs", Backend::Catalog("empiriolabs"), "model_name", "api_key", None, "", false),
        d("Maritalk", "MariTalk", "Generates text using MariTalk LLMs.", "Maritalk", "maritalk", Backend::Catalog("maritalk"), "model_name", "api_key", None, "sabia-2-small", false),
        d("NovitaModel", "Novita AI", "Generates text using Novita AI LLMs (OpenAI compatible).", "Novita", "novita", Backend::Catalog("novita"), "model_name", "api_key", None, "deepseek/deepseek-r1", false),
        d("SambaNovaModel", "SambaNova", "Generate text using Sambanova LLMs.", "SambaNova", "sambanova", Backend::Catalog("sambanova"), "model_name", "api_key", Some("base_url"), "Meta-Llama-3.3-70B-Instruct", false),
        d("LMStudioModel", "LM Studio", "Generate text using LM Studio Local LLMs.", "LMStudio", "lmstudio", Backend::Preset(Preset::LmStudio), "model_name", "api_key", Some("base_url"), "", true),
        d("LiteLLMProxyModel", "LiteLLM Proxy", "Generate text using any LLM provider via LiteLLM proxy virtual key authentication.", "LiteLLM", "litellm", Backend::Preset(Preset::LitellmProxy), "model_name", "api_key", Some("api_base"), "", false),
        d("BaiduQianfanChatModel", "Qianfan", "Generate text using Baidu Qianfan LLMs.", "BaiduQianfan", "baidu", Backend::Fixed(QIANFAN_BASE), "model", "qianfan_ak", None, "ERNIE-4.0-8K", false),
        d("OrcaRouterComponent", "OrcaRouter", "OrcaRouter provides unified access to multiple AI models from different providers through a single API.", "OrcaRouter", "orcarouter", Backend::Fixed(ORCA_BASE), "model_name", "api_key", None, "", false),
    ]
}

/// Qianfan v2 OpenAI-compatible base URL (https://cloud.baidu.com/doc/qianfan-api/s/3m9b5lqft, [verify] outcome in the module docs).
pub(crate) const QIANFAN_BASE: &str = "https://qianfan.baidubce.com/v2";
/// OrcaRouter base URL, as hard-coded by Langflow's `OrcaRouterComponent`.
pub(crate) const ORCA_BASE: &str = "https://api.orcarouter.ai/v1";

fn opt_parser() -> InputSpec {
    InputSpec::handle("output_parser", "Output Parser", &["OutputParser"]).advanced().info("The parser to use to parse the output of the model")
}

fn max_tokens(info: &str) -> InputSpec {
    InputSpec::int("max_tokens", "Max Tokens").advanced().info(info)
}

fn model_kwargs() -> InputSpec {
    InputSpec::dict("model_kwargs", "Model Kwargs").advanced().info("Additional keyword arguments to pass to the model.")
}

fn json_mode() -> InputSpec {
    InputSpec::bool("json_mode", "JSON Mode").advanced().info("If True, it will output JSON regardless of passing a schema.")
}

fn key_input(name: &str, display: &str, default: Option<&str>, required: bool, info: &str) -> InputSpec {
    let mut k = InputSpec::secret(name, display).info(info);
    if let Some(v) = default {
        k.value = Some(json!(v));
    }
    if required {
        k = k.required();
    }
    k
}

fn specific_inputs(key: &str) -> Vec<InputSpec> {
    let mt = "The maximum number of tokens to generate. Set to 0 for unlimited tokens.";
    match key {
        "AIMLModel" => vec![
            max_tokens(mt),
            model_kwargs(),
            InputSpec::dropdown("model_name", "Model Name", AIML_MODELS).value(json!("gpt-4o")),
            InputSpec::str("aiml_api_base", "AI/ML API Base").advanced().info("The base URL of the API. Defaults to https://api.aimlapi.com . You can change this to use other APIs like JinaChat, LocalAI and Prem."),
            key_input("api_key", "AI/ML API Key", Some("AIML_API_KEY"), true, "The AI/ML API Key to use for the OpenAI model."),
            InputSpec::slider("temperature", "Temperature", 0.0, 2.0, 0.01).value(json!(0.1)),
        ],
        "CometAPIModel" => vec![
            key_input("api_key", "CometAPI Key", None, true, "Your CometAPI key"),
            InputSpec::str("app_name", "App Name").advanced().info("Your app name for CometAPI rankings"),
            InputSpec::dropdown("model_name", "Model", &["Select a model"]).value(json!("Select a model")).required().info("The model to use for chat completion").real_time_refresh(),
            model_kwargs(),
            InputSpec::slider("temperature", "Temperature", 0.0, 2.0, 0.01).value(json!(0.7)).advanced().info("Controls randomness. Lower values are more deterministic, higher values are more creative."),
            max_tokens("Maximum number of tokens to generate"),
            InputSpec::int("seed", "Seed").value(json!(1)).advanced().info("Seed for reproducible outputs."),
            InputSpec::bool("json_mode", "JSON Mode").advanced().info("If enabled, the model will be asked to return a JSON object."),
        ],
        "EmpirioLabsModel" => vec![
            max_tokens(mt),
            model_kwargs(),
            json_mode(),
            InputSpec::dropdown("model_name", "Model Name", &[]).real_time_refresh(),
            key_input("api_key", "EmpirioLabs API Key", Some("EMPIRIOLABS_API_KEY"), true, "The EmpirioLabs API key."),
            InputSpec::slider("temperature", "Temperature", 0.0, 2.0, 0.01).value(json!(0.1)),
            InputSpec::int("seed", "Seed").advanced().info("The seed controls the reproducibility of the job."),
            opt_parser(),
        ],
        "Maritalk" => vec![
            InputSpec::int("max_tokens", "Max Tokens").advanced().value(json!(512)).info(mt),
            InputSpec::dropdown("model_name", "Model Name", &["sabia-2-small", "sabia-2-medium"]).value(json!("sabia-2-small")),
            key_input("api_key", "MariTalk API Key", None, false, "The MariTalk API Key to use for authentication."),
            InputSpec::float("temperature", "Temperature").value(json!(0.1)),
        ],
        "NovitaModel" => vec![
            max_tokens(mt),
            model_kwargs(),
            json_mode(),
            InputSpec::dropdown("model_name", "Model Name", NOVITA_MODELS).value(json!(NOVITA_MODELS[0])),
            key_input("api_key", "Novita API Key", Some("NOVITA_API_KEY"), false, "The Novita API Key to use for Novita AI models."),
            InputSpec::slider("temperature", "Temperature", 0.0, 1.0, 0.01).value(json!(0.1)),
            InputSpec::int("seed", "Seed").advanced().value(json!(1)).info("The seed controls the reproducibility of the job."),
            opt_parser(),
        ],
        "SambaNovaModel" => vec![
            InputSpec::str("base_url", "SambaNova Cloud Base Url").advanced().info("The base URL of the Sambanova Cloud API. Defaults to https://api.sambanova.ai/v1. You can change this to use other urls like Sambastudio"),
            InputSpec::dropdown("model_name", "Model Name", SAMBANOVA_MODELS).value(json!(SAMBANOVA_MODELS[0])),
            key_input("api_key", "Sambanova API Key", Some("SAMBANOVA_API_KEY"), false, "The Sambanova API Key to use for the Sambanova model."),
            max_tokens(mt).value(json!(2048)),
            InputSpec::slider("top_p", "Top P", 0.0, 1.0, 0.01).value(json!(1.0)).advanced(),
            InputSpec::slider("temperature", "Temperature", 0.0, 1.0, 0.01).value(json!(0.07)),
        ],
        "LMStudioModel" => vec![
            max_tokens(mt),
            model_kwargs(),
            InputSpec::dropdown("model_name", "Model Name", &[]).real_time_refresh(),
            InputSpec::str("base_url", "LM Studio Base URL").value(json!("http://localhost:1234/v1")).info("Endpoint of the LM Studio API. Defaults to 'http://localhost:1234/v1' if not specified."),
            key_input("api_key", "LM Studio API Key", Some("LMSTUDIO_API_KEY"), false, "The LM Studio API Key to use for LM Studio."),
            InputSpec::float("temperature", "Temperature").value(json!(0.1)),
            InputSpec::int("seed", "Seed").advanced().info("The seed controls the reproducibility of the job."),
        ],
        "LiteLLMProxyModel" => vec![
            InputSpec::str("api_base", "LiteLLM Proxy URL").value(json!("http://localhost:4000/v1")).required().info("Base URL of the LiteLLM proxy server."),
            key_input("api_key", "Virtual Key", None, true, "Virtual key (or master key) for the LiteLLM proxy."),
            InputSpec::str("model_name", "Model Name").required().info("The model name configured on the LiteLLM proxy."),
            InputSpec::slider("temperature", "Temperature", 0.0, 2.0, 0.01).value(json!(0.7)),
            InputSpec::int("max_tokens", "Max Tokens").advanced().value(json!(2048)).info("Maximum number of tokens to generate."),
            InputSpec::int("timeout", "Timeout").advanced().value(json!(60)).info("Timeout for requests in seconds."),
            InputSpec::int("max_retries", "Max Retries").advanced().value(json!(2)).info("Maximum number of retries for failed requests."),
        ],
        "BaiduQianfanChatModel" => vec![
            InputSpec::dropdown("model", "Model Name", &["ERNIE-4.0-8K", "ERNIE-3.5-8K", "ERNIE-Speed-8K", "ERNIE-Speed-128k", "ERNIE-Lite-8K-0308", "Llama-2-70b-chat", "Mixtral-8x7B-Instruct", "Yi-34B-Chat"]).value(json!("ERNIE-4.0-8K")).info("https://python.langchain.com/docs/integrations/chat/baidu_qianfan_endpoint"),
            InputSpec::secret("qianfan_ak", "Qianfan Ak").info("which you could get from  https://cloud.baidu.com/product/wenxinworkshop"),
            InputSpec::secret("qianfan_sk", "Qianfan Sk").info("which you could get from  https://cloud.baidu.com/product/wenxinworkshop"),
            InputSpec::float("top_p", "Top p").value(json!(0.8)).advanced().info("Model params, only supported in ERNIE-Bot and ERNIE-Bot-turbo"),
            InputSpec::float("temperature", "Temperature").value(json!(0.95)).info("Model params, only supported in ERNIE-Bot and ERNIE-Bot-turbo"),
            InputSpec::float("penalty_score", "Penalty Score").value(json!(1.0)).advanced().info("Model params, only supported in ERNIE-Bot and ERNIE-Bot-turbo"),
            InputSpec::message_text("endpoint", "Endpoint").info("Endpoint of the Qianfan LLM, required if custom model used."),
        ],
        _ => vec![
            // OrcaRouterComponent
            key_input("api_key", "API Key", None, true, ""),
            InputSpec::dropdown("model_name", "Model", &[]).value(json!("")).required().real_time_refresh(),
            InputSpec::slider("temperature", "Temperature", 0.0, 2.0, 0.01).value(json!(0.7)).advanced(),
            InputSpec::int("max_tokens", "Max Tokens").advanced(),
        ],
    }
}

/// A table-driven OpenAI-compatible chat component.
pub struct CompatModel {
    opts: BuiltinOptions,
    idx: usize,
}

impl CompatModel {
    /// Every component of the table.
    pub fn all(opts: &BuiltinOptions) -> Vec<CompatModel> {
        (0..defs().len()).map(|idx| CompatModel { opts: opts.clone(), idx }).collect()
    }

    fn def(&self) -> ChatDef {
        defs().swap_remove(self.idx)
    }

    fn build(&self, ctx: &ComponentContext) -> Result<Arc<dyn ChatModel>, ComponentError> {
        let d = self.def();
        let model_name = opt(ctx, d.model_field)?.unwrap_or_default();
        if let Some(r) = self.opts.override_chat_model(ctx, &model_name) {
            return r;
        }
        let model = if model_name.is_empty() { d.default_model.to_owned() } else { model_name };
        if model.is_empty() {
            return Err(ComponentError::build(format!("{}: select a model", d.display)));
        }
        let mut settings: ModelSettings = common_settings(ctx, "max_tokens")?;
        settings = with_model_kwargs(ctx, settings);
        if bool_or(ctx, "json_mode", false)? {
            settings = settings.extra_field("response_format", json!({"type": "json_object"}));
        }
        let key = secret_opt(ctx, d.key_field);
        if key.is_none() && !d.key_optional && !matches!(d.backend, Backend::Catalog(_)) {
            return Err(ComponentError::build(format!("{} API key is required (set the {} field or a variable)", d.display, d.key_field)));
        }
        let base = match d.base_field {
            Some(f) => opt(ctx, f)?,
            None => None,
        };
        let cfg = match d.backend {
            Backend::Catalog(slug) => {
                let spec = ProviderCatalog::builtin().get(slug).ok_or_else(|| ComponentError::build(format!("provider catalog has no '{slug}' row")))?;
                // key missing on a catalog row that requires one is reported by the catalog with the variable names
                let o = SpecOptions { api_key: key, api_base: base, ..SpecOptions::default() };
                OpenAIConfig::from_provider_spec_with(spec, &model, o, |_| None).map_err(nx)?
            }
            Backend::Preset(p) => {
                let mut c = OpenAIConfig::for_preset(p, key.or_else(|| d.key_optional.then(|| "lm-studio".to_owned())));
                if let Some(b) = base {
                    c = c.with_base_url(b);
                }
                c
            }
            // Qianfan sends one bearer key (the AK field); the SK field is accepted for import parity.
            Backend::Fixed(url) => OpenAIConfig::for_preset(Preset::Generic, key).with_base_url(url),
        };
        let inner: Arc<dyn ChatModel> = Arc::new(OpenAIChat::new(cfg, model).with_transport(self.opts.transport_or_default()));
        Ok(Arc::new(WithDefaults::new(inner, settings)))
    }
}

#[async_trait]
impl Component for CompatModel {
    fn template(&self) -> ComponentTemplate {
        let d = self.def();
        let mut t = ComponentTemplate::new(d.key, d.display, d.category).icon(d.icon).description(d.description);
        for i in base_inputs() {
            t = t.input(i);
        }
        for i in specific_inputs(d.key) {
            t = t.input(i);
        }
        for o in base_outputs() {
            t = t.output(o);
        }
        t
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let model = self.build(ctx)?;
        run_model_component(ctx, &self.opts, output, model).await
    }
}

// ---------------------------------------------------------------------------------------------
// Embeddings
// ---------------------------------------------------------------------------------------------

fn embeddings_output() -> OutputDef {
    OutputDef::new("embeddings", "Embeddings", &["Embeddings"]).method("build_embeddings").no_tool()
}

/// Which embedding component of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatEmbeddingKind {
    /// `AIMLEmbeddings`.
    Aiml,
    /// `CloudflareWorkersAIEmbeddings`.
    Cloudflare,
    /// `LMStudioEmbeddingsComponent`.
    LmStudio,
    /// `MistalAIEmbeddings`.
    Mistral,
}

/// An OpenAI-compatible embeddings component.
pub struct CompatEmbeddings {
    opts: BuiltinOptions,
    kind: CompatEmbeddingKind,
}

impl CompatEmbeddings {
    /// Create the component of `kind`.
    pub fn new(opts: BuiltinOptions, kind: CompatEmbeddingKind) -> Self {
        Self { opts, kind }
    }

    fn model_field(&self) -> &'static str {
        match self.kind {
            CompatEmbeddingKind::Aiml | CompatEmbeddingKind::Cloudflare => "model_name",
            _ => "model",
        }
    }

    fn build(&self, ctx: &ComponentContext) -> Result<Arc<dyn EmbeddingModel>, ComponentError> {
        let stored = opt(ctx, self.model_field())?.unwrap_or_default();
        if let Some(r) = self.opts.override_embeddings(ctx, &stored) {
            return r;
        }
        let tr = self.opts.transport_or_default();
        Ok(match self.kind {
            CompatEmbeddingKind::Aiml => {
                let key = secret_opt(ctx, "aiml_api_key").ok_or_else(|| ComponentError::build("AI/ML API Key is required"))?;
                let spec = ProviderCatalog::builtin().get("aiml").ok_or_else(|| ComponentError::build("provider catalog has no 'aiml' row"))?;
                let model = if stored.is_empty() { "text-embedding-3-small".to_owned() } else { stored };
                let mut cfg = OpenAIConfig::from_provider_spec_with(spec, &model, SpecOptions { api_key: Some(key), ..SpecOptions::default() }, |_| None).map_err(nx)?;
                // the catalog row has no `embeddings` flag, but Langflow's AIMLEmbeddings uses the vendor's OpenAI-style /embeddings route
                cfg.capabilities.can_embed = true;
                Arc::new(OpenAIEmbeddings::new(cfg, model).with_transport(tr))
            }
            CompatEmbeddingKind::Cloudflare => {
                let account = opt(ctx, "account_id")?.ok_or_else(|| ComponentError::build("Cloudflare Account ID is required"))?;
                let token = secret_opt(ctx, "api_token").ok_or_else(|| ComponentError::build("Cloudflare API Token is required"))?;
                if stored.is_empty() {
                    return Err(ComponentError::build("Cloudflare Model Name is required"));
                }
                let spec = ProviderCatalog::builtin().get("cloudflare").ok_or_else(|| ComponentError::build("provider catalog has no 'cloudflare' row"))?;
                let base = opt(ctx, "api_base_url")?.map(|b| format!("{}/{}/ai/v1", b.trim_end_matches('/'), account.trim_matches('/')));
                let acc = account.clone();
                let mut cfg = OpenAIConfig::from_provider_spec_with(spec, &stored, SpecOptions { api_key: Some(token), api_base: base, ..SpecOptions::default() }, move |k| (k == "CLOUDFLARE_ACCOUNT_ID").then(|| acc.clone())).map_err(nx)?;
                if let Some(Some(h)) = ctx.input("headers").map(|v| v.to_json_value().as_object().cloned()) {
                    for (k, v) in h {
                        cfg = cfg.with_header(k, json_to_string(&v));
                    }
                }
                let mut e = OpenAIEmbeddings::new(cfg, stored).with_transport(tr);
                if let Some(b) = int_opt(ctx, "batch_size")?.filter(|b| *b > 0) {
                    e = e.with_batch_size(b as usize);
                }
                Arc::new(e)
            }
            CompatEmbeddingKind::LmStudio => {
                let mut c = OpenAIConfig::for_preset(Preset::LmStudio, Some(secret_opt(ctx, "api_key").unwrap_or_else(|| "lm-studio".to_owned())));
                if let Some(b) = opt(ctx, "base_url")? {
                    c = c.with_base_url(b);
                }
                if stored.is_empty() {
                    return Err(ComponentError::build("LM Studio: select a model"));
                }
                Arc::new(OpenAIEmbeddings::new(c, stored).with_transport(tr))
            }
            CompatEmbeddingKind::Mistral => {
                let key = secret_opt(ctx, "mistral_api_key").ok_or_else(|| ComponentError::build("Mistral API Key is required"))?;
                let mut c = OpenAIConfig::for_preset(Preset::Mistral, Some(key));
                if let Some(b) = opt(ctx, "endpoint")? {
                    c = c.with_base_url(b);
                }
                let model = if stored.is_empty() { "mistral-embed".to_owned() } else { stored };
                Arc::new(OpenAIEmbeddings::new(c, model).with_transport(tr))
            }
        })
    }
}

#[async_trait]
impl Component for CompatEmbeddings {
    fn template(&self) -> ComponentTemplate {
        let t = match self.kind {
            CompatEmbeddingKind::Aiml => ComponentTemplate::new("AIMLEmbeddings", "AI/ML API Embeddings", "aiml")
                .icon("AIML")
                .description("Generate embeddings using the AI/ML API.")
                .input(InputSpec::dropdown("model_name", "Model Name", &["text-embedding-3-small", "text-embedding-3-large", "text-embedding-ada-002"]).value(json!("text-embedding-3-small")).required())
                .input(key_input("aiml_api_key", "AI/ML API Key", Some("AIML_API_KEY"), true, "")),
            CompatEmbeddingKind::Cloudflare => ComponentTemplate::new("CloudflareWorkersAIEmbeddings", "Cloudflare Workers AI Embeddings", "cloudflare")
                .icon("Cloudflare")
                .description("Generate embeddings using Cloudflare Workers AI models.")
                .input(InputSpec::message_text("account_id", "Cloudflare account ID").info("Find your account ID https://developers.cloudflare.com/fundamentals/setup/find-account-and-zone-ids/#find-account-id-workers-and-pages").required())
                .input(InputSpec::secret("api_token", "Cloudflare API token").info("Create an API token https://developers.cloudflare.com/fundamentals/api/get-started/create-token/.").required())
                .input(InputSpec::message_text("model_name", "Model Name").info("List of supported models https://developers.cloudflare.com/workers-ai/models/#text-embeddings").advanced().required().value(json!("@cf/baai/bge-base-en-v1.5")))
                .input(InputSpec::bool("strip_new_lines", "Strip New Lines").advanced().value(json!(true)))
                .input(InputSpec::int("batch_size", "Batch Size").advanced().value(json!(50)))
                .input(InputSpec::message_text("api_base_url", "Cloudflare API base URL").advanced().value(json!("https://api.cloudflare.com/client/v4/accounts")))
                .input(InputSpec::dict("headers", "Headers").info("Additional request headers").advanced()),
            CompatEmbeddingKind::LmStudio => ComponentTemplate::new("LMStudioEmbeddingsComponent", "LM Studio Embeddings", "lmstudio")
                .icon("LMStudio")
                .description("Generate embeddings using LM Studio.")
                .input(InputSpec::dropdown("model", "Model", &[]).real_time_refresh())
                .input(InputSpec::str("base_url", "LM Studio Base URL").value(json!("http://localhost:1234/v1")).advanced())
                .input(key_input("api_key", "LM Studio API Key", Some("LMSTUDIO_API_KEY"), false, "").advanced())
                .input(InputSpec::float("temperature", "Model Temperature").value(json!(0.1)).advanced()),
            CompatEmbeddingKind::Mistral => ComponentTemplate::new("MistalAIEmbeddings", "MistralAI Embeddings", "mistral")
                .icon("MistralAI")
                .description("Generate embeddings using MistralAI models.")
                .input(InputSpec::dropdown("model", "Model", &["mistral-embed"]).value(json!("mistral-embed")))
                .input(key_input("mistral_api_key", "Mistral API Key", None, true, "The Mistral API Key to use for the Mistral model."))
                .input(InputSpec::int("max_concurrent_requests", "Max Concurrent Requests").value(json!(64)).advanced())
                .input(InputSpec::int("max_retries", "Max Retries").value(json!(5)).advanced())
                .input(InputSpec::int("timeout", "Request Timeout").value(json!(120)).advanced())
                .input(InputSpec::message_text("endpoint", "API Endpoint").value(json!("https://api.mistral.ai/v1/")).advanced()),
        };
        t.output(embeddings_output())
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        Ok(FlowValue::Embeddings(self.build(ctx)?))
    }
}
