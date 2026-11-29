//! Hugging Face Text Embeddings Inference (TEI) and the HF Inference API feature-extraction route.
//!
//! TEI docs: <https://huggingface.github.io/text-embeddings-inference/> (OpenAPI v1.10.0):
//! `POST /embed` with `inputs`, `normalize` (default true), `truncate`, `truncation_direction`
//! (`Left`/`Right`), `dimensions`, `prompt_name`; the response is a bare 2-D float array with no usage.
//! `POST /rerank` with `query`, `texts`, `raw_scores`, `return_text`, `truncate`,
//! `truncation_direction`; the response is a bare array of `{index, score, text?}` (order unspecified,
//! so results are sorted client-side). TEI has no `top_n`, it is applied client-side. Errors: 413 batch
//! too large, 422 tokenization, 424 inference failed, 429 overloaded.
//!
//! HF Inference API: the URL form `{base}/pipeline/feature-extraction/{model}` and the
//! `{"inputs": [...]}` body come from the LiteLLM reference; the HF docs page that was fetched did not
//! spell the route out, so treat that route as reference-derived. Only pooled (sentence-level) output
//! is supported; token-level 3-D output is rejected with a clear error.
//!
//! TEI has no usage in responses, so embeddings never report usage.
//!
//! Purpose mapping: TEI does not distinguish query from document unless the model defines prompts;
//! [`TeiEmbeddings::with_prompt_names`] maps the purposes to `prompt_name` values.
//!
//! The default client batch size (32) mirrors TEI's default `--max-client-batch-size` (from the TEI
//! CLI docs, not re-verified here); raise it with `with_batch_size` when the server allows more.

use async_trait::async_trait;
use nexura_core::context::ExecutionContext;
use nexura_core::error::{NexuraError, Result};
use nexura_core::model::{EmbedPurpose, EmbeddingModel, EmbeddingResult};
use nexura_core::rerank::{RerankModel, RerankRequest, RerankResult};
use serde_json::{json, Map, Value};

use crate::common::*;

/// Provider label for TEI.
pub const PROVIDER: &str = "tei";
/// Provider label for the HF Inference API.
pub const HF_PROVIDER: &str = "huggingface";
/// Default HF Inference API base.
pub const HF_DEFAULT_BASE_URL: &str = "https://router.huggingface.co/hf-inference";
/// Default client batch size.
pub const DEFAULT_BATCH: usize = 32;

/// TEI defaults: base `TEI_API_BASE` / `HF_API_BASE` / `HUGGINGFACE_API_BASE` (required), key `TEI_API_KEY` (optional).
pub const TEI_SPEC: ProviderSpec = ProviderSpec {
    name: PROVIDER,
    default_base: None,
    key_envs: &["TEI_API_KEY"],
    base_envs: &["TEI_API_BASE", "HF_API_BASE", "HUGGINGFACE_API_BASE"],
    key: KeyPolicy::Optional,
    key_prefix_base: None,
};

/// HF Inference API defaults: key `HUGGINGFACE_API_KEY` / `HF_TOKEN` / `HF_API_KEY`, base `HF_INFERENCE_API_BASE`.
pub const HF_SPEC: ProviderSpec = ProviderSpec {
    name: HF_PROVIDER,
    default_base: Some(HF_DEFAULT_BASE_URL),
    key_envs: &["HUGGINGFACE_API_KEY", "HF_TOKEN", "HF_API_KEY"],
    base_envs: &["HF_INFERENCE_API_BASE"],
    key: KeyPolicy::OnDefaultBase,
    key_prefix_base: None,
};

/// Entry point for building a TEI [`ApiConfig`].
pub struct TeiConfig;

impl TeiConfig {
    /// Config builder for a TEI server hosting `model` (a label; TEI serves one model per server).
    pub fn builder(model: impl Into<String>) -> ApiConfigBuilder {
        ApiConfig::builder(TEI_SPEC, model)
    }
}

/// Entry point for building an HF Inference API [`ApiConfig`].
pub struct HfInferenceConfig;

impl HfInferenceConfig {
    /// Config builder for Hub model `model` (e.g. `BAAI/bge-small-en-v1.5`).
    pub fn builder(model: impl Into<String>) -> ApiConfigBuilder {
        ApiConfig::builder(HF_SPEC, model)
    }
}

