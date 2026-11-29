//! Jina AI embeddings and rerank.
//!
//! Docs: <https://jina.ai/embeddings/> (`POST https://api.jina.ai/v1/embeddings`; `task` values
//! `retrieval.query` / `retrieval.passage` / `text-matching` / `classification` / `separation`;
//! `normalized`, `truncate`, `late_chunking`; `embedding_type` default float) and
//! <https://jina.ai/reranker> (`POST /v1/rerank` with `model`, `query`, `documents`, `top_n`,
//! `return_documents`; field names cross-checked on <https://api.jina.ai/redoc>, response shape
//! `results[].{index, relevance_score, document}` plus `usage` from the LiteLLM reference). The
//! `dimensions` field name is taken from the reference and the redoc field list.
//!
//! Purpose mapping: Query -> `retrieval.query`, Document -> `retrieval.passage`. Models that take no
//! `task` (for example `jina-embeddings-v2-*`) need [`JinaEmbeddings::without_task`].
//!
//! With `late_chunking` the whole call must stay in one request (the input is one document split into
//! chunks), so batching is disabled when it is on.

use async_trait::async_trait;
use nexura_core::context::ExecutionContext;
use nexura_core::error::Result;
use nexura_core::model::{EmbedPurpose, EmbeddingModel, EmbeddingResult};
use nexura_core::rerank::{RerankModel, RerankRequest, RerankResult};
use serde_json::{json, Map, Value};

use crate::common::*;

/// Provider label used in errors.
pub const PROVIDER: &str = "jina_ai";
/// Hosted API base.
pub const DEFAULT_BASE_URL: &str = "https://api.jina.ai/v1";
/// Default texts per embeddings call (Jina documents no cap; this keeps requests modest).
pub const DEFAULT_EMBED_BATCH: usize = 128;

/// Provider defaults: env `JINA_AI_API_KEY` (`JINA_API_KEY`, `JINA_AI_TOKEN`), base `JINA_AI_API_BASE`.
pub const SPEC: ProviderSpec = ProviderSpec {
    name: PROVIDER,
    default_base: Some(DEFAULT_BASE_URL),
    key_envs: &["JINA_AI_API_KEY", "JINA_API_KEY", "JINA_AI_TOKEN"],
    base_envs: &["JINA_AI_API_BASE"],
    key: KeyPolicy::OnDefaultBase,
    key_prefix_base: None,
};

/// Entry point for building a Jina [`ApiConfig`].
pub struct JinaConfig;

impl JinaConfig {
    /// Config builder for `model` (e.g. `jina-embeddings-v3`, `jina-reranker-v2-base-multilingual`).
    pub fn builder(model: impl Into<String>) -> ApiConfigBuilder {
        ApiConfig::builder(SPEC, model)
    }
}

/// Jina embedding model.
#[derive(Debug, Clone)]
pub struct JinaEmbeddings {
    cfg: ApiConfig,
    model_id: String,
    dimensions: Option<usize>,
    query_task: Option<String>,
    document_task: Option<String>,
    late_chunking: Option<bool>,
    normalized: Option<bool>,
    truncate: Option<bool>,
    batch_size: usize,
    max_concurrency: usize,
}

impl JinaEmbeddings {
    /// Create from a config built with [`JinaConfig::builder`].
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self {
            cfg,
            model_id,
            dimensions: None,
            query_task: Some("retrieval.query".into()),
            document_task: Some("retrieval.passage".into()),
            late_chunking: None,
            normalized: None,
            truncate: None,
            batch_size: DEFAULT_EMBED_BATCH,
            max_concurrency: DEFAULT_EMBED_CONCURRENCY,
        }
    }

    /// Default config for `model`, key from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(JinaConfig::builder(model).build()?))
    }

    /// Matryoshka output size (`dimensions`).
    pub fn with_dimensions(mut self, n: usize) -> Self {
        self.dimensions = Some(n);
        self
    }

    /// Use custom `task` values instead of `retrieval.query` / `retrieval.passage`.
    pub fn with_tasks(mut self, query: impl Into<String>, document: impl Into<String>) -> Self {
        self.query_task = Some(query.into());
        self.document_task = Some(document.into());
        self
    }

    /// Send no `task` field (models without task adapters).
    pub fn without_task(mut self) -> Self {
        self.query_task = None;
        self.document_task = None;
        self
    }

    /// Pass `late_chunking` through. When enabled, all texts go in one request.
    pub fn with_late_chunking(mut self, yes: bool) -> Self {
        self.late_chunking = Some(yes);
        self
    }

    /// Pass `normalized` through (unit-length vectors).
    pub fn with_normalized(mut self, yes: bool) -> Self {
        self.normalized = Some(yes);
        self
    }

    /// Pass `truncate` through (otherwise over-long input is an error).
    pub fn with_truncate(mut self, yes: bool) -> Self {
        self.truncate = Some(yes);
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
        let task = match purpose {
            EmbedPurpose::Query => &self.query_task,
            EmbedPurpose::Document => &self.document_task,
        };
        if let Some(t) = task {
            b.insert("task".into(), t.clone().into());
        }
        if let Some(d) = self.dimensions {
            b.insert("dimensions".into(), d.into());
        }
        if let Some(l) = self.late_chunking {
            b.insert("late_chunking".into(), l.into());
        }
        if let Some(n) = self.normalized {
            b.insert("normalized".into(), n.into());
        }
        if let Some(t) = self.truncate {
            b.insert("truncate".into(), t.into());
        }
        Value::Object(b)
    }
}

