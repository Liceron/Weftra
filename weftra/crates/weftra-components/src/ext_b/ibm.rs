//! `IBMwatsonxModel`, `WatsonxEmbeddingsComponent` (`nexura-watsonx`; the IAM token exchange happens in that crate) and
//! `AmazonBedrockConverseModel` (`nexura-bedrock` Converse).

use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::{ChatModel, EmbeddingModel};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use nexura_llm::ModelSettings;
use serde_json::{json, Value};

use crate::models::{base_inputs, base_outputs, run_model_component, WithDefaults};
use crate::options::BuiltinOptions;
use crate::util::*;

const WATSONX_URLS: &[&str] = &[
    "https://us-south.ml.cloud.ibm.com",
    "https://eu-de.ml.cloud.ibm.com",
    "https://eu-gb.ml.cloud.ibm.com",
    "https://au-syd.ml.cloud.ibm.com",
    "https://jp-tok.ml.cloud.ibm.com",
    "https://ca-tor.ml.cloud.ibm.com",
    "https://ap-south-1.aws.wxai.ibm.com",
];
const WATSONX_MODELS: &[&str] = &["ibm/granite-3-2b-instruct", "ibm/granite-3-8b-instruct", "ibm/granite-13b-instruct-v2"];
const WATSONX_EMBEDDINGS: &[&str] = &["sentence-transformers/all-minilm-l12-v2", "ibm/slate-125m-english-rtrvr-v2", "ibm/slate-30m-english-rtrvr-v2", "intfloat/multilingual-e5-large"];

#[cfg(feature = "watsonx")]
fn watsonx_config(opts: &BuiltinOptions, ctx: &ComponentContext, model: &str, url_field: &str) -> Result<nexura_watsonx::WatsonxConfig, ComponentError> {
    let key = secret_opt(ctx, "api_key").ok_or_else(|| ComponentError::build("Watsonx API Key is required"))?;
    let url = opt(ctx, url_field)?.ok_or_else(|| ComponentError::build("watsonx API Endpoint is required"))?;
    let mut b = nexura_watsonx::WatsonxConfig::builder(model).no_env().base_url(url).api_key(key).transport(opts.transport_or_default());
    if let Some(p) = opt(ctx, "project_id")? {
        b = b.project_id(p);
    }
    if let Some(s) = opt(ctx, "space_id")? {
        b = b.space_id(s);
    }
    b.build().map_err(nx)
}

/// `IBMwatsonxModel`.
pub struct WatsonxModel {
    opts: BuiltinOptions,
}

impl WatsonxModel {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }

    fn build(&self, ctx: &ComponentContext) -> Result<Arc<dyn ChatModel>, ComponentError> {
        let model = opt(ctx, "model_name")?.unwrap_or_default();
        if let Some(r) = self.opts.override_chat_model(ctx, &model) {
            return r;
        }
        build_watsonx_chat(&self.opts, ctx, &model)
    }
}

#[cfg(feature = "watsonx")]
fn build_watsonx_chat(opts: &BuiltinOptions, ctx: &ComponentContext, model: &str) -> Result<Arc<dyn ChatModel>, ComponentError> {
    if model.is_empty() {
        return Err(ComponentError::build("watsonx: select a model"));
    }
    let cfg = watsonx_config(opts, ctx, model, "base_url")?;
    let mut s = ModelSettings::new();
    if let Some(v) = int_opt(ctx, "max_tokens")?.filter(|v| *v > 0) {
        s = s.max_tokens(v as u32);
    }
    if let Some(v) = float_opt(ctx, "temperature")? {
        s = s.temperature(v as f32);
    }
    if let Some(v) = float_opt(ctx, "top_p")? {
        s = s.top_p(v as f32);
    }
    s.frequency_penalty = float_opt(ctx, "frequency_penalty")?.map(|v| v as f32);
    s.presence_penalty = float_opt(ctx, "presence_penalty")?.map(|v| v as f32);
    s.seed = int_opt(ctx, "seed")?;
    if let Some(stop) = opt(ctx, "stop_sequence")? {
        s = s.stop_sequences([stop]);
    }
    if bool_or(ctx, "logprobs", false)? {
        s = s.extra_field("logprobs", json!(true));
        if let Some(n) = int_opt(ctx, "top_logprobs")? {
            s = s.extra_field("top_logprobs", json!(n));
        }
    }
    if let Some(lb) = opt(ctx, "logit_bias")? {
        // Langflow falls back to a fixed bias on invalid JSON; an invalid value is an error here instead of a silent bias.
        let v: Value = serde_json::from_str(&lb).map_err(|_| ComponentError::build("watsonx: Logit Bias must be a JSON object"))?;
        s = s.extra_field("logit_bias", v);
    }
    let inner: Arc<dyn ChatModel> = Arc::new(nexura_watsonx::WatsonxChat::new(cfg));
    Ok(Arc::new(WithDefaults::new(inner, s)))
}

