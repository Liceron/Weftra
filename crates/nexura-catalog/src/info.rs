//! [`ModelInfo`]: a view matching the keys of LiteLLM's `get_model_info` output.

use serde::{Deserialize, Serialize};

use crate::catalog::Catalog;
use crate::row::ModelRow;

/// The fields LiteLLM's `get_model_info` returns, for a gateway `/model/info` endpoint.
///
/// Absent values serialise as `null` (LiteLLM includes every key). As in LiteLLM, `max_tokens`
/// falls back to the output then input limit, and the two per-token costs default to 0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Catalogue key the row was found under.
    pub key: String,
    /// `max_tokens`, else `max_output_tokens`, else `max_input_tokens`.
    pub max_tokens: Option<u64>,
    /// Prompt limit.
    pub max_input_tokens: Option<u64>,
    /// Completion limit.
    pub max_output_tokens: Option<u64>,
    /// USD per prompt token (0 when the row has none).
    pub input_cost_per_token: f64,
    /// USD per cache-write prompt token.
    pub cache_creation_input_token_cost: Option<f64>,
    /// USD per cache-read prompt token.
    pub cache_read_input_token_cost: Option<f64>,
    /// USD per prompt character.
    pub input_cost_per_character: Option<f64>,
    /// Prompt rate above 128k tokens.
    pub input_cost_per_token_above_128k_tokens: Option<f64>,
    /// Prompt rate above 200k tokens.
    pub input_cost_per_token_above_200k_tokens: Option<f64>,
    /// USD per query (rerank/search).
    pub input_cost_per_query: Option<f64>,
    /// USD per input second.
    pub input_cost_per_second: Option<f64>,
    /// USD per audio prompt token.
    pub input_cost_per_audio_token: Option<f64>,
    /// USD per completion token (0 when the row has none).
    pub output_cost_per_token: f64,
    /// USD per reasoning token.
    pub output_cost_per_reasoning_token: Option<f64>,
    /// USD per completion character.
    pub output_cost_per_character: Option<f64>,
    /// USD per output second.
    pub output_cost_per_second: Option<f64>,
    /// USD per generated image.
    pub output_cost_per_image: Option<f64>,
    /// USD per audio completion token.
    pub output_cost_per_audio_token: Option<f64>,
    /// Completion rate above 128k tokens.
    pub output_cost_per_token_above_128k_tokens: Option<f64>,
    /// Completion rate above 200k tokens.
    pub output_cost_per_token_above_200k_tokens: Option<f64>,
    /// Embedding dimension.
    pub output_vector_size: Option<u64>,
    /// Provider slug.
    pub litellm_provider: Option<String>,
    /// Row mode.
    pub mode: Option<String>,
    /// Function calling support (`None` = unknown).
    pub supports_function_calling: Option<bool>,
    /// Parallel tool call support.
    pub supports_parallel_function_calling: Option<bool>,
    /// Vision support.
    pub supports_vision: Option<bool>,
    /// Audio input support.
    pub supports_audio_input: Option<bool>,
    /// Audio output support.
    pub supports_audio_output: Option<bool>,
    /// Prompt caching support.
    pub supports_prompt_caching: Option<bool>,
    /// Response schema support.
    pub supports_response_schema: Option<bool>,
    /// System message support.
    pub supports_system_messages: Option<bool>,
    /// Reasoning support.
    pub supports_reasoning: Option<bool>,
    /// Web search support.
    pub supports_web_search: Option<bool>,
    /// PDF input support.
    pub supports_pdf_input: Option<bool>,
    /// Tool choice support.
    pub supports_tool_choice: Option<bool>,
    /// Embedding image input support.
    pub supports_embedding_image_input: Option<bool>,
    /// Supported endpoints.
    pub supported_endpoints: Option<Vec<String>>,
    /// Supported input modalities.
    pub supported_modalities: Option<Vec<String>>,
    /// Supported output modalities.
    pub supported_output_modalities: Option<Vec<String>>,
    /// Retirement date.
    pub deprecation_date: Option<String>,
    /// Tokens per minute.
    pub tpm: Option<u64>,
    /// Requests per minute.
    pub rpm: Option<u64>,
}

impl ModelInfo {
    /// Build the view for a row stored under `key`.
    pub fn from_row(key: &str, r: &ModelRow) -> Self {
        let n = |k: &str| r.numeric(k);
        ModelInfo {
            key: key.to_string(),
            max_tokens: r.max_tokens.or(r.max_output_tokens).or(r.max_input_tokens),
            max_input_tokens: r.max_input_tokens,
            max_output_tokens: r.max_output_tokens,
            input_cost_per_token: r.input_cost_per_token.unwrap_or(0.0),
            cache_creation_input_token_cost: r.cache_creation_input_token_cost,
            cache_read_input_token_cost: r.cache_read_input_token_cost,
            input_cost_per_character: r.input_cost_per_character,
            input_cost_per_token_above_128k_tokens: n("input_cost_per_token_above_128k_tokens"),
            input_cost_per_token_above_200k_tokens: n("input_cost_per_token_above_200k_tokens"),
            input_cost_per_query: r.input_cost_per_query,
            input_cost_per_second: r.input_cost_per_second,
            input_cost_per_audio_token: r.input_cost_per_audio_token,
            output_cost_per_token: r.output_cost_per_token.unwrap_or(0.0),
            output_cost_per_reasoning_token: r.output_cost_per_reasoning_token,
            output_cost_per_character: r.output_cost_per_character,
            output_cost_per_second: r.output_cost_per_second,
            output_cost_per_image: r.output_cost_per_image,
            output_cost_per_audio_token: r.output_cost_per_audio_token,
            output_cost_per_token_above_128k_tokens: n("output_cost_per_token_above_128k_tokens"),
            output_cost_per_token_above_200k_tokens: n("output_cost_per_token_above_200k_tokens"),
            output_vector_size: r.output_vector_size,
            litellm_provider: r.litellm_provider.clone(),
            mode: r.mode.clone(),
            supports_function_calling: r.supports_function_calling,
            supports_parallel_function_calling: r.supports_parallel_function_calling,
            supports_vision: r.supports_vision,
            supports_audio_input: r.supports_audio_input,
            supports_audio_output: r.supports_audio_output,
            supports_prompt_caching: r.supports_prompt_caching,
            supports_response_schema: r.supports_response_schema,
            supports_system_messages: r.supports_system_messages,
            supports_reasoning: r.supports_reasoning,
            supports_web_search: r.supports_web_search,
            supports_pdf_input: r.supports_pdf_input,
            supports_tool_choice: r.supports_tool_choice,
            supports_embedding_image_input: r.supports_embedding_image_input,
            supported_endpoints: r.supported_endpoints.clone(),
            supported_modalities: r.supported_modalities.clone(),
            supported_output_modalities: r.supported_output_modalities.clone(),
            deprecation_date: r.deprecation_date.clone(),
            tpm: r.tpm,
            rpm: r.rpm,
        }
    }
}

impl Catalog {
    /// LiteLLM-style `get_model_info`: resolve the row (see [`Catalog::lookup`]) and return its
    /// [`ModelInfo`] view. `None` when the model is not mapped.
    pub fn get_model_info(&self, model: &str, provider: Option<&str>) -> Option<ModelInfo> {
        let (key, row) = self.lookup(model, provider)?;
        Some(ModelInfo::from_row(key, row))
    }
}
