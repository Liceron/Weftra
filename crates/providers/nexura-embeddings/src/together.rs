//! Together AI rerank (rerank only; Together embeddings are OpenAI-compatible and handled by the
//! OpenAI-compatible provider presets).
//!
//! Docs: <https://docs.together.ai/reference/rerank-1> (`POST https://api.together.ai/v1/rerank`,
//! body `model`, `query`, `documents`, `top_n`, `return_documents`, `rank_fields`; response
//! `results[].{index, relevance_score, document}` and optional `usage`). The docs note rerank models
//! are served on dedicated endpoints only, not serverless.

use async_trait::async_trait;
use nexura_core::context::ExecutionContext;
use nexura_core::error::Result;
use nexura_core::rerank::{RerankModel, RerankRequest, RerankResult};
use serde_json::{json, Map, Value};

use crate::common::*;

/// Provider label used in errors.
pub const PROVIDER: &str = "together_ai";
/// Hosted API base.
pub const DEFAULT_BASE_URL: &str = "https://api.together.ai/v1";

/// Provider defaults: key `TOGETHER_API_KEY` (`TOGETHERAI_API_KEY`, `TOGETHER_AI_API_KEY`,
/// `TOGETHER_AI_TOKEN`), base `TOGETHER_AI_API_BASE`.
pub const SPEC: ProviderSpec = ProviderSpec {
    name: PROVIDER,
    default_base: Some(DEFAULT_BASE_URL),
    key_envs: &["TOGETHER_API_KEY", "TOGETHERAI_API_KEY", "TOGETHER_AI_API_KEY", "TOGETHER_AI_TOKEN"],
    base_envs: &["TOGETHER_AI_API_BASE"],
    key: KeyPolicy::OnDefaultBase,
    key_prefix_base: None,
};

/// Entry point for building a Together [`ApiConfig`].
pub struct TogetherConfig;

impl TogetherConfig {
    /// Config builder for `model` (e.g. `Salesforce/Llama-Rank-V1`).
    pub fn builder(model: impl Into<String>) -> ApiConfigBuilder {
        ApiConfig::builder(SPEC, model)
    }
}

/// Together rerank model.
#[derive(Debug, Clone)]
pub struct TogetherRerank {
    cfg: ApiConfig,
    model_id: String,
}

impl TogetherRerank {
    /// Create from a config built with [`TogetherConfig::builder`].
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self { cfg, model_id }
    }

    /// Default config for `model`, key from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(TogetherConfig::builder(model).build()?))
    }
}

#[async_trait]
impl RerankModel for TogetherRerank {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    async fn rerank(&self, request: RerankRequest, ctx: &ExecutionContext) -> Result<RerankResult> {
        let url = join_route(self.cfg.base_url(), "rerank");
        rerank_batches(PROVIDER, self.cfg.model(), &request, usize::MAX, |docs, top_n| {
            let mut b = Map::new();
            b.insert("model".into(), self.cfg.model().into());
            b.insert("query".into(), request.query.clone().into());
            b.insert("documents".into(), json!(docs));
            if let Some(n) = top_n {
                b.insert("top_n".into(), n.into());
            }
            let (cfg, url) = (&self.cfg, url.clone());
            async move {
                let v = cfg.post_json(&url, &Value::Object(b), ctx).await?;
                let items = v.get("results").and_then(Value::as_array).ok_or_else(|| cfg.bad_response("response has no `results` array"))?;
                Ok(RerankPage { hits: parse_rank_items(items, "index", "relevance_score", PROVIDER)?, tokens: Tokens::from_usage(&v) })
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
        TogetherConfig::builder("Salesforce/Llama-Rank-V1").api_key("tg-secret").transport(m.clone().arc()).build().unwrap()
    }

    #[tokio::test]
    async fn rerank_wire_and_results() {
        let m = MockTransport::new();
        m.push(MockResponse::json(
            200,
            json!({"object":"rerank","id":"1","model":"x","results":[{"index":0,"relevance_score":0.3,"document":{"text":"a"}},{"index":1,"relevance_score":0.9,"document":{"text":"b"}}],
                   "usage":{"prompt_tokens":7,"completion_tokens":0,"total_tokens":7}}),
        ));
        let r = TogetherRerank::new(cfg(&m));
        let out = r.rerank(RerankRequest::new("q", strings(&["a", "b"])).with_top_n(1).with_return_documents(true), &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "https://api.together.ai/v1/rerank");
        assert_eq!(req.header_value("authorization"), Some("Bearer tg-secret"));
        assert_eq!(req.json_body().unwrap(), json!({"model":"Salesforce/Llama-Rank-V1","query":"q","documents":["a","b"],"top_n":1}));
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].index, 1);
        assert_eq!(out.results[0].document.as_deref(), Some("b"));
        let u = out.usage.unwrap();
        assert_eq!((u.prompt_tokens, u.total_tokens), (Some(7), Some(7)));
        assert_eq!(r.model_id(), "together_ai:Salesforce/Llama-Rank-V1");
    }

    #[tokio::test]
    async fn rerank_errors() {
        let m = MockTransport::new();
        m.push(MockResponse::json(401, json!({"error":{"message":"bad key tg-secret","type":"auth"}})));
        m.push(MockResponse::json(200, json!({"results":[{"index":0}]})));
        m.push(MockResponse::json(503, json!({"error":{"message":"overloaded"}})));
        let r = TogetherRerank::new(cfg(&m));
        let req = || RerankRequest::new("q", strings(&["a"]));
        let err = r.rerank(req(), &ctx()).await.unwrap_err();
        assert!(matches!(err, NexuraError::ProviderAuth { .. }));
        assert!(!err.to_string().contains("tg-secret"));
        assert!(matches!(r.rerank(req(), &ctx()).await, Err(NexuraError::ProviderResponse { .. })));
        assert!(matches!(r.rerank(req(), &ctx()).await, Err(NexuraError::ProviderServer { .. })));
    }
}
