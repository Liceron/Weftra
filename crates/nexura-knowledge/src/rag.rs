//! The RAG pipeline: query rewrite, hybrid retrieval, rerank hook, token-budgeted context with
//! citation markers, and grounded answer generation.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::{ChatModel, ExecutionContext, Filter, GenerationRequest, Message, NexuraError, RerankModel, RerankRequest, Result, Usage};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::kb::KnowledgeBase;
use crate::search::SearchRequest;
use crate::tokens::{HeuristicTokenEstimator, TokenEstimator};

/// Text returned as context when nothing was retrieved.
pub const NO_EVIDENCE_CONTEXT: &str = "No relevant source documents were retrieved.";
/// Answer returned when nothing was retrieved.
pub const NO_EVIDENCE_ANSWER: &str = "No relevant documents found to answer the query.";
/// System prompt of the answer call.
pub const SYSTEM_PROMPT: &str = "You are an accurate, citation-backed knowledge assistant. Answer the user query strictly using the provided \
reference sources. Cite your sources using bracketed citations such as [1] or [2] when stating facts. If the reference sources do not contain \
the answer, state that explicitly.";
const REWRITE_PROMPT: &str = "Rewrite the user's question as a concise, self-contained search query for a knowledge base. \
Keep names, numbers and technical terms. Reply with the query only.";

/// A retrieval request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagQuery {
    /// User question.
    pub query: String,
    /// Workspace id.
    pub workspace_id: String,
    /// Collection id.
    pub collection_id: String,
    /// Items to keep (default 5).
    pub top_k: usize,
    /// RRF weight of the vector ranker (default 0.7).
    pub dense_weight: f64,
    /// RRF weight of the keyword ranker (default 0.3).
    pub lexical_weight: f64,
    /// Metadata filter.
    #[serde(default)]
    pub filter: Option<Filter>,
    /// Run the configured reranker.
    pub rerank: bool,
    /// Token budget of the assembled context (default 2000).
    pub max_context_tokens: usize,
    /// Only these documents may enter the context.
    #[serde(default)]
    pub allowed_document_ids: Option<Vec<String>>,
    /// Items scoring below this are dropped from the context (default 0).
    pub min_score_threshold: f64,
}

impl RagQuery {
    /// Query with the Python defaults.
    pub fn new(workspace_id: impl Into<String>, collection_id: impl Into<String>, query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            workspace_id: workspace_id.into(),
            collection_id: collection_id.into(),
            top_k: 5,
            dense_weight: 0.7,
            lexical_weight: 0.3,
            filter: None,
            rerank: false,
            max_context_tokens: 2000,
            allowed_document_ids: None,
            min_score_threshold: 0.0,
        }
    }
}

/// A retrieved chunk flowing through rerank and packing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrievedItem {
    /// Chunk id.
    pub chunk_id: String,
    /// Document id.
    pub document_id: String,
    /// Origin shown to the model (document title).
    pub origin: String,
    /// Source URI.
    pub source_uri: Option<String>,
    /// Chunk position.
    pub chunk_index: usize,
    /// Chunk text.
    pub text: String,
    /// Start offset (code points).
    pub start_char: usize,
    /// End offset (code points).
    pub end_char: usize,
    /// First page when known.
    pub page_start: Option<u32>,
    /// Last page when known.
    pub page_end: Option<u32>,
    /// Current score (fused, or reranked).
    pub score: f64,
    /// Fused hybrid score before reranking.
    pub fused_score: f64,
    /// Reranker boost, if reranked.
    pub rerank_score: Option<f64>,
    /// Chunk metadata (`headings`, caller metadata, `is_deleted`).
    #[serde(default)]
    pub metadata: Map<String, Value>,
}

