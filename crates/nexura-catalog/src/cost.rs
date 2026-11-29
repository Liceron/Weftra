//! Cost calculation with LiteLLM semantics (spec 06 section 5.4), over [`nexura_core::Usage`].
//!
//! Formulas (`P` = prompt tokens, `C` = completion tokens, all rates picked with
//! [`ModelRow::rate`] so tiers and `_above_Nk_tokens` bands apply on `P`):
//!
//! ```text
//! write   = min(cache_creation_tokens, P)
//! read    = min(cache_read_tokens, P - write)
//! input   = (P - write - read) * input_rate
//! prompt  = input + read * cache_read_rate + write * cache_creation_rate
//! reason  = min(reasoning_tokens, C)
//! output  = (C - reason) * output_rate + reason * reasoning_rate
//! total   = prompt + output + input_cost_per_request
//! ```
//!
//! `cache_read_rate` and `cache_creation_rate` fall back to the input rate, `reasoning_rate` to the
//! output rate (never to zero). Embedding rows charge input only. A row with none of
//! `input_cost_per_token`, `output_cost_per_token` or `input_cost_per_request` is not priced and
//! yields `None`; a priced row missing one side treats that side as 0 (LiteLLM's rule). Usage
//! prompt counts are assumed to include cache reads and writes (as `nexura_llm::PriceTable` does).
//!
//! Dashscope-style `tiered_pricing` rows are all-or-nothing: the first tier with
//! `start < P <= end` (the last tier above the end) prices every token of the call.
//!
//! Not implemented: off-peak windows, regional/FedRAMP/Vertex-endpoint uplift multipliers,
//! per-modality (audio/image/video) token meters, character-priced legacy rows, web-search and tool
//! fees, discounts and margins.

use nexura_core::Usage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog::Catalog;
use crate::row::{ModelRow, RateContext, value_f64};

/// Options for one cost calculation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CostOptions {
    /// Service tier of the call (`flex`, `priority`, `batches`, ...); `None` is standard.
    pub service_tier: Option<String>,
}

/// Itemised cost of one call, in USD.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CostBreakdown {
    /// Uncached prompt tokens at the input rate.
    pub input_cost: f64,
    /// Cache-read tokens at the cache-read rate.
    pub cache_read_cost: f64,
    /// Cache-write tokens at the cache-creation rate.
    pub cache_creation_cost: f64,
    /// Non-reasoning completion tokens at the output rate.
    pub output_cost: f64,
    /// Reasoning tokens at the reasoning rate.
    pub reasoning_cost: f64,
    /// Flat per-request fee.
    pub request_cost: f64,
    /// `input + cache_read + cache_creation`.
    pub prompt_cost: f64,
    /// `output + reasoning`.
    pub completion_cost: f64,
    /// Everything: `prompt + completion + request`.
    pub total_cost: f64,
}

fn tier_for(row: &ModelRow, prompt: u64) -> Option<&Value> {
    let tiers = row.extra.get("tiered_pricing")?.as_array()?;
    let bounds = |t: &Value| -> Option<(f64, f64)> {
        let r = t.get("range")?.as_array()?;
        Some((r.first().and_then(Value::as_f64)?, r.get(1).and_then(Value::as_f64).unwrap_or(f64::INFINITY)))
    };
    let p = prompt as f64;
    tiers.iter().find(|t| bounds(t).is_some_and(|(s, e)| s < p && p <= e)).or_else(|| {
        let first = tiers.first()?;
        let last = tiers.last()?;
        if bounds(first).is_some_and(|(s, _)| p <= s) { Some(first) } else { Some(last) }
    })
}

impl Catalog {
    /// Cost of one call at standard tier, or `None` for an unknown or unpriced model, or usage
    /// that does not report prompt or completion tokens. Never invents a price.
    pub fn cost_for(&self, model: &str, provider: Option<&str>, usage: &Usage) -> Option<CostBreakdown> {
        self.cost_for_with(model, provider, usage, &CostOptions::default())
    }

    /// [`cost_for`](Self::cost_for) with a service tier. This is the authoritative calculator:
    /// the [`to_price_table`](Self::to_price_table) conversion cannot express tiers.
    pub fn cost_for_with(&self, model: &str, provider: Option<&str>, usage: &Usage, opts: &CostOptions) -> Option<CostBreakdown> {
        let (_, row) = self.lookup(model, provider)?;
        cost_for_row(row, usage, opts)
    }