#[cfg(not(feature = "watsonx"))]
fn build_watsonx_chat(_opts: &BuiltinOptions, _ctx: &ComponentContext, _model: &str) -> Result<Arc<dyn ChatModel>, ComponentError> {
    Err(ComponentError::build("watsonx support is not compiled in (enable the `watsonx` feature)"))
}

fn str_input_adv(name: &str, display: &str, info: &str) -> InputSpec {
    InputSpec::str(name, display).advanced().info(info)
}

#[async_trait]
impl Component for WatsonxModel {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("IBMwatsonxModel", "IBM watsonx.ai", "ibm").icon("WatsonxAI").description("Generate text using IBM watsonx.ai foundation models.");
        for i in base_inputs() {
            t = t.input(i);
        }
        t.input(InputSpec::dropdown("base_url", "watsonx API Endpoint", WATSONX_URLS).real_time_refresh().required().info("The base URL of the API."))
            .input(InputSpec::str("project_id", "watsonx Project_ID").info("The project ID associated with the foundation model."))
            .input(InputSpec::str("space_id", "watsonx Space_ID").info("The deployment space ID associated with the foundation model."))
            .input(InputSpec::secret("api_key", "Watsonx API Key").required().info("The API Key to use for the model."))
            .input(InputSpec::dropdown("model_name", "Model Name", WATSONX_MODELS).real_time_refresh().required())
            .input(InputSpec::int("max_tokens", "Max Tokens").advanced().value(json!(1000)).info("The maximum number of tokens to generate."))
            .input(str_input_adv("stop_sequence", "Stop Sequence", "Sequence where generation should stop."))
            .input(InputSpec::slider("temperature", "Temperature", 0.0, 2.0, 0.01).value(json!(0.1)).advanced().info("Controls randomness, higher values increase diversity."))
            .input(InputSpec::slider("top_p", "Top P", 0.0, 1.0, 0.01).value(json!(0.9)).advanced().info("The cumulative probability cutoff for token selection. Lower values mean sampling from a smaller, more top-weighted nucleus."))
            .input(InputSpec::slider("frequency_penalty", "Frequency Penalty", -2.0, 2.0, 0.01).value(json!(0.5)).advanced().info("Penalty for frequency of token usage."))
            .input(InputSpec::slider("presence_penalty", "Presence Penalty", -2.0, 2.0, 0.01).value(json!(0.3)).advanced().info("Penalty for token presence in prior text."))
            .input(InputSpec::int("seed", "Random Seed").advanced().value(json!(8)).info("The random seed for the model."))
            .input(InputSpec::bool("logprobs", "Log Probabilities").advanced().value(json!(true)).info("Whether to return log probabilities of the output tokens."))
            .input(InputSpec::int("top_logprobs", "Top Log Probabilities").advanced().value(json!(3)).info("Number of most likely tokens to return at each position."))
            .input(str_input_adv("logit_bias", "Logit Bias", "JSON string of token IDs to bias or suppress (e.g., {\"1003\": -100, \"1004\": 100})."))
            .output(base_outputs().remove(0))
            .output(base_outputs().remove(1))
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let model = self.build(ctx)?;
        run_model_component(ctx, &self.opts, output, model).await
    }
}

/// `WatsonxEmbeddingsComponent`.
pub struct WatsonxEmbeddingsComponent {
    opts: BuiltinOptions,
}

impl WatsonxEmbeddingsComponent {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for WatsonxEmbeddingsComponent {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("WatsonxEmbeddingsComponent", "IBM watsonx.ai Embeddings", "ibm")
            .icon("WatsonxAI")
            .description("Generate embeddings using IBM watsonx.ai models.")
            .input(InputSpec::dropdown("url", "watsonx API Endpoint", WATSONX_URLS).real_time_refresh().required().info("The base URL of the API."))
            .input(InputSpec::str("project_id", "watsonx Project_ID").info("The project ID associated with the embedding model."))
            .input(InputSpec::str("space_id", "watsonx Space_ID").info("The deployment space ID associated with the embedding model."))
            .input(InputSpec::secret("api_key", "Watsonx API Key").required().info("The API Key to use for the model."))
            .input(InputSpec::dropdown("model_name", "Model Name", WATSONX_EMBEDDINGS).real_time_refresh().required())
            .input(InputSpec::int("truncate_input_tokens", "Truncate Input Tokens").advanced().value(json!(200)))
            .input(InputSpec::bool("input_text", "Include the original text in the output").advanced().value(json!(true)))
            .output(OutputDef::new("embeddings", "Embedding Model", &["Embeddings"]).method("build_embeddings").no_tool())
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let model = opt(ctx, "model_name")?.unwrap_or_default();
        if let Some(r) = self.opts.override_embeddings(ctx, &model) {
            return Ok(FlowValue::Embeddings(r?));
        }
        Ok(FlowValue::Embeddings(build_watsonx_embeddings(&self.opts, ctx, &model)?))
    }
}

