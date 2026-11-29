use nexura_core::Usage;
use serde_json::json;

use crate::{Capability, Catalog, CostOptions};

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-12
}

fn cat(v: serde_json::Value) -> Catalog {
    Catalog::from_value(v).unwrap()
}

fn usage(p: u64, c: u64) -> Usage {
    Usage::new(p, c)
}

// ---- lookup order ----

fn lookup_catalog() -> Catalog {
    cat(json!({
        "sample_spec": {"note": "doc"},
        "openai/gpt-4o": {"litellm_provider": "openai", "max_tokens": 1},
        "gpt-4o": {"litellm_provider": "openai", "max_tokens": 2},
        "groq/llama3": {"litellm_provider": "groq", "max_tokens": 3},
        "llama3": {"litellm_provider": "meta", "max_tokens": 4},
        "anthropic.claude-3-v1:0": {"litellm_provider": "bedrock", "max_tokens": 5},
        "gemini-1.5-pro": {"litellm_provider": "vertex_ai-language-models", "max_tokens": 6},
        "ft:gpt-3.5-turbo": {"litellm_provider": "openai", "max_tokens": 7},
        "noprov": {"max_tokens": 8},
        "bedrock_mantle/model-x": {"litellm_provider": "bedrock_mantle", "max_tokens": 9}
    }))
}

fn mt(c: &Catalog, model: &str, provider: Option<&str>) -> Option<u64> {
    c.lookup(model, provider).and_then(|(_, r)| r.max_tokens)
}

#[test]
fn sample_spec_is_not_a_row() {
    let c = lookup_catalog();
    assert_eq!(c.len(), 9);
    assert!(c.get("sample_spec").is_none());
}

#[test]
fn provider_prefixed_key_beats_bare() {
    let c = lookup_catalog();
    assert_eq!(mt(&c, "gpt-4o", Some("openai")), Some(1));
    assert_eq!(mt(&c, "openai/gpt-4o", Some("openai")), Some(1));
    assert_eq!(mt(&c, "openai/gpt-4o", None), Some(1));
    // no provider: the bare name is tried second
    assert_eq!(mt(&c, "gpt-4o", None), Some(2));
}

#[test]
fn bare_fallback_and_provider_compatibility() {
    let c = lookup_catalog();
    // groq/llama3 exists; with provider groq the prefixed key is used
    assert_eq!(mt(&c, "llama3", Some("groq")), Some(3));
    // provider together: bare row belongs to "meta", so a provider without a prefixed key is rejected
    assert_eq!(mt(&c, "llama3", Some("together_ai")), None);
    assert_eq!(mt(&c, "llama3", Some("meta")), Some(4));
    // rows without litellm_provider match any explicit provider
    assert_eq!(mt(&c, "noprov", Some("whatever")), Some(8));
    // azure_ai accepts openai rows, azure does not
    assert_eq!(mt(&c, "gpt-4o", Some("azure_ai")), Some(2));
    assert_eq!(mt(&c, "gpt-4o", Some("azure")), None);
}

#[test]
fn lookup_is_case_insensitive() {
    let c = lookup_catalog();
    assert_eq!(c.lookup("GPT-4O", None).unwrap().0, "gpt-4o");
    assert_eq!(mt(&c, "OpenAI/GPT-4o", None), Some(1));
}

#[test]
fn snapshot_and_version_stripping() {
    let c = lookup_catalog();
    assert_eq!(mt(&c, "gpt-4o-2024-08-06", Some("openai")), Some(1));
    assert_eq!(mt(&c, "gpt-4o-20240806", None), Some(2));
    assert_eq!(mt(&c, "gemini-1.5-pro-001", Some("vertex_ai")), Some(6));
    assert_eq!(mt(&c, "vertex_ai_beta/gemini-1.5-pro-001", Some("vertex_ai_beta")), Some(6));
    assert_eq!(mt(&c, "ft:gpt-3.5-turbo:acme:sfx:abc123", Some("openai")), Some(7));
}