/// Citation of a packed context item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagCitation {
    /// `[n]`.
    pub citation_id: String,
    /// Document id.
    pub document_id: String,
    /// Document title.
    pub origin: String,
    /// Chunk id.
    pub chunk_id: String,
    /// Source URI.
    pub source_uri: Option<String>,
    /// First page when known.
    pub page_start: Option<u32>,
    /// Last page when known.
    pub page_end: Option<u32>,
    /// Start offset (code points).
    pub start_char: usize,
    /// End offset (code points).
    pub end_char: usize,
    /// First 200 characters of the chunk.
    pub snippet: String,
    /// Score.
    pub score: f64,
}

/// Context ready for a prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PackedContext {
    /// Items that fit the budget, in citation order.
    pub items: Vec<RetrievedItem>,
    /// One citation per item.
    pub citations: Vec<RagCitation>,
    /// Prompt text with `[n]` markers.
    pub formatted_context: String,
    /// Estimated tokens of the context.
    pub total_tokens: usize,
    /// Anything was packed.
    pub has_sufficient_evidence: bool,
    /// Later items were left out to respect the budget.
    pub truncated: bool,
}

/// Packs items into a token-bounded context.
pub struct ContextPacker {
    estimator: Arc<dyn TokenEstimator>,
}

impl Default for ContextPacker {
    fn default() -> Self {
        Self { estimator: Arc::new(HeuristicTokenEstimator) }
    }
}

impl ContextPacker {
    /// Use a custom estimator.
    pub fn new(estimator: Arc<dyn TokenEstimator>) -> Self {
        Self { estimator }
    }

    /// Drop deleted / non-allowed / low-score items, then add blocks
    /// `"[i] Source: {origin} (Page p | Pages a..b)\nContent: {text}\n"` after the header
    /// `"=== Reference Sources & Evidence ===\n"` until the budget is hit. The first block not
    /// fitting is an error (`CONTEXT_BUDGET_EXCEEDED`); later overflow sets `truncated`. The page
    /// part is omitted for chunks without page information.
    pub fn pack(&self, items: &[RetrievedItem], max_context_tokens: usize, allowed_document_ids: Option<&[String]>, min_score_threshold: f64) -> Result<PackedContext> {
        let allowed: Option<HashSet<&str>> = allowed_document_ids.map(|a| a.iter().map(String::as_str).collect());
        let eligible: Vec<&RetrievedItem> = items
            .iter()
            .filter(|it| !it.metadata.get("is_deleted").and_then(Value::as_bool).unwrap_or(false))
            .filter(|it| allowed.as_ref().is_none_or(|a| a.contains(it.document_id.as_str())))
            .filter(|it| it.score >= min_score_threshold)
            .collect();
        if eligible.is_empty() {
            return Ok(PackedContext {
                items: Vec::new(),
                citations: Vec::new(),
                formatted_context: NO_EVIDENCE_CONTEXT.into(),
                total_tokens: 0,
                has_sufficient_evidence: false,
                truncated: false,
            });
        }
        let header = "=== Reference Sources & Evidence ===\n";
        let mut tokens = self.estimator.estimate_tokens(header);
        let (mut packed, mut citations, mut blocks) = (Vec::new(), Vec::new(), Vec::new());
        let mut truncated = false;
        for (idx, it) in eligible.iter().enumerate() {
            let cid = format!("[{}]", idx + 1);
            let page = page_label(it.page_start, it.page_end).map(|p| format!(" ({p})")).unwrap_or_default();
            let block = format!("{cid} Source: {}{page}\nContent: {}\n", it.origin, it.text);
            let bt = self.estimator.estimate_tokens(&block);
            if tokens + bt > max_context_tokens {
                if packed.is_empty() {
                    return Err(NexuraError::validation(format!(
                        "CONTEXT_BUDGET_EXCEEDED: the first source needs {} tokens, the budget is {max_context_tokens}",
                        tokens + bt
                    )));
                }
                truncated = true;
                break;
            }
            tokens += bt;
            blocks.push(block);
            packed.push((*it).clone());
            citations.push(RagCitation {
                citation_id: cid,
                document_id: it.document_id.clone(),
                origin: it.origin.clone(),
                chunk_id: it.chunk_id.clone(),
                source_uri: it.source_uri.clone(),
                page_start: it.page_start,
                page_end: it.page_end,
                start_char: it.start_char,
                end_char: it.end_char,
                snippet: it.text.chars().take(200).collect(),
                score: it.score,
            });
        }
        Ok(PackedContext {
            items: packed,
            citations,
            formatted_context: format!("{header}\n{}", blocks.join("\n")),
            total_tokens: tokens,
            has_sufficient_evidence: true,
            truncated,
        })
    }
}