#[cfg(feature = "watsonx")]
fn build_watsonx_embeddings(opts: &BuiltinOptions, ctx: &ComponentContext, model: &str) -> Result<Arc<dyn EmbeddingModel>, ComponentError> {
    if model.is_empty() {
        return Err(ComponentError::build("watsonx: select a model"));
    }
    let cfg = watsonx_config(opts, ctx, model, "url")?;
    let mut e = nexura_watsonx::WatsonxEmbeddings::new(cfg);
    if let Some(n) = int_opt(ctx, "truncate_input_tokens")?.filter(|n| *n > 0) {
        e = e.with_truncate_input_tokens(n as u32);
    }
    Ok(Arc::new(e))
}

#[cfg(not(feature = "watsonx"))]
fn build_watsonx_embeddings(_opts: &BuiltinOptions, _ctx: &ComponentContext, _model: &str) -> Result<Arc<dyn EmbeddingModel>, ComponentError> {
    Err(ComponentError::build("watsonx support is not compiled in (enable the `watsonx` feature)"))
}

// ---------------------------------------------------------------------------------------------
// Bedrock Converse
// ---------------------------------------------------------------------------------------------

/// `AmazonBedrockConverseModel`: the Converse API (`BedrockChat` always uses Converse / ConverseStream).
pub struct BedrockConverseModel {
    opts: BuiltinOptions,
}

impl BedrockConverseModel {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }

    fn build(&self, ctx: &ComponentContext) -> Result<Arc<dyn ChatModel>, ComponentError> {
        let model = opt(ctx, "model_id")?.unwrap_or_default();
        if let Some(r) = self.opts.override_chat_model(ctx, &model) {
            return r;
        }
        build_converse(&self.opts, ctx, model)
    }
}

#[cfg(feature = "bedrock")]
fn build_converse(opts: &BuiltinOptions, ctx: &ComponentContext, model: String) -> Result<Arc<dyn ChatModel>, ComponentError> {
    let model = if model.is_empty() { "anthropic.claude-3-5-sonnet-20241022-v2:0".to_owned() } else { model };
    let mut b = nexura_bedrock::BedrockConfig::builder(model.clone()).no_env().transport(opts.transport_or_default());
    if let Some(r) = opt(ctx, "region_name")? {
        b = b.region(r);
    }
    if let Some(u) = opt(ctx, "endpoint_url")? {
        b = b.base_url(u);
    }
    if let (Some(ak), Some(sk)) = (secret_opt(ctx, "aws_access_key_id"), secret_opt(ctx, "aws_secret_access_key")) {
        let mut c = nexura_bedrock::AwsCredentials::new(ak, sk);
        if let Some(t) = secret_opt(ctx, "aws_session_token") {
            c = c.with_session_token(t);
        }
        b = b.credentials(c);
    }
    // `additional_model_fields` extends / overrides the provider-specific request fields (dict list or one dict).
    match ctx.input("additional_model_fields").map(FlowValue::to_json_value) {
        Some(Value::Object(m)) => {
            for (k, v) in m {
                b = b.additional_field(k, v);
            }
        }
        Some(Value::Array(a)) => {
            for item in a {
                if let Value::Object(m) = item {
                    for (k, v) in m {
                        b = b.additional_field(k, v);
                    }
                }
            }
        }
        _ => {}
    }
    let mut s = ModelSettings::new();
    if let Some(v) = float_opt(ctx, "temperature")? {
        s = s.temperature(v as f32);
    }
    if let Some(v) = int_opt(ctx, "max_tokens")?.filter(|v| *v > 0) {
        s = s.max_tokens(v as u32);
    }
    if let Some(v) = float_opt(ctx, "top_p")? {
        s = s.top_p(v as f32);
    }
    // top_k is only sent to Anthropic models, as in Langflow (the provider crate places it in the model request fields)
    if model.contains("anthropic.") {
        if let Some(k) = int_opt(ctx, "top_k")?.filter(|k| *k > 0) {
            s.top_k = Some(k as u32);
        }
    }
    let inner: Arc<dyn ChatModel> = Arc::new(nexura_bedrock::BedrockChat::new(b.build().map_err(nx)?));
    Ok(Arc::new(WithDefaults::new(inner, s)))
}