#[async_trait]
impl EmbeddingModel for JinaEmbeddings {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimensions(&self) -> Option<usize> {
        self.dimensions
    }

    async fn embed(&self, texts: &[String], purpose: EmbedPurpose, ctx: &ExecutionContext) -> Result<EmbeddingResult> {
        let url = join_route(self.cfg.base_url(), "embeddings");
        let size = if self.late_chunking == Some(true) { texts.len().max(1) } else { self.batch_size };
        embed_batches(
            &self.cfg,
            &url,
            texts,
            Batching { size, concurrency: self.max_concurrency },
            ctx,
            |b| self.body(b, purpose),
            |v, n| Ok((parse_openai_data(v, n, PROVIDER)?, Tokens::from_usage(v))),
        )
        .await
    }
}

/// Jina rerank model.
#[derive(Debug, Clone)]
pub struct JinaRerank {
    cfg: ApiConfig,
    model_id: String,
}

impl JinaRerank {
    /// Create from a config built with [`JinaConfig::builder`].
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self { cfg, model_id }
    }

    /// Default config for `model`, key from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(JinaConfig::builder(model).build()?))
    }
}

#[async_trait]
impl RerankModel for JinaRerank {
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

    fn cfg(m: &MockTransport, model: &str) -> ApiConfig {
        JinaConfig::builder(model).api_key("jina_secret").transport(m.clone().arc()).build().unwrap()
    }

    fn emb_resp(n: usize, usage: bool) -> MockResponse {
        let data: Vec<Value> = (0..n).map(|i| json!({"object":"embedding","index":i,"embedding":[i as f64]})).collect();
        let mut v = json!({"data":data,"model":"jina-embeddings-v3"});
        if usage {
            v["usage"] = json!({"total_tokens": 5, "prompt_tokens": 5});
        }
        MockResponse::json(200, v)
    }

    #[tokio::test]
    async fn embed_tasks_and_options() {
        let m = MockTransport::new();
        m.push(emb_resp(1, true)).push(emb_resp(1, false));
        let e = JinaEmbeddings::new(cfg(&m, "jina-embeddings-v3")).with_dimensions(256).with_normalized(true).with_truncate(true);
        assert_eq!(e.dimensions(), Some(256));
        let r = e.embed(&strings(&["doc"]), EmbedPurpose::Document, &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "https://api.jina.ai/v1/embeddings");
        assert_eq!(req.header_value("authorization"), Some("Bearer jina_secret"));
        assert_eq!(
            req.json_body().unwrap(),
            json!({"model":"jina-embeddings-v3","input":["doc"],"task":"retrieval.passage","dimensions":256,"normalized":true,"truncate":true})
        );
        assert_eq!(r.usage.unwrap().total_tokens, Some(5));
        let q = e.embed(&strings(&["q"]), EmbedPurpose::Query, &ctx()).await.unwrap();
        assert!(q.usage.is_none());
        assert_eq!(body(&m)["task"], "retrieval.query");
    }