fn page_label(start: Option<u32>, end: Option<u32>) -> Option<String> {
    match (start, end) {
        (Some(s), Some(e)) if s == e => Some(format!("Page {s}")),
        (Some(s), Some(e)) => Some(format!("Pages {s}..{e}")),
        (Some(s), None) | (None, Some(s)) => Some(format!("Page {s}")),
        (None, None) => None,
    }
}

/// Reorders retrieved items for a query (cross-encoder, LLM judge, heuristics, ...).
#[async_trait]
pub trait Reranker: Send + Sync {
    /// Return the items best first with updated `score` (and optionally `rerank_score`).
    async fn rerank(&self, query: &str, items: Vec<RetrievedItem>, ctx: &ExecutionContext) -> Result<Vec<RetrievedItem>>;
}

/// Adapts any [`nexura_core::RerankModel`] (Cohere, Voyage, Jina, TEI, ...) to this crate's [`Reranker`].
///
/// Items come back best first with `score` and `rerank_score` set to the provider's relevance score;
/// `fused_score` is left untouched. Items the provider did not return (when a `top_n` cap is set)
/// are dropped.
pub struct ModelReranker {
    model: Arc<dyn RerankModel>,
    top_n: Option<usize>,
}

impl ModelReranker {
    /// Wrap `model`, returning every item.
    pub fn new(model: Arc<dyn RerankModel>) -> Self {
        Self { model, top_n: None }
    }

    /// Keep only the best `n` items.
    pub fn with_top_n(mut self, n: usize) -> Self {
        self.top_n = Some(n);
        self
    }
}

#[async_trait]
impl Reranker for ModelReranker {
    async fn rerank(&self, query: &str, items: Vec<RetrievedItem>, ctx: &ExecutionContext) -> Result<Vec<RetrievedItem>> {
        if items.is_empty() {
            return Ok(items);
        }
        let mut request = RerankRequest::new(query, items.iter().map(|i| i.text.clone()).collect());
        request.top_n = self.top_n;
        let result = self.model.rerank(request, ctx).await?;
        let mut slots: Vec<Option<RetrievedItem>> = items.into_iter().map(Some).collect();
        let mut out = Vec::with_capacity(slots.len());
        for hit in result.results {
            if let Some(mut item) = slots.get_mut(hit.index).and_then(Option::take) {
                let s = f64::from(hit.relevance_score);
                item.rerank_score = Some(s);
                item.score = s;
                out.push(item);
            }
        }
        Ok(out)
    }
}

/// What to do when the reranker fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RerankFailurePolicy {
    /// Keep the fused order (Python default).
    #[default]
    Fallback,
    /// Fail the query with `RERANKER_FAILURE`.
    Raise,
}

/// Lexical overlap reranker (port of Python `HeuristicReranker`):
/// `boost = overlap + phrase_boost * phrase_in_text + 0.2 * query_in_heading`,
/// `score = round6(0.5 * fused + 0.5 * min(1, boost))`.
pub struct HeuristicReranker {
    phrase_boost: f64,
    word: Regex,
}

impl HeuristicReranker {
    /// Phrase boost default is 0.3.
    pub fn new(phrase_boost: f64) -> Self {
        Self { phrase_boost, word: Regex::new(r"\w+").expect("static regex") }
    }
}

