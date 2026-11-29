//! Voyage AI embeddings and rerank.
//!
//! Docs: embeddings <https://docs.voyageai.com/reference/embeddings-api> (`POST /v1/embeddings`, up
//! to 1000 inputs per call, `input_type` null/query/document, `output_dimension`, `truncation`,
//! `output_dtype` default `float`, usage `total_tokens`); rerank
//! <https://docs.voyageai.com/reference/reranker-api> (`POST /v1/rerank`, up to 1000 documents,
//! `top_k`, `truncation`, results under `data`). Keys starting with `al-` are MongoDB Atlas keys and
//! use `https://ai.mongodb.com/v1` (taken from the LiteLLM reference, not the Voyage docs).
//!
//! Only `output_dtype = float` is supported: quantized dtypes (`int8`, `binary`, ...) and base64
//! encoding change the response shape and are deliberately not exposed.

use async_trait::async_trait;
use nexura_core::context::ExecutionContext;
use nexura_core::error::Result;
use nexura_core::model::{EmbedPurpose, EmbeddingModel, EmbeddingResult};
use nexura_core::rerank::{RerankModel, RerankRequest, RerankResult};
use serde_json::{json, Map, Value};

use crate::common::*;

/// Provider label used in errors.
pub const PROVIDER: &str = "voyage";
/// Hosted API base.
pub const DEFAULT_BASE_URL: &str = "https://api.voyageai.com/v1";
/// Base used for MongoDB Atlas (`al-`) keys.
pub const ATLAS_BASE_URL: &str = "https://ai.mongodb.com/v1";
/// Maximum inputs per embeddings call.
pub const MAX_EMBED_BATCH: usize = 1000;
/// Maximum documents per rerank call.
pub const MAX_RERANK_DOCS: usize = 1000;
/// Default texts per embeddings call (token limits per call are 120K-1M, so stay well below 1000).
pub const DEFAULT_EMBED_BATCH: usize = 128;

/// Provider defaults: env `VOYAGE_API_KEY` (`VOYAGE_AI_API_KEY`, `VOYAGE_AI_TOKEN`), base `VOYAGE_API_BASE`.
pub const SPEC: ProviderSpec = ProviderSpec {
    name: PROVIDER,
    default_base: Some(DEFAULT_BASE_URL),
    key_envs: &["VOYAGE_API_KEY", "VOYAGE_AI_API_KEY", "VOYAGE_AI_TOKEN"],
    base_envs: &["VOYAGE_API_BASE"],
    key: KeyPolicy::OnDefaultBase,
    key_prefix_base: Some(("al-", ATLAS_BASE_URL)),
};

/// Entry point for building a Voyage [`ApiConfig`].
pub struct VoyageConfig;

impl VoyageConfig {
    /// Config builder for `model` (e.g. `voyage-3.5`, `rerank-2`).
    pub fn builder(model: impl Into<String>) -> ApiConfigBuilder {
        ApiConfig::builder(SPEC, model)
    }
}

/// Voyage embedding model.
#[derive(Debug, Clone)]
pub struct VoyageEmbeddings {
    cfg: ApiConfig,
    model_id: String,
    output_dimension: Option<usize>,
    truncation: Option<bool>,
    batch_size: usize,
    max_concurrency: usize,
}

