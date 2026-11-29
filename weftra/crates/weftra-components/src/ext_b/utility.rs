//! `LangChainFakeEmbeddings`, `TextEmbedderComponent`, `EmbeddingSimilarityComponent`,
//! `HuggingFaceInferenceAPIEmbeddings` (TEI) and the rerankers `CohereRerank` / `NvidiaRerankComponent`.

use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::{EmbedPurpose, EmbeddingModel, RerankModel, RerankRequest};
use weftra_core::value::Data;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use nexura_llm::ProviderOptions;
use serde_json::{json, Map, Value};

use crate::options::BuiltinOptions;
use crate::util::*;

fn embeddings_output() -> OutputDef {
    OutputDef::new("embeddings", "Embeddings", &["Embeddings"]).method("build_embeddings").no_tool()
}

/// `LangChainFakeEmbeddings`: deterministic offline embeddings of `dimensions` (default 5).
pub struct FakeEmbeddingsComponent {
    opts: BuiltinOptions,
}

impl FakeEmbeddingsComponent {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for FakeEmbeddingsComponent {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("LangChainFakeEmbeddings", "Fake Embeddings", "langchain_utilities")
            .icon("LangChain")
            .description("Generate fake embeddings, useful for initial testing and connecting components.")
            .input(InputSpec::int("dimensions", "Dimensions").value(json!(5)).info("The number of dimensions the resulting output embeddings should have."))
            .output(embeddings_output())
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let d = int_opt(ctx, "dimensions")?.filter(|d| *d > 0).unwrap_or(5);
        let e = self.opts.models.init_embedding_model("fake:fake-embedding", &ProviderOptions::new().extra("dimensions", json!(d))).map_err(nx)?;
        Ok(FlowValue::Embeddings(e))
    }
}

/// `TextEmbedderComponent` (legacy): embeds a message into `Data{text, embeddings}`.
pub struct TextEmbedder;

#[async_trait]
impl Component for TextEmbedder {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("TextEmbedderComponent", "Text Embedder", "embeddings")
            .icon("binary")
            .description("Generate embeddings for a given message using the specified embedding model.")
            .legacy()
            .input(InputSpec::handle("embedding_model", "Embedding Model", &["Embeddings"]).required().info("The embedding model to use for generating embeddings."))
            .input(InputSpec::message("message", "Message").required().info("The message to generate embeddings for."))
            .output(OutputDef::new("embeddings", "Embedding Data", &["Data", "JSON"]).method("generate_embeddings"))
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let fail = |msg: String| {
            let mut m = Map::new();
            m.insert("text".into(), json!(""));
            m.insert("embeddings".into(), json!([]));
            m.insert("error".into(), json!(msg.clone()));
            ctx.set_status(json!({"error": msg}));
            Ok(FlowValue::Data(Data::from_map(m)))
        };
        let Some(FlowValue::Embeddings(model)) = ctx.input("embedding_model") else {
            return fail("Invalid or incompatible embedding model".into());
        };
        let text = ctx.input("message").map(FlowValue::to_text).transpose()?.unwrap_or_default();
        if text.is_empty() {
            return fail("No text content found in message".into());
        }
        match model.embed(std::slice::from_ref(&text), EmbedPurpose::Document, &exec_ctx(ctx)).await {
            Ok(r) => match r.vectors.into_iter().next() {
                Some(v) => {
                    let mut m = Map::new();
                    m.insert("text".into(), json!(text));
                    m.insert("embeddings".into(), json!(v));
                    ctx.set_status(json!({"text": text}));
                    Ok(FlowValue::Data(Data::from_map(m)))
                }
                None => fail("Invalid embeddings generated".into()),
            },
            Err(e) => fail(e.to_string()),
        }
    }
}

/// `EmbeddingSimilarityComponent` (legacy): cosine / euclidean / manhattan over two embedding vectors.
pub struct EmbeddingSimilarity;

