//! DeepInfra rerank (rerank only; DeepInfra embeddings are OpenAI-compatible and handled elsewhere).
//!
//! Docs: <https://deepinfra.com/Qwen/Qwen3-Reranker-4B/api> (`POST
//! https://api.deepinfra.com/v1/inference/{model}`, body `queries` and `documents` arrays of equal
//! length, response `scores` (one per document, in input order) and `input_tokens`). DeepInfra has no
//! server-side `top_n`, so it is applied client-side. A chat-style base ending in `/openai` is
//! rewritten to the inference base.

use async_trait::async_trait;
use nexura_core::context::ExecutionContext;
use nexura_core::error::Result;
use nexura_core::rerank::{RerankHit, RerankModel, RerankRequest, RerankResult};
use serde_json::{json, Value};

use crate::common::*;

/// Provider label used in errors.
pub const PROVIDER: &str = "deepinfra";
/// Hosted API base.
pub const DEFAULT_BASE_URL: &str = "https://api.deepinfra.com/v1";

/// Provider defaults: key `DEEPINFRA_API_KEY`, base `DEEPINFRA_API_BASE`.
pub const SPEC: ProviderSpec = ProviderSpec {
    name: PROVIDER,
    default_base: Some(DEFAULT_BASE_URL),
    key_envs: &["DEEPINFRA_API_KEY"],
    base_envs: &["DEEPINFRA_API_BASE"],
    key: KeyPolicy::OnDefaultBase,
    key_prefix_base: None,
};

/// Entry point for building a DeepInfra [`ApiConfig`].
pub struct DeepInfraConfig;

impl DeepInfraConfig {
    /// Config builder for `model` (e.g. `Qwen/Qwen3-Reranker-4B`).
    pub fn builder(model: impl Into<String>) -> ApiConfigBuilder {
        ApiConfig::builder(SPEC, model)
    }
}

/// DeepInfra rerank model.
#[derive(Debug, Clone)]
pub struct DeepInfraRerank {
    cfg: ApiConfig,
    model_id: String,
    instruction: Option<String>,
}

impl DeepInfraRerank {
    /// Create from a config built with [`DeepInfraConfig::builder`].
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self { cfg, model_id, instruction: None }
    }

    /// Default config for `model`, key from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(DeepInfraConfig::builder(model).build()?))
    }

    /// Task `instruction` for instruction-following rerankers (reference-derived field).
    pub fn with_instruction(mut self, s: impl Into<String>) -> Self {
        self.instruction = Some(s.into());
        self
    }

    fn url(&self) -> String {
        let base = self.cfg.base_url().trim_end_matches('/');
        let base = base.strip_suffix("/openai").unwrap_or(base);
        format!("{base}/inference/{}", self.cfg.model())
    }
}

#[async_trait]
impl RerankModel for DeepInfraRerank {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    async fn rerank(&self, request: RerankRequest, ctx: &ExecutionContext) -> Result<RerankResult> {
        let url = self.url();
        rerank_batches(PROVIDER, self.cfg.model(), &request, usize::MAX, |docs, _top_n| {
            let mut b = json!({"queries": vec![request.query.clone(); docs.len()], "documents": docs});
            if let Some(i) = &self.instruction {
                b["instruction"] = i.clone().into();
            }
            let (cfg, url) = (&self.cfg, url.clone());
            async move {
                let v = cfg.post_json(&url, &b, ctx).await?;
                let scores = v.get("scores").and_then(Value::as_array).ok_or_else(|| cfg.bad_response("response has no `scores` array"))?;
                let mut hits = Vec::with_capacity(scores.len());
                for (index, s) in scores.iter().enumerate() {
                    let score = s.as_f64().ok_or_else(|| cfg.bad_response("non-numeric score"))?;
                    hits.push(RerankHit { index, relevance_score: score as f32, document: None });
                }
                let tokens = v.get("input_tokens").and_then(Value::as_u64).map(Tokens::both);
                Ok(RerankPage { hits, tokens })
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::test_util::*;
    use nexura_core::error::NexuraError;
    use nexura_core::http::{MockResponse, MockTransport};

    fn cfg(m: &MockTransport) -> ApiConfig {
        DeepInfraConfig::builder("Qwen/Qwen3-Reranker-4B").api_key("di-secret").transport(m.clone().arc()).build().unwrap()
    }

    #[tokio::test]
    async fn rerank_wire_scores_by_position_and_top_n() {
        let m = MockTransport::new();
        m.push(MockResponse::json(200, json!({"scores":[0.1,0.9,0.5],"input_tokens":42,"request_id":"r","inference_status":{"status":"succeeded"}})));
        let r = DeepInfraRerank::new(cfg(&m)).with_instruction("judge");
        let out = r.rerank(RerankRequest::new("q", strings(&["a", "b", "c"])).with_top_n(2).with_return_documents(true), &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "https://api.deepinfra.com/v1/inference/Qwen/Qwen3-Reranker-4B");
        assert_eq!(req.header_value("authorization"), Some("Bearer di-secret"));
        assert_eq!(req.json_body().unwrap(), json!({"queries":["q","q","q"],"documents":["a","b","c"],"instruction":"judge"}));
        assert_eq!(out.results.iter().map(|h| h.index).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(out.results[0].document.as_deref(), Some("b"));
        assert_eq!(out.usage.unwrap().total_tokens, Some(42));
    }

    #[tokio::test]
    async fn openai_base_is_rewritten_and_errors_mapped() {
        let m = MockTransport::new();
        m.push(MockResponse::json(200, json!({"scores":[0.2]})));
        m.push(MockResponse::json(401, json!({"detail":"bad di-secret"})));
        m.push(MockResponse::json(200, json!({"scores":[0.2,0.3]})));
        let c = DeepInfraConfig::builder("m/x").api_key("di-secret").base_url("https://api.deepinfra.com/v1/openai").transport(m.clone().arc()).build().unwrap();
        let r = DeepInfraRerank::new(c);
        let out = r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await.unwrap();
        assert_eq!(m.last_request().unwrap().url, "https://api.deepinfra.com/v1/inference/m/x");
        assert!(out.usage.is_none());
        let err = r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await.unwrap_err();
        assert!(matches!(err, NexuraError::ProviderAuth { .. }));
        assert!(!err.to_string().contains("di-secret"));
        // more scores than documents -> index out of range
        assert!(matches!(r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await, Err(NexuraError::ProviderResponse { .. })));
    }
}