    #[tokio::test]
    async fn without_task_custom_tasks_and_late_chunking_single_request() {
        let m = MockTransport::new();
        m.push(emb_resp(3, false)).push(emb_resp(1, false)).push(emb_resp(5, false));
        let base = JinaEmbeddings::new(cfg(&m, "jina-embeddings-v2-base-en")).without_task();
        base.embed(&strings(&["a", "b", "c"]), EmbedPurpose::Query, &ctx()).await.unwrap();
        assert_eq!(body(&m), json!({"model":"jina-embeddings-v2-base-en","input":["a","b","c"]}));
        let custom = JinaEmbeddings::new(cfg(&m, "m")).with_tasks("text-matching", "text-matching");
        custom.embed(&strings(&["a"]), EmbedPurpose::Document, &ctx()).await.unwrap();
        assert_eq!(body(&m)["task"], "text-matching");
        let late = JinaEmbeddings::new(cfg(&m, "m")).with_late_chunking(true).with_batch_size(2);
        late.embed(&strings(&["a", "b", "c", "d", "e"]), EmbedPurpose::Document, &ctx()).await.unwrap();
        let reqs = m.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[2].json_body().unwrap()["late_chunking"], true);
        assert_eq!(reqs[2].json_body().unwrap()["input"].as_array().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn batching_preserves_order() {
        let m = MockTransport::new();
        m.push(MockResponse::json(200, json!({"data":[{"index":1,"embedding":[11.0]},{"index":0,"embedding":[10.0]}]})));
        m.push(MockResponse::json(200, json!({"data":[{"index":0,"embedding":[20.0]}]})));
        let e = JinaEmbeddings::new(cfg(&m, "m")).with_batch_size(2);
        let r = e.embed(&strings(&["a", "b", "c"]), EmbedPurpose::Document, &ctx()).await.unwrap();
        assert_eq!(r.vectors, vec![vec![10.0], vec![11.0], vec![20.0]]);
        assert!(r.usage.is_none());
    }

    #[tokio::test]
    async fn embed_errors() {
        let m = MockTransport::new();
        m.push(MockResponse::json(422, json!({"detail":"Input is too long for model"})));
        m.push(MockResponse::json(401, json!({"detail":"Invalid API key jina_secret"})));
        let e = JinaEmbeddings::new(cfg(&m, "m"));
        let t = strings(&["a"]);
        assert!(matches!(e.embed(&t, EmbedPurpose::Document, &ctx()).await, Err(NexuraError::ProviderContextLength { .. })));
        let err = e.embed(&t, EmbedPurpose::Document, &ctx()).await.unwrap_err();
        assert!(matches!(err, NexuraError::ProviderAuth { .. }));
        assert!(!err.to_string().contains("jina_secret"));
    }

    #[tokio::test]
    async fn rerank_wire_and_results() {
        let m = MockTransport::new();
        m.push(MockResponse::json(
            200,
            json!({"id":"x","results":[{"index":1,"relevance_score":0.2,"document":{"text":"b"}},{"index":0,"relevance_score":0.8,"document":{"text":"a"}}],
                   "usage":{"total_tokens":30}}),
        ));
        let r = JinaRerank::new(cfg(&m, "jina-reranker-v2-base-multilingual"));
        let out = r.rerank(RerankRequest::new("q", strings(&["a", "b"])).with_top_n(5).with_return_documents(true), &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "https://api.jina.ai/v1/rerank");
        assert_eq!(
            req.json_body().unwrap(),
            json!({"model":"jina-reranker-v2-base-multilingual","query":"q","documents":["a","b"],"top_n":5})
        );
        assert_eq!(out.results[0].index, 0);
        assert_eq!(out.results[0].document.as_deref(), Some("a"));
        assert_eq!(out.results[1].index, 1);
        assert_eq!(out.usage.unwrap().total_tokens, Some(30));
        assert_eq!(r.model_id(), "jina_ai:jina-reranker-v2-base-multilingual");
    }

    #[tokio::test]
    async fn rerank_top_n_truncates_and_errors() {
        let m = MockTransport::new();
        m.push(MockResponse::json(200, json!({"results":[{"index":0,"relevance_score":0.1},{"index":1,"relevance_score":0.9},{"index":2,"relevance_score":0.5}]})));
        m.push(MockResponse::json(403, json!({"detail":"no"})));
        let r = JinaRerank::new(cfg(&m, "m"));
        let out = r.rerank(RerankRequest::new("q", strings(&["a", "b", "c"])).with_top_n(2), &ctx()).await.unwrap();
        assert_eq!(out.results.iter().map(|h| h.index).collect::<Vec<_>>(), vec![1, 2]);
        assert!(out.usage.is_none());
        assert!(matches!(r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await, Err(NexuraError::ProviderAuth { .. })));
    }
}
