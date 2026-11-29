//! [`ModelRow`]: one entry of the catalogue, typed for the common keys and lossless for the rest.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Parse a catalogue number: JSON numbers, or strings such as `"4e-07"`.
pub(crate) fn value_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn value_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)),
        Value::String(s) => s.trim().parse::<u64>().ok().or_else(|| s.trim().parse::<f64>().ok().filter(|f| *f >= 0.0).map(|f| f as u64)),
        _ => None,
    }
}

fn lenient_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => Ok(None),
        Some(v) => value_f64(&v).map(Some).ok_or_else(|| serde::de::Error::custom(format!("expected a number, found {v}"))),
    }
}

fn lenient_u64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => Ok(None),
        Some(v) => value_u64(&v).map(Some).ok_or_else(|| serde::de::Error::custom(format!("expected a count, found {v}"))),
    }
}

/// Parse the part of a rate key after `{base}_above_`: `200k_tokens` or `200k_tokens_flex`.
/// Returns the threshold in tokens and the optional tier suffix.
pub(crate) fn parse_band(rest: &str) -> Option<(u64, Option<&str>)> {
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let n: u64 = rest[..digits].parse().ok()?;
    let mut tail = &rest[digits..];
    let mult = if let Some(t) = tail.strip_prefix('k') {
        tail = t;
        1000
    } else {
        1
    };
    let tail = tail.strip_prefix("_tokens")?;
    if tail.is_empty() {
        Some((n.checked_mul(mult)?, None))
    } else {
        tail.strip_prefix('_').filter(|s| !s.is_empty()).map(|s| (n * mult, Some(s)))
    }
}

/// How a rate is chosen for one call: service tier and band-edge inclusivity.
#[derive(Debug, Clone, Copy, Default)]
pub struct RateContext<'a> {
    /// Service tier of the call (`flex`, `priority`, `batches`, ...). `None` means standard.
    pub tier: Option<&'a str>,
    /// Band edges are inclusive (`prompt >= threshold`), as for `xai` rows.
    pub inclusive_bands: bool,
}