#[derive(Debug, Clone, Default)]
struct EmbedOptions {
    normalize: Option<bool>,
    truncate: Option<bool>,
    truncation_direction: Option<String>,
    dimensions: Option<usize>,
    query_prompt: Option<String>,
    document_prompt: Option<String>,
}

impl EmbedOptions {
    fn body(&self, texts: &[String], purpose: EmbedPurpose) -> Value {
        let mut b = Map::new();
        b.insert("inputs".into(), json!(texts));
        if let Some(n) = self.normalize {
            b.insert("normalize".into(), n.into());
        }
        if let Some(t) = self.truncate {
            b.insert("truncate".into(), t.into());
        }
        if let Some(d) = &self.truncation_direction {
            b.insert("truncation_direction".into(), d.clone().into());
        }
        if let Some(d) = self.dimensions {
            b.insert("dimensions".into(), d.into());
        }
        let prompt = match purpose {
            EmbedPurpose::Query => &self.query_prompt,
            EmbedPurpose::Document => &self.document_prompt,
        };
        if let Some(p) = prompt {
            b.insert("prompt_name".into(), p.clone().into());
        }
        Value::Object(b)
    }
}

/// Parse a bare `[[f32]]` response.
fn parse_matrix(v: &Value, n: usize, provider: &str) -> Result<(Vec<Vec<f32>>, Option<Tokens>)> {
    let bad = |m: String| NexuraError::ProviderResponse { provider: provider.into(), message: m };
    let arr = v.as_array().ok_or_else(|| bad("response is not an array of embeddings".into()))?;
    if arr.len() != n {
        return Err(bad(format!("expected {n} embeddings, got {}", arr.len())));
    }
    let mut out = Vec::with_capacity(n);
    for item in arr {
        if item.as_array().is_some_and(|a| a.first().is_some_and(Value::is_array)) {
            return Err(bad("model returned token-level features; a pooled sentence-embedding model is required".into()));
        }
        out.push(parse_vector(item, provider)?);
    }
    Ok((out, None))
}

macro_rules! option_methods {
    () => {
        /// `normalize` (TEI default true).
        pub fn with_normalize(mut self, yes: bool) -> Self {
            self.opts.normalize = Some(yes);
            self
        }

        /// `truncate` (default is the server's `--auto-truncate`).
        pub fn with_truncate(mut self, yes: bool) -> Self {
            self.opts.truncate = Some(yes);
            self
        }

        /// `truncation_direction`: `Left` or `Right`.
        pub fn with_truncation_direction(mut self, dir: impl Into<String>) -> Self {
            self.opts.truncation_direction = Some(dir.into());
            self
        }

        /// `prompt_name` values for queries and documents (names from the model's `prompts` config).
        pub fn with_prompt_names(mut self, query: impl Into<String>, document: impl Into<String>) -> Self {
            self.opts.query_prompt = Some(query.into());
            self.opts.document_prompt = Some(document.into());
            self
        }

        /// Texts per request (minimum 1).
        pub fn with_batch_size(mut self, n: usize) -> Self {
            self.batch_size = n.max(1);
            self
        }

        /// Batch requests in flight at once when a call spans several batches (minimum 1; default
        /// [`DEFAULT_EMBED_CONCURRENCY`](DEFAULT_EMBED_CONCURRENCY)). `1` sends them
        /// one after another; request count, inputs per request and output order do not depend on it.
        pub fn with_max_concurrency(mut self, n: usize) -> Self {
            self.max_concurrency = n.max(1);
            self
        }
    };
}

/// Embeddings from a TEI server (`POST {base}/embed`).
#[derive(Debug, Clone)]
pub struct TeiEmbeddings {
    cfg: ApiConfig,
    model_id: String,
    opts: EmbedOptions,
    batch_size: usize,
    max_concurrency: usize,
}