#[cfg(not(feature = "bedrock"))]
fn build_converse(_opts: &BuiltinOptions, _ctx: &ComponentContext, _model: String) -> Result<Arc<dyn ChatModel>, ComponentError> {
    Err(ComponentError::build("Amazon Bedrock support is not compiled in (enable the `bedrock` feature)"))
}

#[async_trait]
impl Component for BedrockConverseModel {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("AmazonBedrockConverseModel", "Amazon Bedrock Converse", "amazon")
            .icon("Amazon")
            .description("Generate text using Amazon Bedrock LLMs with the modern Converse API for improved conversation handling.");
        for i in base_inputs() {
            t = t.input(i);
        }
        let regions = ["us-east-1", "us-east-2", "us-west-2", "eu-west-1", "eu-west-2", "eu-central-1", "ap-southeast-1", "ap-northeast-1"];
        t.input(InputSpec::dropdown("model_id", "Model ID", &["anthropic.claude-3-5-sonnet-20241022-v2:0", "anthropic.claude-3-5-haiku-20241022-v1:0", "amazon.nova-pro-v1:0", "amazon.nova-lite-v1:0", "meta.llama3-1-70b-instruct-v1:0"]).value(json!("anthropic.claude-3-5-sonnet-20241022-v2:0")).info("List of available model IDs to choose from."))
            .input(InputSpec::secret("aws_access_key_id", "AWS Access Key ID").value(json!("AWS_ACCESS_KEY_ID")).info("The access key for your AWS account. Usually set in Python code as the environment variable 'AWS_ACCESS_KEY_ID'."))
            .input(InputSpec::secret("aws_secret_access_key", "AWS Secret Access Key").value(json!("AWS_SECRET_ACCESS_KEY")).info("The secret key for your AWS account. Usually set in Python code as the environment variable 'AWS_SECRET_ACCESS_KEY'."))
            .input(InputSpec::secret("aws_session_token", "AWS Session Token").advanced().info("The session key for your AWS account. Only needed for temporary credentials."))
            .input({ let mut k = InputSpec::secret("credentials_profile_name", "Credentials Profile Name").advanced().info("The name of the profile to use from your ~/.aws/credentials file. If not provided, the default profile will be used."); k.load_from_db = false; k })
            .input(InputSpec::dropdown("region_name", "Region Name", &regions).value(json!("us-east-1")).info("The AWS region where your Bedrock resources are located."))
            .input(InputSpec::message_text("endpoint_url", "Endpoint URL").advanced().info("The URL of the Bedrock endpoint to use."))
            .input(InputSpec::float("temperature", "Temperature").value(json!(0.7)).advanced().info("Controls randomness in output. Higher values make output more random."))
            .input(InputSpec::int("max_tokens", "Max Tokens").value(json!(4096)).advanced().info("Maximum number of tokens to generate."))
            .input(InputSpec::float("top_p", "Top P").value(json!(0.9)).advanced().info("Nucleus sampling parameter. Controls diversity of output."))
            .input(InputSpec::int("top_k", "Top K").value(json!(250)).advanced().info("Limits the number of highest probability vocabulary tokens to consider. Only sent to Anthropic models, the ones that document it for the Converse API; it is ignored for the others. Use 'Additional Model Fields' to pass a provider's own equivalent."))
            .input(InputSpec::bool("disable_streaming", "Disable Streaming").value(json!(false)).advanced().info("If True, disables streaming responses. Useful for batch processing."))
            .input(InputSpec::dict("additional_model_fields", "Additional Model Fields").advanced().list().info("Additional model-specific parameters for fine-tuning behavior."))
            .output(base_outputs().remove(0))
            .output(base_outputs().remove(1))
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let model = self.build(ctx)?;
        // `disable_streaming` is honoured by the shared runner reading `stream`; force it off here.
        if bool_or(ctx, "disable_streaming", false)? && output != "model_output" {
            let input = ctx.input("input_value").map(FlowValue::to_text).transpose()?.unwrap_or_default();
            if input.trim().is_empty() {
                return Err(ComponentError::build("The message you want to send to the model is empty."));
            }
            let system = opt(ctx, "system_message")?;
            let m = crate::models::run_chat(ctx, &model, &input, system.as_deref(), false).await?;
            ctx.set_status(json!(m.text));
            return Ok(FlowValue::Message(m));
        }
        run_model_component(ctx, &self.opts, output, model).await
    }
}