impl Default for HeuristicReranker {
    fn default() -> Self {
        Self::new(0.3)
    }
}

fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

#[async_trait]
impl Reranker for HeuristicReranker {
    async fn rerank(&self, query: &str, items: Vec<RetrievedItem>, _ctx: &ExecutionContext) -> Result<Vec<RetrievedItem>> {
        let q = query.to_lowercase();
        let qwords: HashSet<&str> = self.word.find_iter(&q).map(|m| m.as_str()).collect();
        let clean = q.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut out: Vec<RetrievedItem> = items
            .into_iter()
            .map(|mut it| {
                let text = it.text.to_lowercase();
                let iwords: HashSet<&str> = self.word.find_iter(&text).map(|m| m.as_str()).collect();
                let overlap = qwords.intersection(&iwords).count() as f64 / qwords.len().max(1) as f64;
                let phrase = if !clean.is_empty() && text.contains(&clean) { 1.0 } else { 0.0 };
                let heading = match it.metadata.get("headings").and_then(Value::as_array) {
                    Some(hs) if hs.iter().any(|h| h.as_str().is_some_and(|h| h.to_lowercase().contains(&clean))) => 0.2,
                    _ => 0.0,
                };
                let boost = overlap + self.phrase_boost * phrase + heading;
                it.rerank_score = Some(round6(boost));
                it.score = round6(0.5 * it.fused_score + 0.5 * boost.min(1.0));
                it
            })
            .collect();
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        Ok(out)
    }
}

/// Result of [`RagPipeline::answer`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagAnswer {
    /// The user's question.
    pub query: String,
    /// The query used for retrieval when it was rewritten.
    pub rewritten_query: Option<String>,
    /// Answer text with `[n]` markers.
    pub answer: String,
    /// The context the answer was grounded in.
    pub context: PackedContext,
    /// Markers (`[n]`) the answer used that exist in the context, in order of appearance.
    pub cited: Vec<String>,
    /// Markers the answer used that do not exist in the context.
    pub unknown_citations: Vec<String>,
    /// Answer model usage.
    pub usage: Option<Usage>,
}

/// Query to cited answer: rewrite, retrieve, rerank, pack, generate.
pub struct RagPipeline {
    kb: Arc<KnowledgeBase>,
    chat: Option<Arc<dyn ChatModel>>,
    rewriter: Option<Arc<dyn ChatModel>>,
    reranker: Option<Arc<dyn Reranker>>,
    rerank_policy: RerankFailurePolicy,
    packer: ContextPacker,
    marker: Regex,
}

impl RagPipeline {
    /// Retrieval-only pipeline (answers are extractive until a chat model is set).
    pub fn new(kb: Arc<KnowledgeBase>) -> Self {
        Self {
            kb,
            chat: None,
            rewriter: None,
            reranker: None,
            rerank_policy: RerankFailurePolicy::default(),
            packer: ContextPacker::default(),
            marker: Regex::new(r"\[(\d+)\]").expect("static regex"),
        }
    }

    /// Model that writes the answer.
    pub fn with_chat_model(mut self, chat: Arc<dyn ChatModel>) -> Self {
        self.chat = Some(chat);
        self
    }

    /// Model that rewrites the query before retrieval.
    pub fn with_query_rewriter(mut self, model: Arc<dyn ChatModel>) -> Self {
        self.rewriter = Some(model);
        self
    }

    /// Reranker run when [`RagQuery::rerank`] is set.
    pub fn with_reranker(mut self, reranker: Arc<dyn Reranker>) -> Self {
        self.reranker = Some(reranker);
        self
    }

    /// Reranker failure policy.
    pub fn with_rerank_failure_policy(mut self, policy: RerankFailurePolicy) -> Self {
        self.rerank_policy = policy;
        self
    }

    /// Token estimator for context budgeting.
    pub fn with_token_estimator(mut self, estimator: Arc<dyn TokenEstimator>) -> Self {
        self.packer = ContextPacker::new(estimator);
        self
    }