impl TeiEmbeddings {
    /// Create from a config built with [`TeiConfig::builder`].
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self { cfg, model_id, opts: EmbedOptions::default(), batch_size: DEFAULT_BATCH, max_concurrency: DEFAULT_EMBED_CONCURRENCY }
    }

    /// Default config for `model`, base from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(TeiConfig::builder(model).build()?))
    }

    /// Matryoshka `dimensions` (also reported by `dimensions()`).
    pub fn with_dimensions(mut self, n: usize) -> Self {
        self.opts.dimensions = Some(n);
        self
    }

    option_methods!();
}

#[async_trait]
impl EmbeddingModel for TeiEmbeddings {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimensions(&self) -> Option<usize> {
        self.opts.dimensions
    }

    async fn embed(&self, texts: &[String], purpose: EmbedPurpose, ctx: &ExecutionContext) -> Result<EmbeddingResult> {
        let url = join_route(self.cfg.base_url(), "embed");
        embed_batches(&self.cfg, &url, texts, Batching { size: self.batch_size, concurrency: self.max_concurrency }, ctx, |b| self.opts.body(b, purpose), |v, n| parse_matrix(v, n, PROVIDER)).await
    }
}

/// Embeddings from the HF Inference API feature-extraction pipeline.
#[derive(Debug, Clone)]
pub struct HfInferenceEmbeddings {
    cfg: ApiConfig,
    model_id: String,
    opts: EmbedOptions,
    batch_size: usize,
    max_concurrency: usize,
    expected_dimensions: Option<usize>,
}

impl HfInferenceEmbeddings {
    /// Create from a config built with [`HfInferenceConfig::builder`].
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{HF_PROVIDER}:{}", cfg.model());
        Self { cfg, model_id, opts: EmbedOptions::default(), batch_size: DEFAULT_BATCH, max_concurrency: DEFAULT_EMBED_CONCURRENCY, expected_dimensions: None }
    }

    /// Default config for `model`, key from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(HfInferenceConfig::builder(model).build()?))
    }

    /// Declare the model's output size for `dimensions()`; it is not sent to the API.
    pub fn with_expected_dimensions(mut self, n: usize) -> Self {
        self.expected_dimensions = Some(n);
        self
    }

    option_methods!();

    fn url(&self) -> String {
        let base = self.cfg.base_url();
        if base.contains("/pipeline/") {
            base.to_string()
        } else {
            format!("{base}/pipeline/feature-extraction/{}", self.cfg.model())
        }
    }
}

#[async_trait]
impl EmbeddingModel for HfInferenceEmbeddings {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimensions(&self) -> Option<usize> {
        self.expected_dimensions
    }

    async fn embed(&self, texts: &[String], purpose: EmbedPurpose, ctx: &ExecutionContext) -> Result<EmbeddingResult> {
        embed_batches(&self.cfg, &self.url(), texts, Batching { size: self.batch_size, concurrency: self.max_concurrency }, ctx, |b| self.opts.body(b, purpose), |v, n| parse_matrix(v, n, HF_PROVIDER)).await
    }
}

/// Rerank against a TEI server (`POST {base}/rerank`); also works against HF-hosted TEI rerank
/// endpoints by setting the base URL.
#[derive(Debug, Clone)]
pub struct TeiRerank {
    cfg: ApiConfig,
    model_id: String,
    raw_scores: bool,
    truncate: Option<bool>,
    max_batch: usize,
}

impl TeiRerank {
    /// Create from a config built with [`TeiConfig::builder`].
    pub fn new(cfg: ApiConfig) -> Self {
        let model_id = format!("{PROVIDER}:{}", cfg.model());
        Self { cfg, model_id, raw_scores: false, truncate: None, max_batch: DEFAULT_BATCH }
    }

    /// Default config for `model`, base from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(TeiConfig::builder(model).build()?))
    }

    /// Return raw logits instead of sigmoid-normalized scores.
    pub fn with_raw_scores(mut self, yes: bool) -> Self {
        self.raw_scores = yes;
        self
    }

    /// `truncate` passthrough.
    pub fn with_truncate(mut self, yes: bool) -> Self {
        self.truncate = Some(yes);
        self
    }

    /// Documents per request (minimum 1); larger lists are split and merged.
    pub fn with_max_batch(mut self, n: usize) -> Self {
        self.max_batch = n.max(1);
        self
    }
}