fn vector_of(d: &Data) -> Vec<f64> {
    d.data.get("embeddings").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_f64).collect()).unwrap_or_default()
}

#[async_trait]
impl Component for EmbeddingSimilarity {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("EmbeddingSimilarityComponent", "Embedding Similarity", "embeddings")
            .icon("equal")
            .description("Compute selected form of similarity between two embedding vectors.")
            .legacy()
            .input(InputSpec::data("embedding_vectors", "Embedding Vectors").list().required().info("A list containing exactly two data objects with embedding vectors to compare."))
            .input(InputSpec::dropdown("similarity_metric", "Similarity Metric", &["Cosine Similarity", "Euclidean Distance", "Manhattan Distance"]).value(json!("Cosine Similarity")).info("Select the similarity metric to use."))
            .output(OutputDef::new("similarity_data", "Similarity Data", &["Data", "JSON"]).method("compute_similarity"))
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let items = input_data_items(ctx, "embedding_vectors")?;
        if items.len() != 2 {
            return Err(ComponentError::build("Exactly two embedding vectors are required."));
        }
        let (a, b) = (vector_of(&items[0]), vector_of(&items[1]));
        let score = if a.len() != b.len() {
            json!({"error": "Embeddings must have the same dimensions."})
        } else {
            match opt(ctx, "similarity_metric")?.as_deref().unwrap_or("Cosine Similarity") {
                "Euclidean Distance" => json!({"euclidean_distance": a.iter().zip(&b).map(|(x, y)| (x - y) * (x - y)).sum::<f64>().sqrt()}),
                "Manhattan Distance" => json!({"manhattan_distance": a.iter().zip(&b).map(|(x, y)| (x - y).abs()).sum::<f64>()}),
                _ => {
                    let dot: f64 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
                    let (na, nb) = (a.iter().map(|x| x * x).sum::<f64>().sqrt(), b.iter().map(|x| x * x).sum::<f64>().sqrt());
                    json!({"cosine_similarity": if na == 0.0 || nb == 0.0 { 0.0 } else { dot / (na * nb) }})
                }
            }
        };
        let mut m = Map::new();
        m.insert("embedding_1".into(), items[0].data.get("embeddings").cloned().unwrap_or(Value::Null));
        m.insert("embedding_2".into(), items[1].data.get("embeddings").cloned().unwrap_or(Value::Null));
        m.insert("similarity_score".into(), score);
        let mut d = Data::from_map(m);
        d.text_key = "similarity_score".into();
        Ok(FlowValue::Data(d))
    }
}

/// `HuggingFaceInferenceAPIEmbeddings`: a Text Embeddings Inference server (`inference_endpoint` is its base URL);
/// the legacy `api-inference.huggingface.co/models/` default goes through the HF Inference feature-extraction pipeline.
pub struct HuggingFaceInferenceEmbeddings {
    opts: BuiltinOptions,
}

impl HuggingFaceInferenceEmbeddings {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for HuggingFaceInferenceEmbeddings {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("HuggingFaceInferenceAPIEmbeddings", "Hugging Face Embeddings Inference", "huggingface")
            .icon("HuggingFace")
            .description("Generate embeddings using Hugging Face Text Embeddings Inference (TEI)")
            .input(InputSpec::secret("api_key", "HuggingFace API Key").info("Required for non-local inference endpoints. Local inference does not require an API Key."))
            .input(InputSpec::message_text("inference_endpoint", "Inference Endpoint").required().value(json!("https://api-inference.huggingface.co/models/")).info("Custom inference endpoint URL."))
            .input(InputSpec::message_text("model_name", "Model Name").required().value(json!("BAAI/bge-large-en-v1.5")).info("The name of the model to use for text embeddings."))
            .output(embeddings_output())
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let model = opt(ctx, "model_name")?.unwrap_or_default();
        if let Some(r) = self.opts.override_embeddings(ctx, &model) {
            return Ok(FlowValue::Embeddings(r?));
        }
        build_hf(&self.opts, ctx, model)
    }
}