    /// The underlying knowledge base.
    pub fn knowledge_base(&self) -> &Arc<KnowledgeBase> {
        &self.kb
    }

    async fn rewrite(&self, query: &str, ctx: &ExecutionContext) -> Result<Option<String>> {
        let Some(model) = &self.rewriter else { return Ok(None) };
        let req = GenerationRequest::new(vec![Message::system(REWRITE_PROMPT), Message::user(query)]);
        match model.generate(req, ctx).await {
            Ok(r) => {
                let t = r.message.text().trim().trim_matches(|c| c == '"' || c == '\'').trim().to_string();
                Ok((!t.is_empty() && t != query).then_some(t))
            }
            Err(NexuraError::Cancelled) => Err(NexuraError::Cancelled),
            Err(_) => Ok(None), // a failed rewrite never blocks retrieval
        }
    }

    /// Retrieve, optionally rerank, and pack context. Returns the packed context and the
    /// rewritten query (if any).
    pub async fn retrieve(&self, q: &RagQuery, ctx: &ExecutionContext) -> Result<(PackedContext, Option<String>)> {
        let rewritten = self.rewrite(&q.query, ctx).await?;
        let search_text = rewritten.as_deref().unwrap_or(&q.query);
        let reranking = q.rerank && self.reranker.is_some();
        let fetch = if reranking { q.top_k.saturating_mul(2) } else { q.top_k };
        let mut req = SearchRequest::new(&q.workspace_id, &q.collection_id, search_text).with_top_k(fetch).with_weights(q.dense_weight, q.lexical_weight);
        req.filter = q.filter.clone();
        let hits = self.kb.search(&req, ctx).await?;
        let mut items: Vec<RetrievedItem> = hits
            .into_iter()
            .map(|h| RetrievedItem {
                chunk_id: h.chunk_id,
                document_id: h.document_id,
                origin: h.title,
                source_uri: h.citation.source_uri,
                chunk_index: h.chunk_index,
                text: h.text,
                start_char: h.citation.start_char,
                end_char: h.citation.end_char,
                page_start: h.citation.page_start,
                page_end: h.citation.page_end,
                score: h.score,
                fused_score: h.score,
                rerank_score: None,
                metadata: h.metadata,
            })
            .collect();
        if reranking {
            if let Some(rr) = &self.reranker {
                match rr.rerank(search_text, items.clone(), ctx).await {
                    Ok(r) => items = r,
                    Err(NexuraError::Cancelled) => return Err(NexuraError::Cancelled),
                    Err(e) if self.rerank_policy == RerankFailurePolicy::Raise => {
                        return Err(NexuraError::Other(format!("RERANKER_FAILURE: {e}")));
                    }
                    Err(_) => {}
                }
            }
            items.truncate(q.top_k);
        }
        let packed = self.packer.pack(&items, q.max_context_tokens, q.allowed_document_ids.as_deref(), q.min_score_threshold)?;
        Ok((packed, rewritten))
    }

    /// Full pipeline. Without evidence the fixed no-evidence answer is returned and the model is
    /// not called. Without a chat model the answer is extractive from the top source.
    pub async fn answer(&self, q: &RagQuery, ctx: &ExecutionContext) -> Result<RagAnswer> {
        let (context, rewritten_query) = self.retrieve(q, ctx).await?;
        let mut usage = None;
        let answer = if !context.has_sufficient_evidence {
            NO_EVIDENCE_ANSWER.to_string()
        } else if let Some(chat) = &self.chat {
            let user = format!("{}\n\nQuestion: {}\nAnswer:", context.formatted_context, q.query);
            let resp = chat.generate(GenerationRequest::new(vec![Message::system(SYSTEM_PROMPT), Message::user(user)]), ctx).await?;
            usage = resp.usage.clone();
            resp.message.text().to_string()
        } else {
            let top = &context.items[0];
            let page = page_label(top.page_start, top.page_end).map(|p| format!(" ({p})")).unwrap_or_default();
            format!("According to {}{page}, {} [1]", top.origin, top.text.trim())
        };
        let known: HashSet<&str> = context.citations.iter().map(|c| c.citation_id.as_str()).collect();
        let (mut cited, mut unknown) = (Vec::new(), Vec::new());
        for m in self.marker.find_iter(&answer) {
            let id = m.as_str().to_string();
            let bucket = if known.contains(id.as_str()) { &mut cited } else { &mut unknown };
            if !bucket.contains(&id) {
                bucket.push(id);
            }
        }
        Ok(RagAnswer { query: q.query.clone(), rewritten_query, answer, context, cited, unknown_citations: unknown, usage })
    }
}