/// One catalogue row (the value stored under a model key in
/// `model_prices_and_context_window.json`).
///
/// Common keys are typed; everything else, including tiered `_above_Nk_tokens` rates, per-tier
/// (`_flex`, `_priority`, `_batches`) rates, nested objects and provider flags, stays in
/// [`extra`](Self::extra) and survives a serialise round trip. Use [`numeric`](Self::numeric) and
/// [`rate`](Self::rate) to read any numeric key regardless of where it is stored.
///
/// Capability flags are `Option<bool>`: `None` means the catalogue does not say (unknown, not false).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelRow {
    /// Legacy context size (LiteLLM treats it as the output limit for most rows).
    #[serde(default, deserialize_with = "lenient_u64", skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Maximum prompt size in tokens.
    #[serde(default, deserialize_with = "lenient_u64", skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    /// Maximum completion size in tokens.
    #[serde(default, deserialize_with = "lenient_u64", skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// Maximum query size (rerank rows).
    #[serde(default, deserialize_with = "lenient_u64", skip_serializing_if = "Option::is_none")]
    pub max_query_tokens: Option<u64>,
    /// Embedding dimension.
    #[serde(default, deserialize_with = "lenient_u64", skip_serializing_if = "Option::is_none")]
    pub output_vector_size: Option<u64>,
    /// Tokens per minute limit.
    #[serde(default, deserialize_with = "lenient_u64", skip_serializing_if = "Option::is_none")]
    pub tpm: Option<u64>,
    /// Requests per minute limit.
    #[serde(default, deserialize_with = "lenient_u64", skip_serializing_if = "Option::is_none")]
    pub rpm: Option<u64>,

    /// USD per prompt token.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub input_cost_per_token: Option<f64>,
    /// USD per completion token.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub output_cost_per_token: Option<f64>,
    /// USD per reasoning token (else reasoning is billed at the output rate).
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub output_cost_per_reasoning_token: Option<f64>,
    /// USD per prompt token served from the provider's cache.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub cache_read_input_token_cost: Option<f64>,
    /// USD per prompt token written to the provider's cache.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_token_cost: Option<f64>,
    /// USD per audio prompt token.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub input_cost_per_audio_token: Option<f64>,
    /// USD per audio completion token.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub output_cost_per_audio_token: Option<f64>,
    /// USD per image prompt token.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub input_cost_per_image_token: Option<f64>,
    /// USD per image completion token.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub output_cost_per_image_token: Option<f64>,
    /// USD per video prompt token.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub input_cost_per_video_token: Option<f64>,
    /// USD per input image (vision, per image).
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub input_cost_per_image: Option<f64>,
    /// USD per generated image (size variants such as `output_cost_per_image_1K` live in `extra`).
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub output_cost_per_image: Option<f64>,
    /// USD per second of input (audio transcription and similar).
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub input_cost_per_second: Option<f64>,
    /// USD per second of output (resolution variants live in `extra`).
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub output_cost_per_second: Option<f64>,
    /// USD per second of input audio.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub input_cost_per_audio_per_second: Option<f64>,
    /// USD per query (rerank and search rows).
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub input_cost_per_query: Option<f64>,
    /// USD flat fee per request.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub input_cost_per_request: Option<f64>,
    /// USD per prompt character (legacy Vertex rows).
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub input_cost_per_character: Option<f64>,
    /// USD per completion character (legacy Vertex rows).
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub output_cost_per_character: Option<f64>,
    /// USD per input pixel.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub input_cost_per_pixel: Option<f64>,
    /// USD per output pixel.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub output_cost_per_pixel: Option<f64>,
    /// USD per OCR page.
    #[serde(default, deserialize_with = "lenient_f64", skip_serializing_if = "Option::is_none")]
    pub ocr_cost_per_page: Option<f64>,

    /// Provider slug (`openai`, `bedrock_converse`, `vertex_ai-anthropic_models`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub litellm_provider: Option<String>,
    /// Row mode: `chat`, `embedding`, `rerank`, `image_generation`, ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Date after which the provider retires the model (`YYYY-MM-DD`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecation_date: Option<String>,
    /// Recommended replacement for a deprecated model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor_model: Option<String>,
    /// Pricing page URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// When set, this row is an alias of another key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias_of: Option<String>,
    /// Endpoints the model serves (`/v1/chat/completions`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_endpoints: Option<Vec<String>>,
    /// Input modalities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_modalities: Option<Vec<String>>,
    /// Output modalities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_output_modalities: Option<Vec<String>>,

    /// `supports_function_calling`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_function_calling: Option<bool>,
    /// `supports_parallel_function_calling`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_parallel_function_calling: Option<bool>,
    /// `supports_tool_choice`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tool_choice: Option<bool>,
    /// `supports_vision`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    /// `supports_pdf_input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_pdf_input: Option<bool>,
    /// `supports_audio_input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_audio_input: Option<bool>,
    /// `supports_audio_output`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_audio_output: Option<bool>,
    /// `supports_video_input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_video_input: Option<bool>,
    /// `supports_system_messages`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_system_messages: Option<bool>,
    /// `supports_assistant_prefill`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_assistant_prefill: Option<bool>,
    /// `supports_response_schema`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_response_schema: Option<bool>,
    /// `supports_prompt_caching`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_prompt_caching: Option<bool>,
    /// `supports_reasoning`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    /// `supports_web_search`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_web_search: Option<bool>,
    /// `supports_computer_use`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_computer_use: Option<bool>,
    /// `supports_embedding_image_input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_embedding_image_input: Option<bool>,
    /// `supports_native_streaming`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_native_streaming: Option<bool>,

    /// Every key not typed above (tiered and per-service-tier rates, nested objects, provider flags),
    /// preserved verbatim.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ModelRow {
    /// Parse one row from a JSON value.
    pub fn from_value(v: Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(v)
    }

    /// Serialise the row to a JSON object.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Value of any numeric key (typed or in `extra`), with string numbers parsed.
    /// No tier or band logic: the key is looked up literally.
    pub fn numeric(&self, key: &str) -> Option<f64> {
        match key {
            "input_cost_per_token" => self.input_cost_per_token,
            "output_cost_per_token" => self.output_cost_per_token,
            "output_cost_per_reasoning_token" => self.output_cost_per_reasoning_token,
            "cache_read_input_token_cost" => self.cache_read_input_token_cost,
            "cache_creation_input_token_cost" => self.cache_creation_input_token_cost,
            "input_cost_per_audio_token" => self.input_cost_per_audio_token,
            "output_cost_per_audio_token" => self.output_cost_per_audio_token,
            "input_cost_per_image_token" => self.input_cost_per_image_token,
            "output_cost_per_image_token" => self.output_cost_per_image_token,
            "input_cost_per_video_token" => self.input_cost_per_video_token,
            "input_cost_per_image" => self.input_cost_per_image,
            "output_cost_per_image" => self.output_cost_per_image,
            "input_cost_per_second" => self.input_cost_per_second,
            "output_cost_per_second" => self.output_cost_per_second,
            "input_cost_per_audio_per_second" => self.input_cost_per_audio_per_second,
            "input_cost_per_query" => self.input_cost_per_query,
            "input_cost_per_request" => self.input_cost_per_request,
            "input_cost_per_character" => self.input_cost_per_character,
            "output_cost_per_character" => self.output_cost_per_character,
            "input_cost_per_pixel" => self.input_cost_per_pixel,
            "output_cost_per_pixel" => self.output_cost_per_pixel,
            "ocr_cost_per_page" => self.ocr_cost_per_page,
            _ => self.extra.get(key).and_then(value_f64),
        }
    }

    /// Value of any boolean key (typed `supports_*` or in `extra`). `None` when absent.
    pub fn flag_by_key(&self, key: &str) -> Option<bool> {
        match key {
            "supports_function_calling" => self.supports_function_calling,
            "supports_parallel_function_calling" => self.supports_parallel_function_calling,
            "supports_tool_choice" => self.supports_tool_choice,
            "supports_vision" => self.supports_vision,
            "supports_pdf_input" => self.supports_pdf_input,
            "supports_audio_input" => self.supports_audio_input,
            "supports_audio_output" => self.supports_audio_output,
            "supports_video_input" => self.supports_video_input,
            "supports_system_messages" => self.supports_system_messages,
            "supports_assistant_prefill" => self.supports_assistant_prefill,
            "supports_response_schema" => self.supports_response_schema,
            "supports_prompt_caching" => self.supports_prompt_caching,
            "supports_reasoning" => self.supports_reasoning,
            "supports_web_search" => self.supports_web_search,
            "supports_computer_use" => self.supports_computer_use,
            "supports_embedding_image_input" => self.supports_embedding_image_input,
            "supports_native_streaming" => self.supports_native_streaming,
            _ => self.extra.get(key).and_then(Value::as_bool),
        }
    }

    /// Pick the rate for `base` (for example `input_cost_per_token`) for a call whose prompt has
    /// `prompt_tokens` tokens, following the catalogue key grammar `{base}[_above_{N}k_tokens][_{tier}]`.
    ///
    /// Candidates are the plain key, the plain key for the call's tier, and every band key whose
    /// threshold the prompt exceeds (strictly, or inclusively with
    /// [`RateContext::inclusive_bands`]). The highest band wins and, within a band, the call's own
    /// tier beats the standard rate. A tier the row does not price falls back to the standard rate,
    /// never to zero. `None` when the row has no applicable key.
    pub fn rate(&self, base: &str, prompt_tokens: u64, ctx: &RateContext<'_>) -> Option<f64> {
        let mut best: Option<((u64, bool), f64)> = None;
        let mut consider = |rank: (u64, bool), v: f64| {
            if best.is_none_or(|(r, _)| rank > r) {
                best = Some((rank, v));
            }
        };
        if let Some(v) = self.numeric(base) {
            consider((0, false), v);
        }
        if let Some(t) = ctx.tier {
            if let Some(v) = self.numeric(&format!("{base}_{t}")) {
                consider((0, true), v);
            }
        }
        let prefix = format!("{base}_above_");
        for (k, v) in self.extra.range(prefix.clone()..).take_while(|(k, _)| k.starts_with(&prefix)) {
            let Some((threshold, suffix)) = parse_band(&k[prefix.len()..]) else { continue };
            let reached = if ctx.inclusive_bands { prompt_tokens >= threshold } else { prompt_tokens > threshold };
            if !reached {
                continue;
            }
            let Some(v) = value_f64(v) else { continue };
            match suffix {
                None => consider((threshold, false), v),
                Some(s) if ctx.tier == Some(s) => consider((threshold, true), v),
                Some(_) => {}
            }
        }
        best.map(|(_, v)| v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn band_parsing() {
        assert_eq!(parse_band("200k_tokens"), Some((200_000, None)));
        assert_eq!(parse_band("128k_tokens_flex"), Some((128_000, Some("flex"))));
        assert_eq!(parse_band("272000_tokens"), Some((272_000, None)));
        assert_eq!(parse_band("1hr_above_100k_tokens"), None);
        assert_eq!(parse_band("1hr"), None);
        assert_eq!(parse_band("200k_tokens_"), None);
    }

    #[test]
    fn string_numbers_and_extra_round_trip() {
        let v = json!({"input_cost_per_token": "4e-07", "max_input_tokens": "8192", "mode": "chat",
            "weird_key": {"a": [1, 2]}, "supports_vision": true, "supports_bedrock_x": false});
        let row = ModelRow::from_value(v).unwrap();
        assert_eq!(row.input_cost_per_token, Some(4e-7));
        assert_eq!(row.max_input_tokens, Some(8192));
        assert_eq!(row.flag_by_key("supports_bedrock_x"), Some(false));
        let back = row.to_value();
        assert_eq!(back["weird_key"], json!({"a": [1, 2]}));
        assert_eq!(back["supports_bedrock_x"], json!(false));
        assert_eq!(ModelRow::from_value(back).unwrap(), row);
    }

    #[test]
    fn junk_price_is_an_error() {
        assert!(ModelRow::from_value(json!({"input_cost_per_token": "n/a"})).is_err());
    }

    #[test]
    fn rate_bands_and_tiers() {
        let row = ModelRow::from_value(json!({
            "input_cost_per_token": 1.0, "input_cost_per_token_flex": 0.5,
            "input_cost_per_token_above_200k_tokens": 2.0,
            "input_cost_per_token_above_200k_tokens_flex": 1.5,
            "input_cost_per_token_above_32k_tokens": 1.2,
            "input_cost_per_token_above_32k_tokens_batches": 0.1,
        }))
        .unwrap();
        let std = RateContext::default();
        assert_eq!(row.rate("input_cost_per_token", 32_000, &std), Some(1.0));
        assert_eq!(row.rate("input_cost_per_token", 32_001, &std), Some(1.2));
        assert_eq!(row.rate("input_cost_per_token", 200_000, &std), Some(1.2));
        assert_eq!(row.rate("input_cost_per_token", 200_001, &std), Some(2.0));
        let flex = RateContext { tier: Some("flex"), inclusive_bands: false };
        assert_eq!(row.rate("input_cost_per_token", 10, &flex), Some(0.5));
        // in the 32k band flex has no rate: the band's standard rate beats the base flex rate
        assert_eq!(row.rate("input_cost_per_token", 40_000, &flex), Some(1.2));
        assert_eq!(row.rate("input_cost_per_token", 300_000, &flex), Some(1.5));
        let incl = RateContext { tier: None, inclusive_bands: true };
        assert_eq!(row.rate("input_cost_per_token", 200_000, &incl), Some(2.0));
        assert_eq!(row.rate("output_cost_per_token", 1, &std), None);
    }
}