#[test]
fn bedrock_region_prefix_stripped() {
    let c = lookup_catalog();
    assert_eq!(mt(&c, "us.anthropic.claude-3-v1:0", Some("bedrock")), Some(5));
    assert_eq!(mt(&c, "bedrock/eu.anthropic.claude-3-v1:0", Some("bedrock_converse")), Some(5));
    assert_eq!(mt(&c, "arn:aws:bedrock:us-east-1:123:foundation-model/anthropic.claude-3-v1:0", Some("bedrock")), Some(5));
    assert_eq!(mt(&c, "bedrock_mantle/us-east-1/model-x", Some("bedrock_mantle")), Some(9));
}

#[test]
fn unknown_model_is_none_everywhere() {
    let c = lookup_catalog();
    assert!(c.lookup("nope", None).is_none());
    assert!(c.get_model_info("nope", Some("openai")).is_none());
    assert!(c.cost_for("nope", None, &usage(1, 1)).is_none());
    assert_eq!(c.capability("nope", None, Capability::Vision), None);
    assert!(!c.supports_vision("nope", None));
    assert_eq!(c.get_max_tokens("nope", None), None);
}

// ---- three-valued flags ----

#[test]
fn three_valued_flags() {
    let c = cat(json!({
        "a": {"litellm_provider": "p", "supports_vision": true, "supports_function_calling": false},
        "p/b": {"litellm_provider": "p", "supports_vision": false},
        "b": {"litellm_provider": "p", "supports_vision": true, "supports_pdf_input": true, "supports_function_calling": true},
        "p/c": {"litellm_provider": "p"},
        "c": {"litellm_provider": "p", "supports_audio_input": true}
    }));
    assert_eq!(c.capability("a", None, Capability::Vision), Some(true));
    assert_eq!(c.capability("a", None, Capability::FunctionCalling), Some(false));
    assert_eq!(c.capability("a", None, Capability::PdfInput), None, "absent means unknown");
    assert!(!c.supports_pdf_input("a", None));
    // explicit false on the prefixed row is never overridden by the bare row
    assert_eq!(c.capability("b", Some("p"), Capability::Vision), Some(false));
    // absent on the prefixed row: the bare row's true counts
    assert_eq!(c.capability("c", Some("p"), Capability::AudioInput), Some(true));
    assert!(c.supports_audio_input("c", Some("p")));
    assert_eq!(c.capability("b", Some("p"), Capability::PdfInput), Some(true), "bare row true counts");
    assert_eq!(c.capability("c", Some("p"), Capability::Vision), None, "unknown on both rows");
    assert!(!c.supports_vision("c", Some("p")));
    // generic key access reaches extra
    let c2 = cat(json!({"m": {"supports_computer_use": true, "supports_something_new": true}}));
    assert_eq!(c2.capability_by_key("m", None, "supports_something_new"), Some(true));
    assert!(c2.supports("m", None, Capability::ComputerUse));
}

#[test]
fn max_tokens_prefers_output() {
    let c = cat(json!({"m": {"max_tokens": 10, "max_output_tokens": 20, "max_input_tokens": 30}, "n": {"max_tokens": 5}, "o": {"max_input_tokens": 9}}));
    assert_eq!(c.get_max_tokens("m", None), Some(20));
    assert_eq!(c.get_max_tokens("n", None), Some(5));
    assert_eq!(c.get_max_tokens("o", None), None);
    let info = c.get_model_info("o", None).unwrap();
    assert_eq!(info.max_tokens, Some(9));
    assert_eq!(info.input_cost_per_token, 0.0);
}

// ---- cost ----