#[cfg(test)]
mod model_reranker_tests {
    use super::*;
    use nexura_core::{RerankHit, RerankResult};

    fn item(id: &str, text: &str, fused: f64) -> RetrievedItem {
        RetrievedItem {
            chunk_id: id.into(),
            document_id: "d".into(),
            origin: "t".into(),
            source_uri: None,
            chunk_index: 0,
            text: text.into(),
            start_char: 0,
            end_char: text.len(),
            page_start: None,
            page_end: None,
            score: fused,
            fused_score: fused,
            rerank_score: None,
            metadata: Map::new(),
        }
    }

    /// Scores each document by its text length; honours `top_n`.
    struct LenModel;

    #[async_trait]
    impl RerankModel for LenModel {
        fn model_id(&self) -> &str {
            "fake:len"
        }
        async fn rerank(&self, request: RerankRequest, _ctx: &ExecutionContext) -> Result<RerankResult> {
            assert_eq!(request.query, "q");
            let hits = request.documents.iter().enumerate().map(|(i, d)| RerankHit { index: i, relevance_score: d.len() as f32, document: None }).collect();
            Ok(RerankResult { results: hits, ..Default::default() }.normalize(request.documents.len(), request.top_n))
        }
    }

    #[tokio::test]
    async fn adapter_reorders_and_sets_scores() {
        let ctx = ExecutionContext::new();
        let rr = ModelReranker::new(Arc::new(LenModel));
        let out = rr.rerank("q", vec![item("a", "x", 0.9), item("b", "xxxx", 0.1), item("c", "xx", 0.5)], &ctx).await.unwrap();
        assert_eq!(out.iter().map(|i| i.chunk_id.as_str()).collect::<Vec<_>>(), vec!["b", "c", "a"]);
        assert_eq!(out[0].score, 4.0);
        assert_eq!(out[0].rerank_score, Some(4.0));
        assert_eq!(out[0].fused_score, 0.1);
        assert!(rr.rerank("q", vec![], &ctx).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn adapter_top_n_drops_unreturned_items() {
        let ctx = ExecutionContext::new();
        let rr = ModelReranker::new(Arc::new(LenModel)).with_top_n(1);
        let out = rr.rerank("q", vec![item("a", "x", 0.9), item("b", "xxxx", 0.1)], &ctx).await.unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].chunk_id, "b");
    }

    #[tokio::test]
    async fn adapter_works_as_pipeline_reranker_object_and_propagates_errors() {
        struct Failing;
        #[async_trait]
        impl RerankModel for Failing {
            fn model_id(&self) -> &str {
                "fake:fail"
            }
            async fn rerank(&self, _r: RerankRequest, _c: &ExecutionContext) -> Result<RerankResult> {
                Err(NexuraError::other("boom"))
            }
        }
        let ctx = ExecutionContext::new();
        let as_dyn: Arc<dyn Reranker> = Arc::new(ModelReranker::new(Arc::new(Failing)));
        assert!(as_dyn.rerank("q", vec![item("a", "x", 0.9)], &ctx).await.is_err());
    }
}