#[cfg(feature = "hf-embeddings")]
fn build_hf(opts: &BuiltinOptions, ctx: &ComponentContext, model: String) -> Result<FlowValue, ComponentError> {
    use nexura_embeddings::{HfInferenceConfig, HfInferenceEmbeddings, TeiConfig, TeiEmbeddings};
    let endpoint = opt(ctx, "inference_endpoint")?.ok_or_else(|| ComponentError::build("Inference Endpoint is required"))?;
    let key = secret_opt(ctx, "api_key");
    let tr = opts.transport_or_default();
    let e: Arc<dyn EmbeddingModel> = if endpoint.trim_end_matches('/') == "https://api-inference.huggingface.co/models" {
        if model.is_empty() {
            return Err(ComponentError::build("Model Name is required"));
        }
        let mut b = HfInferenceConfig::builder(model).no_env().transport(tr);
        if let Some(k) = key {
            b = b.api_key(k);
        }
        Arc::new(HfInferenceEmbeddings::new(b.build().map_err(nx)?))
    } else {
        let mut b = TeiConfig::builder(if model.is_empty() { "tei".to_owned() } else { model }).no_env().base_url(endpoint).transport(tr);
        if let Some(k) = key {
            b = b.api_key(k);
        }
        Arc::new(TeiEmbeddings::new(b.build().map_err(nx)?))
    };
    Ok(FlowValue::Embeddings(e))
}

#[cfg(not(feature = "hf-embeddings"))]
fn build_hf(_opts: &BuiltinOptions, _ctx: &ComponentContext, _model: String) -> Result<FlowValue, ComponentError> {
    Err(ComponentError::build("Hugging Face embeddings are not compiled in (enable the `hf-embeddings` feature)"))
}

// ---------------------------------------------------------------------------------------------
// Rerankers
// ---------------------------------------------------------------------------------------------

/// Which reranker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RerankKind {
    /// `CohereRerank`.
    Cohere,
    /// `NvidiaRerankComponent`.
    Nvidia,
}

/// A reranker component (Langflow `LCCompressorComponent`).
pub struct Reranker {
    opts: BuiltinOptions,
    kind: RerankKind,
}

impl Reranker {
    /// Create the component of `kind`.
    pub fn new(opts: BuiltinOptions, kind: RerankKind) -> Self {
        Self { opts, kind }
    }

    fn model(&self, ctx: &ComponentContext) -> Result<Arc<dyn RerankModel>, ComponentError> {
        match self.kind {
            RerankKind::Cohere => build_cohere_rerank(&self.opts, ctx),
            RerankKind::Nvidia => build_nvidia_rerank(&self.opts, ctx),
        }
    }
}

#[cfg(feature = "cohere")]
fn build_cohere_rerank(opts: &BuiltinOptions, ctx: &ComponentContext) -> Result<Arc<dyn RerankModel>, ComponentError> {
    let key = secret_opt(ctx, "api_key").ok_or_else(|| ComponentError::build("Cohere API Key is required"))?;
    let model = opt(ctx, "model")?.unwrap_or_else(|| "rerank-english-v3.0".to_owned());
    let cfg = nexura_cohere::CohereConfig::builder(model).no_env().api_key(key).transport(opts.transport_or_default()).build().map_err(nx)?;
    Ok(Arc::new(nexura_cohere::CohereRerank::new(cfg)))
}

#[cfg(not(feature = "cohere"))]
fn build_cohere_rerank(_opts: &BuiltinOptions, _ctx: &ComponentContext) -> Result<Arc<dyn RerankModel>, ComponentError> {
    Err(ComponentError::build("Cohere support is not compiled in (enable the `cohere` feature)"))
}

