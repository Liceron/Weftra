//! Infinity (self-hosted embedding / rerank server).
//!
//! Docs: <https://michaelfeil.eu/infinity/> (OpenAI-style `POST {base}/embeddings` and Cohere-style
//! `POST {base}/rerank`). The docs site could not be read through the fetch tool (it redirects to a
//! versioned page), so the request and response fields follow the LiteLLM reference
//! (`input`, `model`, `output_dimension`, `modality`, `encoding_format`; rerank `query`, `documents`,
//! `top_n`, `return_documents`; usage `prompt_tokens` / `total_tokens`) and should be checked against
//! the server's own `/docs` OpenAPI page.
//!
//! Infinity has no query/document switch in the request (prompts are per-model server config), so
//! [`EmbedPurpose`] does not change the body. A base URL is mandatory (`INFINITY_API_BASE`).

use async_trait::async_trait;
use nexura_core::context::ExecutionContext;
use nexura_core::error::Result;
use nexura_core::model::{EmbedPurpose, EmbeddingModel, EmbeddingResult};
use nexura_core::rerank::{RerankModel, RerankRequest, RerankResult};
use serde_json::{json, Map, Value};

use crate::common::*;

/// Provider label used in errors.
pub const PROVIDER: &str = "infinity";
/// Default texts per embeddings call.
pub const DEFAULT_EMBED_BATCH: usize = 64;

/// Provider defaults: key `INFINITY_API_KEY` (optional), base `INFINITY_API_BASE` (required).
pub const SPEC: ProviderSpec = ProviderSpec {
    name: PROVIDER,
    default_base: None,
    key_envs: &["INFINITY_API_KEY"],
    base_envs: &["INFINITY_API_BASE"],
    key: KeyPolicy::Optional,
    key_prefix_base: None,
};

/// Entry point for building an Infinity [`ApiConfig`].
pub struct InfinityConfig;

impl InfinityConfig {
    /// Config builder for `model`; set `.base_url(..)` or `INFINITY_API_BASE`.
    pub fn builder(model: impl Into<String>) -> ApiConfigBuilder {
        ApiConfig::builder(SPEC, model)
    }
}

/// Infinity embedding model.
#[derive(Debug, Clone)]
pub struct InfinityEmbeddings {
    cfg: ApiConfig,
    model_id: String,
    output_dimension: Option<usize>,
    modality: Option<String>,
    batch_size: usize,
    max_concurrency: usize,
}

impl InfinityEmbeddings {
    /// Create from a config built with [`InfinityConfig::builder`].
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self { cfg, model_id, output_dimension: None, modality: None, batch_size: DEFAULT_EMBED_BATCH, max_concurrency: DEFAULT_EMBED_CONCURRENCY }
    }

    /// Default config for `model`, base and key from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(InfinityConfig::builder(model).build()?))
    }

    /// Request `output_dimension` (Matryoshka models).
    pub fn with_output_dimension(mut self, n: usize) -> Self {
        self.output_dimension = Some(n);
        self
    }

    /// `text`, `image` or `audio`.
    pub fn with_modality(mut self, m: impl Into<String>) -> Self {
        self.modality = Some(m.into());
        self
    }

    /// Texts per request (minimum 1).
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.max(1);
        self
    }

    /// Batch requests in flight at once when a call spans several batches (minimum 1; default
    /// [`DEFAULT_EMBED_CONCURRENCY`](DEFAULT_EMBED_CONCURRENCY)). `1` sends them one
    /// after another; request count, inputs per request and output order do not depend on it.
    pub fn with_max_concurrency(mut self, n: usize) -> Self {
        self.max_concurrency = n.max(1);
        self
    }
}

#[async_trait]
impl EmbeddingModel for InfinityEmbeddings {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimensions(&self) -> Option<usize> {
        self.output_dimension
    }

    async fn embed(&self, texts: &[String], _purpose: EmbedPurpose, ctx: &ExecutionContext) -> Result<EmbeddingResult> {
        let url = join_route(self.cfg.base_url(), "embeddings");
        embed_batches(
            &self.cfg,
            &url,
            texts,
            Batching { size: self.batch_size, concurrency: self.max_concurrency },
            ctx,
            |b| {
                let mut m = Map::new();
                m.insert("model".into(), self.cfg.model().into());
                m.insert("input".into(), json!(b));
                if let Some(d) = self.output_dimension {
                    m.insert("output_dimension".into(), d.into());
                }
                if let Some(x) = &self.modality {
                    m.insert("modality".into(), x.clone().into());
                }
                Value::Object(m)
            },
            |v, n| Ok((parse_openai_data(v, n, PROVIDER)?, Tokens::from_usage(v))),
        )
        .await
    }
}

