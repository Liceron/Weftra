//! NVIDIA NIM embeddings and rerank.
//!
//! Embeddings: <https://docs.api.nvidia.com/nim/reference/nvidia-llama-3_2-nv-embedqa-1b-v2-infer>
//! (`POST https://integrate.api.nvidia.com/v1/embeddings`; `input_type` `query`/`passage` is needed by
//! asymmetric retrieval models and a wrong value costs accuracy; `truncate` `NONE`/`START`/`END`,
//! default `NONE`; `encoding_format` float/base64; response is OpenAI-shaped with `usage`).
//! Purpose mapping: Query -> `query`, Document -> `passage`. Models that reject `input_type` (some
//! symmetric models) need [`NimEmbeddings::without_input_type`]. Whether `dimensions` is accepted is
//! model-specific and not stated on the page; it is only sent when configured.
//!
//! Rerank: <https://docs.api.nvidia.com/nim/reference/nvidia-llama-3_2-nv-rerankqa-1b-v2-infer>
//! (`POST https://ai.api.nvidia.com/v1/retrieval/{model}/reranking`, body `model`, `query: {text}`,
//! `passages: [{text}]` (1..=512), `truncate` `END`/`NONE`; `top_k` is NOT supported; response
//! `rankings: [{index, logit}]`, higher logit is better). Self-hosted NIM containers expose the same
//! shape at `POST {base}/v1/ranking` (taken from the LiteLLM reference). `top_n` is therefore always
//! applied client-side. Scores are raw logits and can be negative.

use async_trait::async_trait;
use nexura_core::context::ExecutionContext;
use nexura_core::error::Result;
use nexura_core::model::{EmbedPurpose, EmbeddingModel, EmbeddingResult};
use nexura_core::rerank::{RerankModel, RerankRequest, RerankResult};
use serde_json::{json, Map, Value};

use crate::common::*;

/// Provider label used in errors.
pub const PROVIDER: &str = "nvidia_nim";
/// Hosted embeddings base.
pub const EMBED_BASE_URL: &str = "https://integrate.api.nvidia.com/v1";
/// Hosted rerank base (a different host from chat/embeddings).
pub const RERANK_BASE_URL: &str = "https://ai.api.nvidia.com";
/// Passages per rerank call (API limit).
pub const MAX_RERANK_PASSAGES: usize = 512;
/// Default texts per embeddings call (no limit is documented; keep requests modest).
pub const DEFAULT_EMBED_BATCH: usize = 50;

/// Embedding defaults: key `NVIDIA_NIM_API_KEY` (then `NVIDIA_API_KEY`, as the chat preset), base `NVIDIA_NIM_API_BASE`.
pub const EMBED_SPEC: ProviderSpec = ProviderSpec {
    name: PROVIDER,
    default_base: Some(EMBED_BASE_URL),
    key_envs: &["NVIDIA_NIM_API_KEY", "NVIDIA_API_KEY"],
    base_envs: &["NVIDIA_NIM_API_BASE"],
    key: KeyPolicy::OnDefaultBase,
    key_prefix_base: None,
};

/// Rerank defaults: key `NVIDIA_NIM_API_KEY`, base `NVIDIA_NIM_API_BASE`.
pub const RERANK_SPEC: ProviderSpec = ProviderSpec { default_base: Some(RERANK_BASE_URL), ..EMBED_SPEC };

/// Entry point for building NIM [`ApiConfig`]s.
pub struct NimConfig;

impl NimConfig {
    /// Config builder for an embedding model (e.g. `nvidia/llama-3.2-nv-embedqa-1b-v2`).
    pub fn embedding_builder(model: impl Into<String>) -> ApiConfigBuilder {
        ApiConfig::builder(EMBED_SPEC, model)
    }

    /// Config builder for a rerank model (e.g. `nvidia/llama-3.2-nv-rerankqa-1b-v2`).
    pub fn rerank_builder(model: impl Into<String>) -> ApiConfigBuilder {
        ApiConfig::builder(RERANK_SPEC, model)
    }
}

/// NIM embedding model.
#[derive(Debug, Clone)]
pub struct NimEmbeddings {
    cfg: ApiConfig,
    model_id: String,
    send_input_type: bool,
    truncate: Option<String>,
    dimensions: Option<usize>,
    batch_size: usize,
    max_concurrency: usize,
}