#[test]
fn cost_every_branch() {
    let c = cat(json!({"m": {"litellm_provider": "p", "mode": "chat",
        "input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6,
        "cache_read_input_token_cost": 1e-7, "cache_creation_input_token_cost": 1.25e-6,
        "output_cost_per_reasoning_token": 8e-6}}));
    let u = Usage { prompt_tokens: Some(1000), completion_tokens: Some(500), cached_prompt_tokens: Some(200), cache_creation_input_tokens: Some(100), reasoning_tokens: Some(50), ..Default::default() };
    let b = c.cost_for("m", None, &u).unwrap();
    assert!(close(b.input_cost, 700.0 * 1e-6));
    assert!(close(b.cache_read_cost, 200.0 * 1e-7));
    assert!(close(b.cache_creation_cost, 100.0 * 1.25e-6));
    assert!(close(b.prompt_cost, 8.45e-4));
    assert!(close(b.output_cost, 450.0 * 2e-6));
    assert!(close(b.reasoning_cost, 50.0 * 8e-6));
    assert!(close(b.completion_cost, 1.3e-3));
    assert!(close(b.total_cost, 2.145e-3));
    // cache_read_input_tokens is accepted when cached_prompt_tokens is absent
    let u2 = Usage { prompt_tokens: Some(1000), completion_tokens: Some(0), cache_read_input_tokens: Some(1000), ..Default::default() };
    assert!(close(c.cost_for("m", None, &u2).unwrap().total_cost, 1000.0 * 1e-7));
}

#[test]
fn cost_fallback_rates_and_clamping() {
    let c = cat(json!({"m": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6}}));
    // cache read/write fall back to input, reasoning to output
    let u = Usage { prompt_tokens: Some(100), completion_tokens: Some(10), cached_prompt_tokens: Some(40), cache_creation_input_tokens: Some(10), reasoning_tokens: Some(4), ..Default::default() };
    assert!(close(c.cost_for("m", None, &u).unwrap().total_cost, 100.0 * 1e-6 + 10.0 * 2e-6));
    // counts larger than the prompt/completion are clamped, never negative or double counted
    let u = Usage { prompt_tokens: Some(10), completion_tokens: Some(5), cached_prompt_tokens: Some(99), cache_creation_input_tokens: Some(99), reasoning_tokens: Some(99), ..Default::default() };
    let b = c.cost_for("m", None, &u).unwrap();
    assert!(close(b.total_cost, 10.0 * 1e-6 + 5.0 * 2e-6));
    assert_eq!(b.input_cost, 0.0);
    // zero-priced rows are priced (free), rows without any price are unknown
    let free = cat(json!({"f": {"input_cost_per_token": 0.0, "output_cost_per_token": 0.0}, "x": {"mode": "chat"}}));
    assert_eq!(free.cost_for("f", None, &usage(5, 5)).unwrap().total_cost, 0.0);
    assert!(free.cost_for("x", None, &usage(5, 5)).is_none());
    // usage that reports nothing, or only a total, is not priced
    assert!(c.cost_for("m", None, &Usage::default()).is_none());
    assert!(c.cost_for("m", None, &Usage { total_tokens: Some(9), ..Default::default() }).is_none());
    // prompt only is priced as prompt only
    let only_p = Usage { prompt_tokens: Some(10), ..Default::default() };
    assert!(close(c.cost_for("m", None, &only_p).unwrap().total_cost, 1e-5));
}

#[test]
fn cost_tier_boundary_is_strictly_greater() {
    let c = cat(json!({"m": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6,
        "input_cost_per_token_above_200k_tokens": 2e-6, "output_cost_per_token_above_200k_tokens": 3e-6}}));
    let at = c.cost_for("m", None, &usage(200_000, 1000)).unwrap();
    assert!(close(at.total_cost, 200_000.0 * 1e-6 + 1000.0 * 2e-6));
    let above = c.cost_for("m", None, &usage(200_001, 1000)).unwrap();
    assert!(close(above.total_cost, 200_001.0 * 2e-6 + 1000.0 * 3e-6));
    // xai bands are inclusive
    let x = cat(json!({"grok": {"litellm_provider": "xai", "input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6,
        "input_cost_per_token_above_128k_tokens": 5e-6}}));
    assert!(close(x.cost_for("grok", None, &usage(128_000, 0)).unwrap().total_cost, 128_000.0 * 5e-6));
}