#[cfg(feature = "nvidia")]
fn build_nvidia_rerank(opts: &BuiltinOptions, ctx: &ComponentContext) -> Result<Arc<dyn RerankModel>, ComponentError> {
    let model = opt(ctx, "model")?.unwrap_or_else(|| "nv-rerank-qa-mistral-4b:1".to_owned());
    let mut b = nexura_embeddings::NimConfig::rerank_builder(model).no_env().transport(opts.transport_or_default());
    if let Some(k) = secret_opt(ctx, "api_key") {
        b = b.api_key(k);
    }
    // the template default is the chat endpoint; reranking then uses the hosted retrieval API of the crate default
    if let Some(u) = opt(ctx, "base_url")?.filter(|u| u.trim_end_matches('/') != "https://integrate.api.nvidia.com/v1") {
        b = b.base_url(u);
    }
    Ok(Arc::new(nexura_embeddings::NimRerank::new(b.build().map_err(nx)?)))
}

#[cfg(not(feature = "nvidia"))]
fn build_nvidia_rerank(_opts: &BuiltinOptions, _ctx: &ComponentContext) -> Result<Arc<dyn RerankModel>, ComponentError> {
    Err(ComponentError::build("NVIDIA support is not compiled in (enable the `nvidia` feature)"))
}

#[async_trait]
impl Component for Reranker {
    fn template(&self) -> ComponentTemplate {
        let (key, display, desc, icon) = match self.kind {
            RerankKind::Cohere => ("CohereRerank", "Cohere Rerank", "Rerank documents using the Cohere API.", "Cohere"),
            RerankKind::Nvidia => ("NvidiaRerankComponent", "NVIDIA Rerank", "Rerank documents using the NVIDIA API.", "NVIDIA"),
        };
        let mut t = ComponentTemplate::new(key, display, if self.kind == RerankKind::Cohere { "cohere" } else { "nvidia" })
            .icon(icon)
            .description(desc)
            .input(InputSpec::new("search_query", "Search Query", InputKind::Multiline).tool_mode())
            .input(InputSpec::data("search_results", "Search Results").list().info("Search Results from a Vector Store."))
            .input(InputSpec::int("top_n", "Top N").value(json!(3)).advanced());
        t = match self.kind {
            RerankKind::Cohere => t
                .input(InputSpec::secret("api_key", "Cohere API Key"))
                .input(InputSpec::dropdown("model", "Model", &["rerank-english-v3.0", "rerank-multilingual-v3.0", "rerank-english-v2.0", "rerank-multilingual-v2.0"]).value(json!("rerank-english-v3.0"))),
            RerankKind::Nvidia => t
                .input(InputSpec::secret("api_key", "NVIDIA API Key"))
                .input(InputSpec::str("base_url", "Base URL").value(json!("https://integrate.api.nvidia.com/v1")).real_time_refresh().info("The base URL of the NVIDIA API. Defaults to https://integrate.api.nvidia.com/v1."))
                .input(InputSpec::dropdown("model", "Model", &["nv-rerank-qa-mistral-4b:1"]).value(json!("nv-rerank-qa-mistral-4b:1"))),
        };
        t.output(OutputDef::new("reranked_documents", "Reranked Documents", &["Data", "JSON"]).method("compress_documents"))
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let items = input_data_items(ctx, "search_results")?;
        let query = opt(ctx, "search_query")?.unwrap_or_default();
        if items.is_empty() || query.is_empty() {
            return Ok(FlowValue::List(vec![]));
        }
        let model = self.model(ctx)?;
        let top_n = int_or(ctx, "top_n", 3)?.max(1) as usize;
        let docs: Vec<String> = items.iter().map(Data::get_text).collect();
        let res = model.rerank(RerankRequest::new(query, docs).with_top_n(top_n), &exec_ctx(ctx)).await.map_err(nx)?;
        let out = res
            .results
            .into_iter()
            .filter_map(|h| {
                let mut d = items.get(h.index)?.clone();
                d.data.insert("relevance_score".into(), json!(h.relevance_score));
                Some(FlowValue::Data(d))
            })
            .collect();
        Ok(FlowValue::List(out))
    }
}