#[async_trait]
impl RerankModel for TeiRerank {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    async fn rerank(&self, request: RerankRequest, ctx: &ExecutionContext) -> Result<RerankResult> {
        let url = join_route(self.cfg.base_url(), "rerank");
        rerank_batches(PROVIDER, self.cfg.model(), &request, self.max_batch, |docs, _top_n| {
            let mut b = Map::new();
            b.insert("query".into(), request.query.clone().into());
            b.insert("texts".into(), json!(docs));
            b.insert("raw_scores".into(), self.raw_scores.into());
            if let Some(t) = self.truncate {
                b.insert("truncate".into(), t.into());
            }
            let (cfg, url) = (&self.cfg, url.clone());
            async move {
                let v = cfg.post_json(&url, &Value::Object(b), ctx).await?;
                let items = v.as_array().ok_or_else(|| cfg.bad_response("rerank response is not an array"))?;
                Ok(RerankPage { hits: parse_rank_items(items, "index", "score", PROVIDER)?, tokens: None })
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::test_util::*;
    use nexura_core::http::{MockResponse, MockTransport};

    fn tei(m: &MockTransport) -> ApiConfig {
        TeiConfig::builder("bge-small").base_url("http://tei:8080").transport(m.clone().arc()).build().unwrap()
    }

    #[tokio::test]
    async fn embed_wire_format_both_purposes() {
        let m = MockTransport::new();
        m.push(MockResponse::json(200, json!([[0.1, 0.2], [0.3, 0.4]]))).push(MockResponse::json(200, json!([[1.0, 2.0]])));
        let e = TeiEmbeddings::new(tei(&m))
            .with_normalize(false)
            .with_truncate(true)
            .with_truncation_direction("Left")
            .with_dimensions(2)
            .with_prompt_names("query", "passage");
        assert_eq!(e.model_id(), "tei:bge-small");
        assert_eq!(e.dimensions(), Some(2));
        let r = e.embed(&strings(&["a", "b"]), EmbedPurpose::Document, &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "http://tei:8080/embed");
        assert!(req.header_value("authorization").is_none());
        assert_eq!(
            req.json_body().unwrap(),
            json!({"inputs":["a","b"],"normalize":false,"truncate":true,"truncation_direction":"Left","dimensions":2,"prompt_name":"passage"})
        );
        assert_eq!(r.vectors, vec![vec![0.1, 0.2], vec![0.3, 0.4]]);
        assert!(r.usage.is_none());
        e.embed(&strings(&["q"]), EmbedPurpose::Query, &ctx()).await.unwrap();
        assert_eq!(body(&m)["prompt_name"], "query");
    }

    #[tokio::test]
    async fn minimal_body_batching_and_errors() {
        let m = MockTransport::new();
        m.push(MockResponse::json(200, json!([[1.0]]))).push(MockResponse::json(200, json!([[2.0]])));
        m.push(MockResponse::json(413, json!({"error":"batch size 40 > maximum allowed batch size 32","error_type":"validation"})));
        m.push(MockResponse::json(429, json!({"error":"Model is overloaded","error_type":"overloaded"})));
        m.push(MockResponse::json(200, json!([[[1.0, 2.0]]])));
        let c = TeiConfig::builder("m").base_url("http://t").api_key("tei-secret").transport(m.clone().arc()).build().unwrap();
        let e = TeiEmbeddings::new(c).with_batch_size(1);
        let r = e.embed(&strings(&["a", "b"]), EmbedPurpose::Query, &ctx()).await.unwrap();
        assert_eq!(r.vectors, vec![vec![1.0], vec![2.0]]);
        let reqs = m.requests();
        assert_eq!(reqs[0].json_body().unwrap(), json!({"inputs":["a"]}));
        assert_eq!(reqs[0].header_value("authorization"), Some("Bearer tei-secret"));
        assert!(matches!(e.embed(&strings(&["a"]), EmbedPurpose::Query, &ctx()).await, Err(NexuraError::ProviderContextLength { .. })));
        assert!(matches!(e.embed(&strings(&["a"]), EmbedPurpose::Query, &ctx()).await, Err(NexuraError::ProviderRateLimited { .. })));
        assert!(matches!(e.embed(&strings(&["a"]), EmbedPurpose::Query, &ctx()).await, Err(NexuraError::ProviderResponse { .. })));
    }

    #[tokio::test]
    async fn hf_inference_route_and_body() {
        let m = MockTransport::new();
        m.push(MockResponse::json(200, json!([[0.5, 0.5]])));
        let c = HfInferenceConfig::builder("BAAI/bge-small-en-v1.5").api_key("hf_secret").transport(m.clone().arc()).build().unwrap();
        let e = HfInferenceEmbeddings::new(c).with_normalize(true).with_expected_dimensions(384);
        assert_eq!(e.model_id(), "huggingface:BAAI/bge-small-en-v1.5");
        assert_eq!(e.dimensions(), Some(384));
        let r = e.embed(&strings(&["a"]), EmbedPurpose::Query, &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "https://router.huggingface.co/hf-inference/pipeline/feature-extraction/BAAI/bge-small-en-v1.5");
        assert_eq!(req.header_value("authorization"), Some("Bearer hf_secret"));
        assert_eq!(req.json_body().unwrap(), json!({"inputs":["a"],"normalize":true}));
        assert_eq!(r.vectors, vec![vec![0.5, 0.5]]);
    }

    #[tokio::test]
    async fn hf_inference_errors() {
        let m = MockTransport::new();
        m.push(MockResponse::json(401, json!({"error":"Invalid token hf_secret"})));
        m.push(MockResponse::json(200, json!([[[0.1, 0.2], [0.3, 0.4]]])));
        let c = HfInferenceConfig::builder("m").api_key("hf_secret").transport(m.clone().arc()).build().unwrap();
        let e = HfInferenceEmbeddings::new(c);
        let err = e.embed(&strings(&["a"]), EmbedPurpose::Query, &ctx()).await.unwrap_err();
        assert!(matches!(err, NexuraError::ProviderAuth { .. }));
        assert!(!err.to_string().contains("hf_secret"));
        let err = e.embed(&strings(&["a"]), EmbedPurpose::Query, &ctx()).await.unwrap_err();
        assert!(err.to_string().contains("token-level"));
        assert!(HfInferenceConfig::builder("m").no_env().build().is_err());
    }

    #[tokio::test]
    async fn rerank_wire_top_n_and_batching() {
        let m = MockTransport::new();
        m.push(MockResponse::json(200, json!([{"index":0,"score":0.1},{"index":2,"score":0.95},{"index":1,"score":0.6}])));
        let r = TeiRerank::new(tei(&m)).with_truncate(true);
        let out = r.rerank(RerankRequest::new("q", strings(&["a", "b", "c"])).with_top_n(2).with_return_documents(true), &ctx()).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "http://tei:8080/rerank");
        assert_eq!(req.json_body().unwrap(), json!({"query":"q","texts":["a","b","c"],"raw_scores":false,"truncate":true}));
        assert_eq!(out.results.iter().map(|h| h.index).collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!(out.results[0].document.as_deref(), Some("c"));
        assert!(out.usage.is_none());

        m.push(MockResponse::json(200, json!([{"index":0,"score":0.2},{"index":1,"score":0.3}])));
        m.push(MockResponse::json(200, json!([{"index":0,"score":0.9}])));
        let r = TeiRerank::new(tei(&m)).with_max_batch(2).with_raw_scores(true);
        let out = r.rerank(RerankRequest::new("q", strings(&["a", "b", "c"])), &ctx()).await.unwrap();
        assert_eq!(out.results.iter().map(|h| h.index).collect::<Vec<_>>(), vec![2, 1, 0]);
        let reqs = m.requests();
        assert_eq!(reqs[1].json_body().unwrap()["raw_scores"], true);
        assert_eq!(reqs[2].json_body().unwrap()["texts"], json!(["c"]));
    }

    #[tokio::test]
    async fn rerank_errors() {
        let m = MockTransport::new();
        m.push(MockResponse::json(424, json!({"error":"Inference failed: wrong model type","error_type":"backend"})));
        m.push(MockResponse::json(200, json!({"not":"an array"})));
        let r = TeiRerank::new(tei(&m));
        assert!(matches!(r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await, Err(NexuraError::ProviderClient { status: 424, .. })));
        assert!(matches!(r.rerank(RerankRequest::new("q", strings(&["a"])), &ctx()).await, Err(NexuraError::ProviderResponse { .. })));
    }
}

/// Concurrency of the shared `embed_batches` helper, exercised through [`TeiEmbeddings`].
#[cfg(test)]
mod concurrency_tests {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use nexura_core::http::{HttpRequest, HttpResponse, HttpTransport, MockResponse, MockTransport};
    use serde_json::json;

    use super::*;
    use crate::common::test_util::*;

    /// Answers `/embed` from the request body (`"<n>"` -> `[n]`), sleeping longer for earlier
    /// batches so later ones finish first. Inputs starting with `bad` get a 400 naming them.
    #[derive(Default)]
    struct SlowTransport {
        inputs: Mutex<Vec<Value>>,
        in_flight: AtomicUsize,
        peak: AtomicUsize,
    }

    #[async_trait]
    impl HttpTransport for SlowTransport {
        async fn send(&self, req: HttpRequest) -> Result<HttpResponse> {
            let inputs = req.json_body().unwrap()["inputs"].clone();
            self.inputs.lock().unwrap().push(inputs.clone());
            let texts: Vec<&str> = inputs.as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
            let now = self.in_flight.fetch_add(1, SeqCst) + 1;
            self.peak.fetch_max(now, SeqCst);
            let first: u64 = texts[0].trim_start_matches("bad").parse().unwrap();
            tokio::time::sleep(Duration::from_millis(60u64.saturating_sub(first * 5))).await;
            self.in_flight.fetch_sub(1, SeqCst);
            let resp = match texts.iter().find(|t| t.starts_with("bad")) {
                Some(bad) => MockResponse::json(400, json!({"error": format!("rejected {bad}"), "error_type": "validation"})),
                None => MockResponse::json(200, json!(texts.iter().map(|t| vec![t.parse::<f64>().unwrap()]).collect::<Vec<_>>())),
            };
            let m = MockTransport::new();
            m.push(resp);
            m.send(req).await
        }
    }

    fn tei(t: &Arc<SlowTransport>, batch: usize) -> TeiEmbeddings {
        let c = TeiConfig::builder("m").base_url("http://t").transport(t.clone()).build().unwrap();
        TeiEmbeddings::new(c).with_batch_size(batch)
    }

    fn numbers(n: usize) -> Vec<String> {
        (0..n).map(|i| i.to_string()).collect()
    }

    #[tokio::test]
    async fn batches_run_concurrently_in_order_with_same_requests() {
        let t = Arc::new(SlowTransport::default());
        let r = tei(&t, 2).embed(&numbers(9), EmbedPurpose::Document, &ctx()).await.unwrap();
        assert_eq!(r.vectors, (0..9).map(|i| vec![i as f32]).collect::<Vec<_>>());
        let mut sent = t.inputs.lock().unwrap().clone();
        sent.sort_by_key(|v| v[0].as_str().unwrap().parse::<usize>().unwrap());
        assert_eq!(sent, vec![json!(["0", "1"]), json!(["2", "3"]), json!(["4", "5"]), json!(["6", "7"]), json!(["8"])]);
        assert_eq!(t.peak.load(SeqCst), DEFAULT_EMBED_CONCURRENCY);
    }

    #[tokio::test]
    async fn max_concurrency_one_is_sequential() {
        let t = Arc::new(SlowTransport::default());
        let r = tei(&t, 2).with_max_concurrency(0).embed(&numbers(5), EmbedPurpose::Document, &ctx()).await.unwrap();
        assert_eq!(r.vectors.len(), 5);
        assert_eq!(t.peak.load(SeqCst), 1);
        assert_eq!(*t.inputs.lock().unwrap(), vec![json!(["0", "1"]), json!(["2", "3"]), json!(["4"])]);
    }

    #[tokio::test]
    async fn first_failing_batch_in_input_order_wins() {
        let t = Arc::new(SlowTransport::default());
        // `bad3` answers first (shorter sleep), but `bad1` comes first in the input
        let err = tei(&t, 1).embed(&strings(&["0", "bad1", "2", "bad3"]), EmbedPurpose::Document, &ctx()).await.unwrap_err();
        assert!(err.to_string().contains("bad1"), "{err}");
    }
}