/// Infinity rerank model.
#[derive(Debug, Clone)]
pub struct InfinityRerank {
    cfg: ApiConfig,
    model_id: String,
}

impl InfinityRerank {
    /// Create from a config built with [`InfinityConfig::builder`].
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self { cfg, model_id }
    }

    /// Default config for `model`, base and key from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(InfinityConfig::builder(model).build()?))
    }
}

#[async_trait]
impl RerankModel for InfinityRerank {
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
        InfinityConfig::builder("BAAI/bge-small-en-v1.5").base_url("http://infinity:7997/").transport(m.clone().arc()).build().unwrap()
    }

    #[test]
    fn base_is_required() {
        assert!(matches!(InfinityConfig::builder("m").no_env().build(), Err(NexuraError::Config(_))));
    }

    #[tokio::test]
    async fn embed_wire_format_without_key_and_purpose_invariance() {
        let m = MockTransport::new();
        let ok = |n: usize| MockResponse::json(200, json!({"object":"list","data":(0..n).map(|i| json!({"index":i,"embedding":[1.0,2.0]})).collect::<Vec<_>>(),"usage":{"prompt_tokens":3,"total_tokens":3}}));
        m.push(ok(1)).push(ok(1));
        let e = InfinityEmbeddings::new(cfg(&m)).with_output_dimension(2).with_modality("text");
        assert_eq!(e.model_id(), "infinity:BAAI/bge-small-en-v1.5");
        assert_eq!(e.dimensions(), Some(2));
        let r = e.embed(&strings(&["a"]), EmbedPurpose::Query, &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "http://infinity:7997/embeddings");
        assert!(req.header_value("authorization").is_none());
        let expected = json!({"model":"BAAI/bge-small-en-v1.5","input":["a"],"output_dimension":2,"modality":"text"});
        assert_eq!(req.json_body().unwrap(), expected);
        assert_eq!(r.usage.unwrap().prompt_tokens, Some(3));
        e.embed(&strings(&["a"]), EmbedPurpose::Document, &ctx()).await.unwrap();
        assert_eq!(body(&m), expected);
    }

    #[tokio::test]
    async fn key_sent_as_bearer_batches_and_errors() {
        let m = MockTransport::new();
        let one = |v: f64| MockResponse::json(200, json!({"data":[{"index":0,"embedding":[v]}]}));
        m.push(one(1.0)).push(one(2.0)).push(MockResponse::json(500, json!({"detail":"oom"})));
        let c = InfinityConfig::builder("m").base_url("http://i/embeddings").api_key("ik").transport(m.clone().arc()).build().unwrap();
        let e = InfinityEmbeddings::new(c).with_batch_size(1);
        let r = e.embed(&strings(&["a", "b"]), EmbedPurpose::Document, &ctx()).await.unwrap();
        assert_eq!(r.vectors, vec![vec![1.0], vec![2.0]]);
        assert!(r.usage.is_none());
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "http://i/embeddings");
        assert_eq!(req.header_value("authorization"), Some("Bearer ik"));
        assert!(matches!(e.embed(&strings(&["a"]), EmbedPurpose::Document, &ctx()).await, Err(NexuraError::ProviderServer { .. })));
    }

    #[tokio::test]
    async fn rerank_wire_and_normalization() {
        let m = MockTransport::new();
        m.push(MockResponse::json(
            200,
            json!({"id":"r","results":[{"index":0,"relevance_score":0.2,"document":"a"},{"index":2,"relevance_score":0.7,"document":"c"},{"index":1,"relevance_score":0.4,"document":"b"}],
                   "usage":{"prompt_tokens":10,"total_tokens":10}}),
        ));
        let r = InfinityRerank::new(cfg(&m));
        let out = r.rerank(RerankRequest::new("q", strings(&["a", "b", "c"])).with_top_n(2).with_return_documents(true), &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "http://infinity:7997/rerank");
        assert_eq!(req.json_body().unwrap(), json!({"model":"BAAI/bge-small-en-v1.5","query":"q","documents":["a","b","c"],"top_n":2}));
        assert_eq!(out.results.iter().map(|h| h.index).collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!(out.results[0].document.as_deref(), Some("c"));
        assert_eq!(out.usage.unwrap().total_tokens, Some(10));
        m.push(MockResponse::text(404, "not found"));
        assert!(matches!(r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await, Err(NexuraError::ProviderClient { status: 404, .. })));
    }
}