impl NimEmbeddings {
    /// Create from a config built with [`NimConfig::embedding_builder`].
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self { cfg, model_id, send_input_type: true, truncate: None, dimensions: None, batch_size: DEFAULT_EMBED_BATCH, max_concurrency: DEFAULT_EMBED_CONCURRENCY }
    }

    /// Default config for `model`, key from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(NimConfig::embedding_builder(model).build()?))
    }

    /// Do not send `input_type` (models that do not accept it).
    pub fn without_input_type(mut self) -> Self {
        self.send_input_type = false;
        self
    }

    /// `NONE`, `START` or `END`.
    pub fn with_truncate(mut self, t: impl Into<String>) -> Self {
        self.truncate = Some(t.into());
        self
    }

    /// Request `dimensions` (only for models that support it).
    pub fn with_dimensions(mut self, n: usize) -> Self {
        self.dimensions = Some(n);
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

    fn body(&self, texts: &[String], purpose: EmbedPurpose) -> Value {
        let mut b = Map::new();
        b.insert("model".into(), self.cfg.model().into());
        b.insert("input".into(), json!(texts));
        if self.send_input_type {
            let it = match purpose {
                EmbedPurpose::Query => "query",
                EmbedPurpose::Document => "passage",
            };
            b.insert("input_type".into(), it.into());
        }
        if let Some(t) = &self.truncate {
            b.insert("truncate".into(), t.clone().into());
        }
        if let Some(d) = self.dimensions {
            b.insert("dimensions".into(), d.into());
        }
        Value::Object(b)
    }
}

#[async_trait]
impl EmbeddingModel for NimEmbeddings {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimensions(&self) -> Option<usize> {
        self.dimensions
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
            |v, n| Ok((parse_openai_data(v, n, PROVIDER)?, Tokens::from_usage(v))),
        )
        .await
    }
}

/// Which NIM rerank URL shape to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NimRerankRoute {
    /// `{base}/v1/retrieval/{model}/reranking` (hosted API catalog).
    Retrieval,
    /// `{base}/v1/ranking` (self-hosted NIM containers).
    Ranking,
}

/// NIM rerank model.
#[derive(Debug, Clone)]
pub struct NimRerank {
    cfg: ApiConfig,
    model_id: String,
    route: Option<NimRerankRoute>,
    truncate: Option<String>,
}

impl NimRerank {
    /// Create from a config built with [`NimConfig::rerank_builder`]. The route defaults to
    /// [`NimRerankRoute::Retrieval`] on the hosted base and [`NimRerankRoute::Ranking`] on any other base.
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self { cfg, model_id, route: None, truncate: None }
    }

    /// Default config for `model`, key from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(NimConfig::rerank_builder(model).build()?))
    }

    /// Force a URL shape.
    pub fn with_route(mut self, route: NimRerankRoute) -> Self {
        self.route = Some(route);
        self
    }

    /// `END` or `NONE` (API default `NONE`; `END` avoids errors on long passages).
    pub fn with_truncate(mut self, t: impl Into<String>) -> Self {
        self.truncate = Some(t.into());
        self
    }

    fn url(&self) -> String {
        let base = self.cfg.base_url();
        if base.contains("/retrieval/") || base.ends_with("/reranking") || base.ends_with("/ranking") {
            return base.to_string();
        }
        let root = base.strip_suffix("/v1").unwrap_or(base);
        let route = self.route.unwrap_or(if base == RERANK_BASE_URL { NimRerankRoute::Retrieval } else { NimRerankRoute::Ranking });
        match route {
            NimRerankRoute::Retrieval => format!("{root}/v1/retrieval/{}/reranking", self.cfg.model().replace('.', "_")),
            NimRerankRoute::Ranking => format!("{root}/v1/ranking"),
        }
    }
}