impl VoyageEmbeddings {
    /// Create from a config built with [`VoyageConfig::builder`].
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self { cfg, model_id, output_dimension: None, truncation: None, batch_size: DEFAULT_EMBED_BATCH, max_concurrency: DEFAULT_EMBED_CONCURRENCY }
    }

    /// Default config for `model`, key from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(VoyageConfig::builder(model).build()?))
    }

    /// Request `output_dimension` (2048, 1024, 512 or 256 on supporting models).
    pub fn with_output_dimension(mut self, n: usize) -> Self {
        self.output_dimension = Some(n);
        self
    }

    /// `true` (API default) truncates over-long inputs, `false` makes them an error.
    pub fn with_truncation(mut self, yes: bool) -> Self {
        self.truncation = Some(yes);
        self
    }

    /// Texts per request, clamped to `1..=1000`.
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.clamp(1, MAX_EMBED_BATCH);
        self
    }

    /// Batch requests in flight at once when a call spans several batches (minimum 1; default
    /// [`DEFAULT_EMBED_CONCURRENCY`](DEFAULT_EMBED_CONCURRENCY)). `1` sends them one
    /// after another; request count, inputs per request and output order do not depend on it.
    pub fn with_max_concurrency(mut self, n: usize) -> Self {
        self.max_concurrency = n.max(1);
        self
    }

    fn body(&self, texts: &[String], purpose: EmbedPurpose) -> Value {
        let mut b = Map::new();
        b.insert("input".into(), json!(texts));
        b.insert("model".into(), self.cfg.model().into());
        let it = match purpose {
            EmbedPurpose::Query => "query",
            EmbedPurpose::Document => "document",
        };
        b.insert("input_type".into(), it.into());
        if let Some(d) = self.output_dimension {
            b.insert("output_dimension".into(), d.into());
        }
        if let Some(t) = self.truncation {
            b.insert("truncation".into(), t.into());
        }
        Value::Object(b)
    }
}

#[async_trait]
impl EmbeddingModel for VoyageEmbeddings {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimensions(&self) -> Option<usize> {
        self.output_dimension
    }

    async fn embed(&self, texts: &[String], purpose: EmbedPurpose, ctx: &ExecutionContext) -> Result<EmbeddingResult> {
        let url = join_route(self.cfg.base_url(), "embeddings");
        embed_batches(
            &self.cfg,
            &url,
            texts,
            Batching { size: self.batch_size, concurrency: self.max_concurrency },
            ctx,
            |b| self.body(b, purpose),
            |v, n| {
                let vectors = parse_openai_data(v, n, PROVIDER)?;
                let tokens = v.pointer("/usage/total_tokens").and_then(Value::as_u64).map(Tokens::both);
                Ok((vectors, tokens))
            },
        )
        .await
    }
}

/// Voyage rerank model.
#[derive(Debug, Clone)]
pub struct VoyageRerank {
    cfg: ApiConfig,
    model_id: String,
    truncation: Option<bool>,
}

impl VoyageRerank {
    /// Create from a config built with [`VoyageConfig::builder`] (`model` e.g. `rerank-2`, `rerank-2.5`).
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self { cfg, model_id, truncation: None }
    }

    /// Default config for `model`, key from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(VoyageConfig::builder(model).build()?))
    }

    /// `true` (API default) truncates over-long inputs, `false` makes them an error.
    pub fn with_truncation(mut self, yes: bool) -> Self {
        self.truncation = Some(yes);
        self
    }
}