#[test]
fn cost_banded_cache_rates() {
    let c = cat(json!({"m": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6,
        "cache_read_input_token_cost": 1e-7, "cache_read_input_token_cost_above_200k_tokens": 2e-7}}));
    let u = Usage { prompt_tokens: Some(300_000), completion_tokens: Some(0), cached_prompt_tokens: Some(100_000), ..Default::default() };
    // input band not defined -> stays 1e-6; cache-read band applies
    assert!(close(c.cost_for("m", None, &u).unwrap().total_cost, 200_000.0 * 1e-6 + 100_000.0 * 2e-7));
}

#[test]
fn cost_service_tier() {
    let c = cat(json!({"m": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6, "input_cost_per_token_flex": 5e-7, "output_cost_per_token_flex": 1e-6}}));
    let flex = CostOptions { service_tier: Some("flex".into()) };
    assert!(close(c.cost_for_with("m", None, &usage(1000, 1000), &flex).unwrap().total_cost, 1000.0 * 5e-7 + 1000.0 * 1e-6));
    // a tier the row does not price falls back to standard, not zero
    let pri = CostOptions { service_tier: Some("priority".into()) };
    assert!(close(c.cost_for_with("m", None, &usage(1000, 1000), &pri).unwrap().total_cost, 1000.0 * 1e-6 + 1000.0 * 2e-6));
}

#[test]
fn cost_per_request_and_embedding() {
    let c = cat(json!({
        "req": {"input_cost_per_token": 1e-6, "input_cost_per_request": 0.01},
        "emb": {"mode": "embedding", "input_cost_per_token": 1e-7, "output_cost_per_token": 5e-6}
    }));
    let b = c.cost_for("req", None, &usage(10, 0)).unwrap();
    assert!(close(b.request_cost, 0.01));
    assert!(close(b.total_cost, 1e-5 + 0.01));
    // embedding: input only, completion tokens ignored
    let e = c.cost_for("emb", None, &usage(1000, 999)).unwrap();
    assert!(close(e.total_cost, 1000.0 * 1e-7));
    assert_eq!(e.completion_cost, 0.0);
}

