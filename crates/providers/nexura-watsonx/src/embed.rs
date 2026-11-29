//! [`WatsonxEmbeddings`]: [`EmbeddingModel`] over `POST {base}/ml/v1/text/embeddings?version=..`.
//!
//! Docs: <https://cloud.ibm.com/apidocs/watsonx-ai> (`EmbeddingsRequest`: `model_id`, `inputs`,
//! `project_id` | `space_id`, `parameters.truncate_input_tokens`, `parameters.return_options`;
//! response `model_id`, `results[]`, `created_at`, `input_token_count`; the `results[].embedding`
//! element shape is taken from the LiteLLM reference). watsonx embeddings have no query/document
//! distinction, so the purpose is ignored.

use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt};
use nexura_core::context::ExecutionContext;
use nexura_core::error::{NexuraError, Result};
use nexura_core::message::Usage;
use nexura_core::model::{EmbedPurpose, EmbeddingModel, EmbeddingResult};
use serde_json::{json, Map, Value};

use crate::config::WatsonxConfig;
use crate::error::PROVIDER;

/// Texts sent per request by default (not stated by the docs; adjust with `with_batch_size`).
pub const DEFAULT_BATCH: usize = 100;

/// Batch requests in flight at once by default (see `with_max_concurrency`).
pub const DEFAULT_MAX_CONCURRENCY: usize = 4;

/// watsonx.ai embedding model.
#[derive(Debug, Clone)]
pub struct WatsonxEmbeddings {
    cfg: WatsonxConfig,
    model_id: String,
    truncate_input_tokens: Option<u32>,
    batch_size: usize,
    max_concurrency: usize,
}

impl WatsonxEmbeddings {
    /// Create from a config whose `model` is an embedding model (`ibm/slate-125m-english-rtrvr`, ...).
    pub fn new(cfg: WatsonxConfig) -> Self {
        let model_id = format!("watsonx:{}", cfg.model);
        Self { cfg, model_id, truncate_input_tokens: None, batch_size: DEFAULT_BATCH, max_concurrency: DEFAULT_MAX_CONCURRENCY }
    }

    /// Default config for `model` from the environment.
    pub fn from_env(model: impl Into<String>) -> Result<Self> {
        Ok(Self::new(WatsonxConfig::builder(model).build()?))
    }

    /// Truncate each input to this many tokens (`parameters.truncate_input_tokens`).
    pub fn with_truncate_input_tokens(mut self, n: u32) -> Self {
        self.truncate_input_tokens = Some(n);
        self
    }

    /// Texts per request (min 1).
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.max(1);
        self
    }

    /// Batch requests in flight at once when a call spans several batches (minimum 1; default
    /// [`DEFAULT_MAX_CONCURRENCY`]). `1` sends them one after another; request count, inputs per
    /// request and output order do not depend on it, and the first failing batch (in input
    /// order) fails the call.
    pub fn with_max_concurrency(mut self, n: usize) -> Self {
        self.max_concurrency = n.max(1);
        self
    }

    fn body(&self, batch: &[String]) -> Result<Value> {
        let mut b = Map::new();
        self.cfg.scope_fields(&mut b)?;
        b.insert("inputs".into(), json!(batch));
        if let Some(n) = self.truncate_input_tokens {
            b.insert("parameters".into(), json!({"truncate_input_tokens": n}));
        }
        Ok(Value::Object(b))
    }
}

fn resp_err(msg: impl Into<String>) -> NexuraError {
    NexuraError::ProviderResponse { provider: PROVIDER.into(), message: msg.into() }
}

#[async_trait]
impl EmbeddingModel for WatsonxEmbeddings {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    async fn embed(&self, texts: &[String], _purpose: EmbedPurpose, ctx: &ExecutionContext) -> Result<EmbeddingResult> {
        // up to `max_concurrency` requests in flight; `buffered` yields results in input order
        let futs: Vec<_> = texts
            .chunks(self.batch_size)
            .map(|batch| async move {
                let mut vectors: Vec<Vec<f32>> = Vec::with_capacity(batch.len());
                let mut tokens: Option<u64> = None;
                ctx.check_cancelled()?;
                let body = self.body(batch)?;
                let resp = self.cfg.post(self.cfg.url("/ml/v1/text/embeddings"), &body, &Default::default(), None, false, ctx).await?;
                let data = resp.json().await.map_err(|e| resp_err(format!("failed to read watsonx embeddings response: {e}")))?;
                let results = data.get("results").and_then(Value::as_array).ok_or_else(|| resp_err("response has no results"))?;
                if results.len() != batch.len() {
                    return Err(resp_err(format!("expected {} embeddings, got {}", batch.len(), results.len())));
                }
                for r in results {
                    let v: Vec<f32> = r
                        .get("embedding")
                        .and_then(Value::as_array)
                        .ok_or_else(|| resp_err("result has no embedding"))?
                        .iter()
                        .filter_map(|x| x.as_f64().map(|f| f as f32))
                        .collect();
                    vectors.push(v);
                }
                if let Some(t) = data.get("input_token_count").and_then(Value::as_u64) {
                    *tokens.get_or_insert(0) += t;
                }
                Ok::<_, NexuraError>((vectors, tokens))
            })
            .collect();
        let pages: Vec<_> = futures::stream::iter(futs).buffered(self.max_concurrency).try_collect().await?;
        let mut vectors = Vec::with_capacity(texts.len());
        let mut tokens: Option<u64> = None;
        for (vs, t) in pages {
            vectors.extend(vs);
            if let Some(t) = t {
                *tokens.get_or_insert(0) += t;
            }
        }
        let usage = tokens.map(|t| Usage { prompt_tokens: Some(t), total_tokens: Some(t), ..Default::default() });
        Ok(EmbeddingResult { vectors, usage, model: Some(self.cfg.model.clone()) })
    }
}