    /// Cost of a rerank call: `input_cost_per_query * search_units` (falling back to the flat
    /// `input_cost_per_request` when the row has no per-query price). `None` when unpriced.
    pub fn rerank_cost(&self, model: &str, provider: Option<&str>, search_units: u64) -> Option<f64> {
        let (_, row) = self.lookup(model, provider)?;
        row.input_cost_per_query.map(|q| q * search_units as f64).or(row.input_cost_per_request)
    }

    /// Cost of generating `n` images. `size` selects a size variant such as `1K` or `1024`
    /// (`output_cost_per_image_{size}`), falling back to the plain per-image price.
    pub fn image_cost(&self, model: &str, provider: Option<&str>, n: u64, size: Option<&str>) -> Option<f64> {
        let (_, row) = self.lookup(model, provider)?;
        let per = size.and_then(|s| row.numeric(&format!("output_cost_per_image_{s}"))).or(row.output_cost_per_image)?;
        Some(per * n as f64)
    }

    /// Cost of `seconds` of audio/video. For output, `resolution` selects
    /// `output_cost_per_second_{resolution}` (`720p`, `4k`, ...), falling back to
    /// `output_cost_per_second` then `output_cost_per_video_per_second`; for input it uses
    /// `input_cost_per_second` then `input_cost_per_audio_per_second`.
    pub fn per_second_cost(&self, model: &str, provider: Option<&str>, seconds: f64, output: bool, resolution: Option<&str>) -> Option<f64> {
        let (_, row) = self.lookup(model, provider)?;
        let per = if output {
            resolution
                .and_then(|r| row.numeric(&format!("output_cost_per_second_{r}")))
                .or(row.output_cost_per_second)
                .or_else(|| row.numeric("output_cost_per_video_per_second"))
        } else {
            row.input_cost_per_second.or(row.input_cost_per_audio_per_second)
        }?;
        Some(per * seconds)
    }
}

/// Cost of `usage` against an already resolved row.
pub fn cost_for_row(row: &ModelRow, usage: &Usage, opts: &CostOptions) -> Option<CostBreakdown> {
    let prompt = usage.prompt_tokens;
    let completion = usage.completion_tokens;
    if prompt.is_none() && completion.is_none() {
        return None;
    }
    if row.input_cost_per_token.is_none() && row.output_cost_per_token.is_none() && row.input_cost_per_request.is_none() && !row.extra.contains_key("tiered_pricing") {
        return None;
    }
    let p = prompt.unwrap_or(0);
    let mut c = completion.unwrap_or(0);
    let is_embedding = row.mode.as_deref() == Some("embedding");
    if is_embedding {
        c = 0;
    }
    let ctx = RateContext { tier: opts.service_tier.as_deref(), inclusive_bands: row.litellm_provider.as_deref() == Some("xai") };
    let tier_obj = tier_for(row, p);
    let rate = |base: &str| -> Option<f64> { tier_obj.and_then(|t| t.get(base)).and_then(value_f64).or_else(|| row.rate(base, p, &ctx)) };

    let in_rate = rate("input_cost_per_token");
    let out_rate = rate("output_cost_per_token");
    let in_r = in_rate.unwrap_or(0.0);
    let out_r = out_rate.unwrap_or(0.0);
    let fireworks = row.litellm_provider.as_deref().is_some_and(|x| x.starts_with("fireworks_ai"));
    let read_r = rate("cache_read_input_token_cost").unwrap_or(if fireworks { in_r / 2.0 } else { in_r });
    let write_r = rate("cache_creation_input_token_cost").unwrap_or(in_r);
    let reason_r = rate("output_cost_per_reasoning_token").unwrap_or(out_r);

    let write = usage.cache_creation_input_tokens.unwrap_or(0).min(p);
    let read = usage.cached_prompt_tokens.or(usage.cache_read_input_tokens).unwrap_or(0).min(p - write);
    let uncached = p - write - read;
    let reason = usage.reasoning_tokens.unwrap_or(0).min(c);

    let input_cost = uncached as f64 * in_r;
    let cache_read_cost = read as f64 * read_r;
    let cache_creation_cost = write as f64 * write_r;
    let output_cost = (c - reason) as f64 * out_r;
    let reasoning_cost = reason as f64 * reason_r;
    let request_cost = rate("input_cost_per_request").unwrap_or(0.0);
    let prompt_cost = input_cost + cache_read_cost + cache_creation_cost;
    let completion_cost = output_cost + reasoning_cost;
    Some(CostBreakdown {
        input_cost,
        cache_read_cost,
        cache_creation_cost,
        output_cost,
        reasoning_cost,
        request_cost,
        prompt_cost,
        completion_cost,
        total_cost: prompt_cost + completion_cost + request_cost,
    })
}