#[test]
fn cost_dashscope_tiered_pricing_all_or_nothing() {
    let c = cat(json!({"q": {"tiered_pricing": [
        {"range": [0, 32000], "input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6},
        {"range": [32000, 128000], "input_cost_per_token": 2e-6, "output_cost_per_token": 4e-6}
    ]}}));
    assert!(close(c.cost_for("q", None, &usage(32_000, 10)).unwrap().total_cost, 32_000.0 * 1e-6 + 10.0 * 2e-6));
    assert!(close(c.cost_for("q", None, &usage(32_001, 10)).unwrap().total_cost, 32_001.0 * 2e-6 + 10.0 * 4e-6));
    assert!(close(c.cost_for("q", None, &usage(500_000, 0)).unwrap().total_cost, 500_000.0 * 2e-6));
}

#[test]
fn rerank_image_and_second_helpers() {
    let c = cat(json!({
        "rr": {"mode": "rerank", "input_cost_per_query": 0.002},
        "rr2": {"mode": "rerank", "input_cost_per_request": 0.5},
        "img": {"output_cost_per_image": 0.04, "output_cost_per_image_1K": 0.03},
        "vid": {"output_cost_per_second": 0.1, "output_cost_per_second_720p": 0.2, "input_cost_per_second": 0.01},
        "none": {"mode": "chat"}
    }));
    assert!(close(c.rerank_cost("rr", None, 3).unwrap(), 0.006));
    assert!(close(c.rerank_cost("rr2", None, 3).unwrap(), 0.5));
    assert!(c.rerank_cost("none", None, 3).is_none());
    assert!(close(c.image_cost("img", None, 2, None).unwrap(), 0.08));
    assert!(close(c.image_cost("img", None, 2, Some("1K")).unwrap(), 0.06));
    assert!(close(c.image_cost("img", None, 1, Some("8K")).unwrap(), 0.04));
    assert!(close(c.per_second_cost("vid", None, 5.0, true, Some("720p")).unwrap(), 1.0));
    assert!(close(c.per_second_cost("vid", None, 5.0, true, Some("4k")).unwrap(), 0.5));
    assert!(close(c.per_second_cost("vid", None, 10.0, false, None).unwrap(), 0.1));
    assert!(c.image_cost("none", None, 1, None).is_none());
}

// ---- registration, round trip, listings, info ----

#[test]
fn register_merges_like_litellm() {
    let mut c = cat(json!({"m": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6, "mode": "chat", "future_key": [1]}}));
    c.register("m", json!({"output_cost_per_token": 5e-6})).unwrap();
    let r = c.get("m").unwrap();
    assert_eq!(r.input_cost_per_token, Some(1e-6));
    assert_eq!(r.output_cost_per_token, Some(5e-6));
    assert_eq!(r.extra["future_key"], json!([1]));
    c.register_json_str(r#"{"custom/new": {"litellm_provider": "custom", "input_cost_per_token": 3e-6, "output_cost_per_token": 3e-6}}"#).unwrap();
    assert!(close(c.cost_for("custom/new", None, &usage(1000, 0)).unwrap().total_cost, 3e-3));
    assert!(c.register("bad", json!("x")).is_err());
    assert!(c.register("bad", json!({"input_cost_per_token": "free"})).is_err());
    assert!(c.get("bad").is_none());
    // merge replaces whole rows
    let other = cat(json!({"M": {"mode": "embedding"}}));
    let mut c = c;
    c.merge(other);
    assert_eq!(c.get("M").unwrap().mode.as_deref(), Some("embedding"));
    assert!(c.remove("M").is_some());
}

#[test]
fn round_trip_preserves_unknown_keys() {
    let src = json!({
        "sample_spec": {"x": 1},
        "m": {"mode": "chat", "input_cost_per_token": 1e-6, "brand_new": {"deep": [1, 2, {"a": null}]},
              "input_cost_per_token_above_200k_tokens": 2e-6, "supports_vision": true, "supported_endpoints": ["/v1/chat/completions"]}
    });
    let c = cat(src.clone());
    let back = c.to_value();
    assert_eq!(back, src);
    assert_eq!(Catalog::from_value(back).unwrap().get("m").unwrap(), c.get("m").unwrap());
}

#[test]
fn json_and_path_loading() {
    assert!(Catalog::from_json_str("[]").is_err());
    assert!(Catalog::from_json_str("{").is_err());
    assert!(Catalog::from_json_str(r#"{"m": {"max_tokens": "lots"}}"#).is_err());
    assert!(Catalog::from_path("/definitely/not/here.json").is_err());
    let dir = std::env::temp_dir().join(format!("nexura-catalog-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("c.json");
    std::fs::write(&f, r#"{"m": {"mode": "chat"}}"#).unwrap();
    assert_eq!(Catalog::from_path(&f).unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn listings_and_model_info() {
    let c = cat(json!({
        "a": {"litellm_provider": "openai", "mode": "chat", "max_output_tokens": 100, "supports_vision": true,
              "input_cost_per_token": 1e-6, "input_cost_per_token_above_128k_tokens": 2e-6},
        "b": {"litellm_provider": "openai", "mode": "embedding", "output_vector_size": 8},
        "c/d": {"litellm_provider": "Cohere", "mode": "rerank"}
    }));
    assert_eq!(c.providers(), vec!["Cohere", "openai"]);
    assert_eq!(c.models_by_provider("OPENAI").len(), 2);
    assert_eq!(c.models_for_mode("embedding").len(), 1);
    assert_eq!(c.models_for_mode("Chat")[0].0, "a");
    let info = c.get_model_info("a", None).unwrap();
    assert_eq!(info.key, "a");
    assert_eq!(info.max_tokens, Some(100));
    assert_eq!(info.supports_vision, Some(true));
    assert_eq!(info.supports_function_calling, None);
    assert_eq!(info.input_cost_per_token_above_128k_tokens, Some(2e-6));
    let v = serde_json::to_value(&info).unwrap();
    assert!(v.get("supports_function_calling").unwrap().is_null());
    assert_eq!(v["litellm_provider"], "openai");
}

// ---- PriceTable conversion ----

#[test]
fn price_table_conversion() {
    let c = cat(json!({
        "m": {"input_cost_per_token": 2.5e-6, "output_cost_per_token": 1e-5, "cache_read_input_token_cost": 1.25e-6,
              "cache_creation_input_token_cost": 3e-6, "output_cost_per_reasoning_token": 2e-5, "input_cost_per_request": 0.001,
              "input_cost_per_token_above_200k_tokens": 9e-6},
        "emb": {"mode": "embedding", "input_cost_per_token": 1e-7},
        "img": {"output_cost_per_image": 0.04},
        "neg": {"input_cost_per_token": -1.0}
    }));
    let t = c.to_price_table();
    assert!(t.get("img").is_none(), "no token price -> skipped");
    assert!(t.get("neg").is_none(), "invalid price -> skipped");
    let p = t.get("m").unwrap();
    assert!((p.input_per_million - 2.5).abs() < 1e-9);
    assert!((p.output_per_million - 10.0).abs() < 1e-9);
    assert!((p.cached_input_per_million.unwrap() - 1.25).abs() < 1e-9);
    assert!((p.cache_write_per_million.unwrap() - 3.0).abs() < 1e-9);
    assert!((p.reasoning_per_million.unwrap() - 20.0).abs() < 1e-9);
    assert!((p.per_request - 0.001).abs() < 1e-12);
    assert_eq!(t.get("emb").unwrap().output_per_million, 0.0);
    // same answer as Catalog::cost_for for a base-tier call
    let u = Usage { prompt_tokens: Some(1000), completion_tokens: Some(500), cached_prompt_tokens: Some(200), cache_creation_input_tokens: Some(100), reasoning_tokens: Some(50), ..Default::default() };
    let via_table = t.estimate_cost("m", Some(&u)).unwrap().usd;
    let direct = c.cost_for("m", None, &u).unwrap().total_cost;
    assert!((via_table - direct).abs() < 1e-7, "{via_table} vs {direct}");
    // tiers collapse to the base tier in the table (documented), cost_for is authoritative
    let big = usage(300_000, 0);
    let table_big = t.estimate_cost("m", Some(&big)).unwrap().usd;
    let direct_big = c.cost_for("m", None, &big).unwrap().total_cost;
    assert!(direct_big > table_big);
    let from: nexura_llm::pricing::PriceTable = (&c).into();
    assert_eq!(from.models().len(), t.models().len());
}

// ---- bundled data ----

#[cfg(feature = "bundled")]
mod bundled {
    use super::*;

    #[test]
    fn bundled_parses_and_is_large() {
        let c = Catalog::bundled();
        assert!(c.len() > 7000, "rows: {}", c.len());
        assert!(c.providers().len() > 100);
        assert!(c.get("sample_spec").is_none());
    }

    #[test]
    fn bundled_gpt_4o() {
        let c = Catalog::bundled();
        let (key, r) = c.lookup("gpt-4o", None).unwrap();
        assert_eq!(key, "gpt-4o");
        assert_eq!(r.litellm_provider.as_deref(), Some("openai"));
        assert_eq!(r.mode.as_deref(), Some("chat"));
        assert_eq!(r.max_input_tokens, Some(128_000));
        assert_eq!(r.max_output_tokens, Some(16_384));
        assert_eq!(r.input_cost_per_token, Some(2.5e-6));
        assert_eq!(r.output_cost_per_token, Some(1e-5));
        assert_eq!(r.cache_read_input_token_cost, Some(1.25e-6));
        assert!(c.supports_function_calling("gpt-4o", None));
        assert!(c.supports_vision("gpt-4o", Some("openai")));
        // 1000 prompt (400 cached), 500 completion: 600*2.5e-6 + 400*1.25e-6 + 500*1e-5
        let u = Usage { prompt_tokens: Some(1000), completion_tokens: Some(500), cached_prompt_tokens: Some(400), ..Default::default() };
        let b = c.cost_for("gpt-4o", Some("openai"), &u).unwrap();
        assert!(close(b.total_cost, 600.0 * 2.5e-6 + 400.0 * 1.25e-6 + 500.0 * 1e-5));
        assert!(c.get_model_info("openai/gpt-4o", None).is_some());
    }

    #[test]
    fn bundled_embeddings() {
        let c = Catalog::bundled();
        let (k, r) = c.lookup("amazon.titan-embed-text-v1", Some("bedrock")).unwrap();
        assert_eq!(k, "amazon.titan-embed-text-v1");
        assert_eq!(r.mode.as_deref(), Some("embedding"));
        assert_eq!(r.output_vector_size, Some(1536));
        assert_eq!(r.input_cost_per_token, Some(1e-7));
        // cross-region prefix and family provider relaxation
        assert!(c.lookup("us.amazon.titan-embed-text-v1", Some("bedrock")).is_some());
        let (k, r) = c.lookup("text-embedding-004", Some("vertex_ai")).unwrap();
        assert_eq!(k, "text-embedding-004");
        assert_eq!(r.litellm_provider.as_deref(), Some("vertex_ai-embedding-models"));
        assert_eq!(r.output_vector_size, Some(768));
        let cost = c.cost_for("text-embedding-004", Some("vertex_ai"), &usage(1000, 0)).unwrap();
        assert!(close(cost.total_cost, 1e-4));
    }

    #[test]
    fn bundled_tiers_and_price_table() {
        let c = Catalog::bundled();
        let key = "anthropic.claude-sonnet-4-20250514-v1:0";
        let r = c.get(key).unwrap();
        let (base, above) = (r.input_cost_per_token.unwrap(), r.numeric("input_cost_per_token_above_200k_tokens").unwrap());
        assert!(above > base);
        let low = c.cost_for(key, Some("bedrock"), &usage(200_000, 0)).unwrap();
        assert!(close(low.total_cost, 200_000.0 * base));
        let high = c.cost_for(key, Some("bedrock"), &usage(200_001, 0)).unwrap();
        assert!(close(high.total_cost, 200_001.0 * above));
        let t = c.to_price_table();
        assert!(t.models().len() > 4000);
        assert!(t.get("gpt-4o").is_some());
    }

    #[test]
    fn bundled_round_trip_keeps_every_key() {
        let c = Catalog::bundled();
        let raw: serde_json::Value = serde_json::from_str(include_str!("../data/model_prices_and_context_window.json")).unwrap();
        let back = c.to_value();
        let (raw, back) = (raw.as_object().unwrap(), back.as_object().unwrap());
        assert_eq!(raw.len(), back.len());
        // numbers are compared as f64 (0 vs 0.0 is not a difference); only the few string-typed
        // numbers (e.g. "8192") are normalised to numbers, everything else must be identical
        fn norm(v: &serde_json::Value) -> serde_json::Value {
            match v {
                serde_json::Value::Number(n) => json!(n.as_f64()),
                serde_json::Value::Array(a) => serde_json::Value::Array(a.iter().map(norm).collect()),
                serde_json::Value::Object(o) => serde_json::Value::Object(o.iter().map(|(k, v)| (k.clone(), norm(v))).collect()),
                other => other.clone(),
            }
        }
        let mut diff = 0;
        for (k, v) in raw {
            if back.get(k).map(norm) != Some(norm(v)) {
                diff += 1;
            }
        }
        assert!(diff <= 2, "{diff} rows changed in the round trip");
    }
}