#[async_trait]
impl RerankModel for VoyageRerank {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    async fn rerank(&self, request: RerankRequest, ctx: &ExecutionContext) -> Result<RerankResult> {
        let url = join_route(self.cfg.base_url(), "rerank");
        rerank_batches(PROVIDER, self.cfg.model(), &request, MAX_RERANK_DOCS, |docs, top_n| {
            let mut b = Map::new();
            b.insert("model".into(), self.cfg.model().into());
            b.insert("query".into(), request.query.clone().into());
            b.insert("documents".into(), json!(docs));
            if let Some(n) = top_n {
                b.insert("top_k".into(), n.into());
            }
            if let Some(t) = self.truncation {
                b.insert("truncation".into(), t.into());
            }
            let (cfg, url) = (&self.cfg, url.clone());
            async move {
                let v = cfg.post_json(&url, &Value::Object(b), ctx).await?;
                let items = v.get("data").and_then(Value::as_array).ok_or_else(|| cfg.bad_response("response has no `data` array"))?;
                Ok(RerankPage {
                    hits: parse_rank_items(items, "index", "relevance_score", PROVIDER)?,
                    tokens: v.pointer("/usage/total_tokens").and_then(Value::as_u64).map(Tokens::both),
                })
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

    fn cfg(m: &MockTransport, model: &str) -> ApiConfig {
        VoyageConfig::builder(model).api_key("vk-secret").transport(m.clone().arc()).build().unwrap()
    }

    fn emb_resp(n: usize, tokens: Option<u64>) -> MockResponse {
        let data: Vec<Value> = (0..n).map(|i| json!({"object":"embedding","index":i,"embedding":[i as f64, 1.0]})).collect();
        let mut v = json!({"object":"list","data":data,"model":"voyage-3.5"});
        if let Some(t) = tokens {
            v["usage"] = json!({"total_tokens": t});
        }
        MockResponse::json(200, v)
    }

    #[tokio::test]
    async fn embed_query_and_document_wire_format() {
        let m = MockTransport::new();
        m.push(emb_resp(2, Some(9))).push(emb_resp(1, None));
        let e = VoyageEmbeddings::new(cfg(&m, "voyage-3.5")).with_output_dimension(512).with_truncation(false);
        assert_eq!(e.model_id(), "voyage:voyage-3.5");
        assert_eq!(e.dimensions(), Some(512));
        let r = e.embed(&strings(&["a", "b"]), EmbedPurpose::Document, &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "https://api.voyageai.com/v1/embeddings");
        assert_eq!(req.header_value("authorization"), Some("Bearer vk-secret"));
        assert_eq!(req.header_value("content-type"), Some("application/json"));
        assert_eq!(
            req.json_body().unwrap(),
            json!({"input":["a","b"],"model":"voyage-3.5","input_type":"document","output_dimension":512,"truncation":false})
        );
        assert_eq!(r.vectors, vec![vec![0.0, 1.0], vec![1.0, 1.0]]);
        assert_eq!(r.usage.as_ref().unwrap().total_tokens, Some(9));
        assert_eq!(r.model.as_deref(), Some("voyage-3.5"));

        let q = e.embed_query("hi", &ctx()).await.unwrap();
        assert_eq!(q, vec![0.0, 1.0]);
        assert_eq!(body(&m)["input_type"], "query");
    }

    #[tokio::test]
    async fn no_usage_when_not_reported_and_minimal_body() {
        let m = MockTransport::new();
        m.push(emb_resp(1, None));
        let e = VoyageEmbeddings::new(cfg(&m, "voyage-3.5"));
        let r = e.embed(&strings(&["a"]), EmbedPurpose::Query, &ctx()).await.unwrap();
        assert!(r.usage.is_none());
        assert_eq!(body(&m), json!({"input":["a"],"model":"voyage-3.5","input_type":"query"}));
        assert_eq!(e.dimensions(), None);
    }

    #[tokio::test]
    async fn batches_keep_order_and_sum_usage() {
        let m = MockTransport::new();
        m.push(emb_resp(2, Some(4))).push(emb_resp(2, Some(5))).push(emb_resp(1, Some(1)));
        let e = VoyageEmbeddings::new(cfg(&m, "voyage-3.5")).with_batch_size(2);
        let texts = strings(&["a", "b", "c", "d", "e"]);
        let r = e.embed(&texts, EmbedPurpose::Document, &ctx()).await.unwrap();
        let reqs = m.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[1].json_body().unwrap()["input"], json!(["c", "d"]));
        assert_eq!(reqs[2].json_body().unwrap()["input"], json!(["e"]));
        assert_eq!(r.vectors.len(), 5);
        assert_eq!(r.usage.unwrap().total_tokens, Some(10));
        assert_eq!(VoyageEmbeddings::new(cfg(&m, "x")).with_batch_size(99_999).batch_size, 1000);
        assert!(e.embed(&[], EmbedPurpose::Document, &ctx()).await.unwrap().vectors.is_empty());
        assert_eq!(m.requests().len(), 3);
    }

    #[tokio::test]
    async fn errors_are_mapped_and_redacted() {
        let m = MockTransport::new();
        m.push(MockResponse::json(401, json!({"detail":"Provided API key is invalid: vk-secret"})));
        m.push(MockResponse::json(429, json!({"detail":"rate limit"})).with_header("retry-after", "4"));
        m.push(emb_resp(1, None));
        let e = VoyageEmbeddings::new(cfg(&m, "voyage-3.5"));
        let t = strings(&["a"]);
        let err = e.embed(&t, EmbedPurpose::Document, &ctx()).await.unwrap_err();
        assert!(matches!(err, NexuraError::ProviderAuth { .. }));
        assert!(!err.to_string().contains("vk-secret"));
        let err = e.embed(&t, EmbedPurpose::Document, &ctx()).await.unwrap_err();
        assert!(matches!(err, NexuraError::ProviderRateLimited { .. }));
        assert_eq!(err.retry_after(), Some(std::time::Duration::from_secs(4)));
        // wrong count
        assert!(matches!(e.embed(&strings(&["a", "b"]), EmbedPurpose::Document, &ctx()).await, Err(NexuraError::ProviderResponse { .. })));
    }

    #[tokio::test]
    async fn atlas_key_uses_mongodb_host() {
        let m = MockTransport::new();
        m.push(emb_resp(1, None));
        let c = VoyageConfig::builder("voyage-3.5").api_key("al-abc").transport(m.clone().arc()).build().unwrap();
        VoyageEmbeddings::new(c).embed(&strings(&["a"]), EmbedPurpose::Document, &ctx()).await.unwrap();
        assert_eq!(m.last_request().unwrap().url, "https://ai.mongodb.com/v1/embeddings");
    }

    #[tokio::test]
    async fn rerank_wire_format_top_n_and_normalization() {
        let m = MockTransport::new();
        m.push(MockResponse::json(
            200,
            json!({"object":"list","data":[{"index":0,"relevance_score":0.1},{"index":2,"relevance_score":0.9},{"index":1,"relevance_score":0.5}],
                   "model":"rerank-2","usage":{"total_tokens":12}}),
        ));
        let r = VoyageRerank::new(cfg(&m, "rerank-2")).with_truncation(true);
        let req = RerankRequest::new("q", strings(&["a", "b", "c"])).with_top_n(2).with_return_documents(true);
        let out = r.rerank(req, &ctx()).await.unwrap();
        let hr = m.last_request().unwrap();
        assert_eq!(hr.url, "https://api.voyageai.com/v1/rerank");
        assert_eq!(hr.header_value("authorization"), Some("Bearer vk-secret"));
        assert_eq!(hr.json_body().unwrap(), json!({"model":"rerank-2","query":"q","documents":["a","b","c"],"top_k":2,"truncation":true}));
        let idx: Vec<usize> = out.results.iter().map(|h| h.index).collect();
        assert_eq!(idx, vec![2, 1]);
        assert_eq!(out.results[0].document.as_deref(), Some("c"));
        assert_eq!(out.usage.unwrap().total_tokens, Some(12));
        assert_eq!(r.model_id(), "voyage:rerank-2");
    }

    #[tokio::test]
    async fn rerank_edge_cases() {
        let m = MockTransport::new();
        let r = VoyageRerank::new(cfg(&m, "rerank-2"));
        assert!(r.rerank(RerankRequest::new(" ", strings(&["a"])), &ctx()).await.is_err());
        assert!(r.rerank(RerankRequest::new("q", vec![]), &ctx()).await.unwrap().results.is_empty());
        assert!(m.requests().is_empty());
        m.push(MockResponse::json(200, json!({"data":[{"index":7,"relevance_score":0.5}]})));
        assert!(matches!(r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await, Err(NexuraError::ProviderResponse { .. })));
        m.push(MockResponse::json(200, json!({"results":[]})));
        assert!(r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await.is_err());
        m.push(MockResponse::json(500, json!({"detail":"boom"})));
        assert!(matches!(r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await, Err(NexuraError::ProviderServer { .. })));
    }

    #[tokio::test]
    async fn rerank_splits_over_limit_batches() {
        let m = MockTransport::new();
        let hits = |n: usize, hi: usize| MockResponse::json(200, json!({"data": (0..n).map(|i| json!({"index": i, "relevance_score": if i == hi {0.9} else {0.1}})).collect::<Vec<_>>()}));
        m.push(hits(1000, 3)).push(hits(2, 1));
        let docs: Vec<String> = (0..1002).map(|i| format!("d{i}")).collect();
        let out = VoyageRerank::new(cfg(&m, "rerank-2")).rerank(RerankRequest::new("q", docs).with_top_n(2), &ctx()).await.unwrap();
        assert_eq!(m.requests().len(), 2);
        let idx: Vec<usize> = out.results.iter().map(|h| h.index).collect();
        assert_eq!(idx, vec![3, 1001]);
        assert!(out.usage.is_none());
    }
}