#[async_trait]
impl RerankModel for NimRerank {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    async fn rerank(&self, request: RerankRequest, ctx: &ExecutionContext) -> Result<RerankResult> {
        let url = self.url();
        let model = self.cfg.model().replace('_', ".");
        rerank_batches(PROVIDER, self.cfg.model(), &request, MAX_RERANK_PASSAGES, |docs, _top_n| {
            let passages: Vec<Value> = docs.iter().map(|d| json!({"text": d})).collect();
            let mut b = Map::new();
            b.insert("model".into(), model.clone().into());
            b.insert("query".into(), json!({"text": request.query}));
            b.insert("passages".into(), Value::Array(passages));
            if let Some(t) = &self.truncate {
                b.insert("truncate".into(), t.clone().into());
            }
            let (cfg, url) = (&self.cfg, url.clone());
            async move {
                let v = cfg.post_json(&url, &Value::Object(b), ctx).await?;
                let items = v.get("rankings").and_then(Value::as_array).ok_or_else(|| cfg.bad_response("response has no `rankings` array"))?;
                Ok(RerankPage { hits: parse_rank_items(items, "index", "logit", PROVIDER)?, tokens: Tokens::from_usage(&v) })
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

    fn emb_cfg(m: &MockTransport) -> ApiConfig {
        NimConfig::embedding_builder("nvidia/llama-3.2-nv-embedqa-1b-v2").api_key("nvapi-secret").transport(m.clone().arc()).build().unwrap()
    }

    fn rr_cfg(m: &MockTransport, base: Option<&str>) -> ApiConfig {
        let b = NimConfig::rerank_builder("nvidia/llama-3.2-nv-rerankqa-1b-v2").api_key("nvapi-secret").transport(m.clone().arc());
        match base {
            Some(u) => b.base_url(u).build().unwrap(),
            None => b.build().unwrap(),
        }
    }

    fn emb_resp(n: usize, usage: bool) -> MockResponse {
        let mut v = json!({"object":"list","data":(0..n).map(|i| json!({"object":"embedding","index":i,"embedding":[i as f64]})).collect::<Vec<_>>(),"model":"x"});
        if usage {
            v["usage"] = json!({"prompt_tokens": 6, "total_tokens": 6});
        }
        MockResponse::json(200, v)
    }

    #[tokio::test]
    async fn embed_input_type_for_both_purposes() {
        let m = MockTransport::new();
        m.push(emb_resp(1, true)).push(emb_resp(1, false));
        let e = NimEmbeddings::new(emb_cfg(&m)).with_truncate("END").with_dimensions(1);
        assert_eq!(e.dimensions(), Some(1));
        let r = e.embed(&strings(&["a"]), EmbedPurpose::Document, &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "https://integrate.api.nvidia.com/v1/embeddings");
        assert_eq!(req.header_value("authorization"), Some("Bearer nvapi-secret"));
        assert_eq!(
            req.json_body().unwrap(),
            json!({"model":"nvidia/llama-3.2-nv-embedqa-1b-v2","input":["a"],"input_type":"passage","truncate":"END","dimensions":1})
        );
        assert_eq!(r.usage.unwrap().prompt_tokens, Some(6));
        let q = e.embed(&strings(&["a"]), EmbedPurpose::Query, &ctx()).await.unwrap();
        assert_eq!(body(&m)["input_type"], "query");
        assert!(q.usage.is_none());
    }

    #[tokio::test]
    async fn embed_without_input_type_batching_and_errors() {
        let m = MockTransport::new();
        m.push(emb_resp(2, true)).push(emb_resp(1, true));
        m.push(MockResponse::json(402, json!({"detail":"You have reached your limit of credits"})));
        m.push(MockResponse::json(401, json!({"detail":"Authorization failed for nvapi-secret"})));
        let e = NimEmbeddings::new(emb_cfg(&m)).without_input_type().with_batch_size(2);
        let r = e.embed(&strings(&["a", "b", "c"]), EmbedPurpose::Query, &ctx()).await.unwrap();
        let reqs = m.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].json_body().unwrap(), json!({"model":"nvidia/llama-3.2-nv-embedqa-1b-v2","input":["a","b"]}));
        assert_eq!(r.vectors.len(), 3);
        assert_eq!(r.usage.unwrap().total_tokens, Some(12));
        assert!(matches!(e.embed(&strings(&["a"]), EmbedPurpose::Query, &ctx()).await, Err(NexuraError::ProviderClient { status: 402, .. })));
        let err = e.embed(&strings(&["a"]), EmbedPurpose::Query, &ctx()).await.unwrap_err();
        assert!(matches!(err, NexuraError::ProviderAuth { .. }));
        assert!(!err.to_string().contains("nvapi-secret"));
    }

    #[tokio::test]
    async fn rerank_hosted_retrieval_route() {
        let m = MockTransport::new();
        m.push(MockResponse::json(200, json!({"rankings":[{"index":1,"logit":-1.17},{"index":2,"logit":0.22},{"index":0,"logit":-1.5}]})));
        let r = NimRerank::new(rr_cfg(&m, None)).with_truncate("END");
        let out = r.rerank(RerankRequest::new("q", strings(&["a", "b", "c"])).with_top_n(2).with_return_documents(true), &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "https://ai.api.nvidia.com/v1/retrieval/nvidia/llama-3_2-nv-rerankqa-1b-v2/reranking");
        assert_eq!(req.header_value("authorization"), Some("Bearer nvapi-secret"));
        assert_eq!(
            req.json_body().unwrap(),
            json!({"model":"nvidia/llama-3.2-nv-rerankqa-1b-v2","query":{"text":"q"},"passages":[{"text":"a"},{"text":"b"},{"text":"c"}],"truncate":"END"})
        );
        assert!(req.json_body().unwrap().get("top_k").is_none());
        assert_eq!(out.results.iter().map(|h| h.index).collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!(out.results[0].relevance_score, 0.22);
        assert_eq!(out.results[0].document.as_deref(), Some("c"));
        assert!(out.usage.is_none());
        assert_eq!(r.model_id(), "nvidia_nim:nvidia/llama-3.2-nv-rerankqa-1b-v2");
    }

    #[tokio::test]
    async fn rerank_self_hosted_ranking_route_and_overrides() {
        let m = MockTransport::new();
        let ok = || MockResponse::json(200, json!({"rankings":[{"index":0,"logit":1.0}],"usage":{"total_tokens":8}}));
        m.push(ok()).push(ok()).push(ok());
        let docs = strings(&["a"]);
        let out = NimRerank::new(rr_cfg(&m, Some("http://nim:8000/v1"))).rerank(RerankRequest::new("q", docs.clone()), &ctx()).await.unwrap();
        assert_eq!(m.last_request().unwrap().url, "http://nim:8000/v1/ranking");
        assert_eq!(out.usage.unwrap().total_tokens, Some(8));
        NimRerank::new(rr_cfg(&m, Some("http://nim:8000"))).rerank(RerankRequest::new("q", docs.clone()), &ctx()).await.unwrap();
        assert_eq!(m.last_request().unwrap().url, "http://nim:8000/v1/ranking");
        NimRerank::new(rr_cfg(&m, Some("http://nim:8000"))).with_route(NimRerankRoute::Retrieval).rerank(RerankRequest::new("q", docs), &ctx()).await.unwrap();
        assert_eq!(m.last_request().unwrap().url, "http://nim:8000/v1/retrieval/nvidia/llama-3_2-nv-rerankqa-1b-v2/reranking");
    }

    #[tokio::test]
    async fn rerank_batches_over_512_and_errors() {
        let m = MockTransport::new();
        let page = |n: usize, hi: usize| MockResponse::json(200, json!({"rankings": (0..n).map(|i| json!({"index": i, "logit": if i == hi {5.0} else {-1.0}})).collect::<Vec<_>>()}));
        m.push(page(512, 10)).push(page(3, 2));
        let docs: Vec<String> = (0..515).map(|i| format!("d{i}")).collect();
        let r = NimRerank::new(rr_cfg(&m, None));
        let out = r.rerank(RerankRequest::new("q", docs).with_top_n(2), &ctx()).await.unwrap();
        assert_eq!(m.requests().len(), 2);
        assert_eq!(out.results.iter().map(|h| h.index).collect::<Vec<_>>(), vec![10, 514]);
        m.push(MockResponse::json(422, json!({"detail":[{"loc":["body"],"msg":"bad","type":"x"}]})));
        assert!(matches!(r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await, Err(NexuraError::ProviderClient { status: 422, .. })));
        m.push(MockResponse::json(200, json!({"results":[]})));
        assert!(matches!(r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await, Err(NexuraError::ProviderResponse { .. })));
    }
}
