//! Retrievers: the [`Retriever`] trait, a vector-store retriever, multi-query expansion and
//! contextual compression / reranking hooks.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::{Document, ExecutionContext, Filter, NexuraError, RerankModel, RerankRequest, Result};

use crate::index::VectorStoreIndex;

/// Anything that turns a query string into relevant documents.
#[async_trait]
pub trait Retriever: Send + Sync {
    /// Retrieve documents for `query`, most relevant first.
    async fn retrieve(&self, query: &str, ctx: &ExecutionContext) -> Result<Vec<Document>>;
}

#[async_trait]
impl<T: Retriever + ?Sized> Retriever for Arc<T> {
    async fn retrieve(&self, query: &str, ctx: &ExecutionContext) -> Result<Vec<Document>> {
        (**self).retrieve(query, ctx).await
    }
}

/// How a [`VectorStoreRetriever`] searches.
#[derive(Debug, Clone, PartialEq)]
pub enum SearchMode {
    /// Plain top-k similarity.
    Similarity,
    /// Maximal marginal relevance over `fetch_k` candidates.
    Mmr {
        /// Candidates fetched before re-ranking.
        fetch_k: usize,
        /// 1.0 = relevance only, 0.0 = diversity only.
        lambda_mult: f32,
    },
    /// Top-k similarity keeping only hits whose score (store convention: higher is better)
    /// is at least `threshold`.
    SimilarityScoreThreshold {
        /// Minimum score.
        threshold: f32,
    },
}

/// Retriever over a [`VectorStoreIndex`].
pub struct VectorStoreRetriever {
    index: Arc<VectorStoreIndex>,
    mode: SearchMode,
    k: usize,
    filter: Option<Filter>,
}

impl VectorStoreRetriever {
    /// Similarity retriever returning `k` documents.
    pub fn new(index: Arc<VectorStoreIndex>, k: usize) -> Self {
        Self { index, mode: SearchMode::Similarity, k, filter: None }
    }

    /// Choose the search mode.
    pub fn with_mode(mut self, mode: SearchMode) -> Self {
        self.mode = mode;
        self
    }

    /// Metadata filter applied to every search.
    pub fn with_filter(mut self, f: Filter) -> Self {
        self.filter = Some(f);
        self
    }
}

#[async_trait]
impl Retriever for VectorStoreRetriever {
    async fn retrieve(&self, query: &str, ctx: &ExecutionContext) -> Result<Vec<Document>> {
        match &self.mode {
            SearchMode::Similarity => self.index.similarity_search(query, self.k, self.filter.clone(), ctx).await,
            SearchMode::Mmr { fetch_k, lambda_mult } => {
                self.index.max_marginal_relevance_search(query, self.k, *fetch_k, *lambda_mult, self.filter.clone(), ctx).await
            }
            SearchMode::SimilarityScoreThreshold { threshold } => Ok(self
                .index
                .similarity_search_with_score(query, self.k, self.filter.clone(), ctx)
                .await?
                .into_iter()
                .filter(|(_, s)| s >= threshold)
                .map(|(d, _)| d)
                .collect()),
        }
    }
}

/// Identity key of a document for dedupe/fusion: its id when present, otherwise its content.
pub(crate) fn doc_key(d: &Document) -> String {
    match &d.id {
        Some(id) => format!("id:{id}"),
        None => format!("content:{}", d.page_content),
    }
}

/// Merge several result lists keeping the first occurrence of each document (by id, else by
/// content) and preserving order. Used by multi-query retrieval.
pub fn dedupe_documents(lists: Vec<Vec<Document>>) -> Vec<Document> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for d in lists.into_iter().flatten() {
        if seen.insert(doc_key(&d)) {
            out.push(d);
        }
    }
    out
}

/// Produces alternative phrasings of a query (typically backed by an LLM).
#[async_trait]
pub trait QueryExpander: Send + Sync {
    /// Return rewritten queries (not including the original).
    async fn expand(&self, query: &str, ctx: &ExecutionContext) -> Result<Vec<String>>;
}

/// Runs a base retriever for the original query plus each expansion and unions the results.
pub struct MultiQueryRetriever {
    base: Arc<dyn Retriever>,
    expander: Arc<dyn QueryExpander>,
    include_original: bool,
}

impl MultiQueryRetriever {
    /// New multi-query retriever; the original query is included by default.
    pub fn new(base: Arc<dyn Retriever>, expander: Arc<dyn QueryExpander>) -> Self {
        Self { base, expander, include_original: true }
    }

    /// Whether to also run the original query.
    pub fn include_original(mut self, yes: bool) -> Self {
        self.include_original = yes;
        self
    }
}

#[async_trait]
impl Retriever for MultiQueryRetriever {
    async fn retrieve(&self, query: &str, ctx: &ExecutionContext) -> Result<Vec<Document>> {
        let mut queries = Vec::new();
        if self.include_original {
            queries.push(query.to_string());
        }
        for q in self.expander.expand(query, ctx).await? {
            if !queries.contains(&q) {
                queries.push(q);
            }
        }
        let results = futures::future::try_join_all(queries.iter().map(|q| self.base.retrieve(q, ctx))).await?;
        Ok(dedupe_documents(results))
    }
}

/// Post-processes retrieved documents (filter, shorten, reorder).
#[async_trait]
pub trait DocumentCompressor: Send + Sync {
    /// Compress `docs` for `query`.
    async fn compress(&self, docs: Vec<Document>, query: &str, ctx: &ExecutionContext) -> Result<Vec<Document>>;
}

/// Scores documents against a query (e.g. a cross-encoder or a rerank API).
#[async_trait]
pub trait Reranker: Send + Sync {
    /// Return `(index into docs, score)` pairs; higher score is better. Indices may be a subset.
    async fn rerank(&self, query: &str, docs: &[Document], ctx: &ExecutionContext) -> Result<Vec<(usize, f32)>>;
}

/// Adapts any [`nexura_core::RerankModel`] (Cohere, Voyage, Jina, TEI, ...) to this crate's [`Reranker`].
pub struct ModelReranker {
    model: Arc<dyn RerankModel>,
}

impl ModelReranker {
    /// Wrap `model`.
    pub fn new(model: Arc<dyn RerankModel>) -> Self {
        Self { model }
    }
}

#[async_trait]
impl Reranker for ModelReranker {
    async fn rerank(&self, query: &str, docs: &[Document], ctx: &ExecutionContext) -> Result<Vec<(usize, f32)>> {
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        let request = RerankRequest::new(query, docs.iter().map(|d| d.page_content.clone()).collect());
        let result = self.model.rerank(request, ctx).await?;
        Ok(result.results.into_iter().map(|h| (h.index, h.relevance_score)).collect())
    }
}

/// [`DocumentCompressor`] that reorders by a [`Reranker`] and keeps the best `top_n`.
pub struct RerankCompressor {
    reranker: Arc<dyn Reranker>,
    top_n: usize,
}

impl RerankCompressor {
    /// Keep the `top_n` best documents.
    pub fn new(reranker: Arc<dyn Reranker>, top_n: usize) -> Self {
        Self { reranker, top_n }
    }
}

#[async_trait]
impl DocumentCompressor for RerankCompressor {
    async fn compress(&self, docs: Vec<Document>, query: &str, ctx: &ExecutionContext) -> Result<Vec<Document>> {
        if docs.is_empty() {
            return Ok(docs);
        }
        let mut scores = self.reranker.rerank(query, &docs, ctx).await?;
        if let Some((i, _)) = scores.iter().find(|(i, _)| *i >= docs.len()) {
            return Err(NexuraError::validation(format!("reranker returned out-of-range index {i}")));
        }
        scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(&b.0)));
        let mut seen = HashSet::new();
        Ok(scores.into_iter().filter(|(i, _)| seen.insert(*i)).take(self.top_n).map(|(i, _)| docs[i].clone()).collect())
    }
}

/// Retriever that passes a base retriever's results through a [`DocumentCompressor`].
pub struct ContextualCompressionRetriever {
    base: Arc<dyn Retriever>,
    compressor: Arc<dyn DocumentCompressor>,
}

impl ContextualCompressionRetriever {
    /// Wrap `base` with `compressor`.
    pub fn new(base: Arc<dyn Retriever>, compressor: Arc<dyn DocumentCompressor>) -> Self {
        Self { base, compressor }
    }
}

#[async_trait]
impl Retriever for ContextualCompressionRetriever {
    async fn retrieve(&self, query: &str, ctx: &ExecutionContext) -> Result<Vec<Document>> {
        let docs = self.base.retrieve(query, ctx).await?;
        self.compressor.compress(docs, query, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::test_support::KeywordEmbedder;
    use crate::memory::InMemoryVectorStore;

    async fn idx() -> Arc<VectorStoreIndex> {
        let i = Arc::new(VectorStoreIndex::new(
            Arc::new(InMemoryVectorStore::new()),
            Arc::new(KeywordEmbedder::new(&["cat", "dog"])),
            "r",
        ));
        i.add_texts(
            vec!["cat".into(), "cat".into(), "cat dog dog".into(), "dog".into()],
            None,
            Some(vec!["c1".into(), "c2".into(), "mix".into(), "d".into()]),
            &ExecutionContext::new(),
        )
        .await
        .unwrap();
        i
    }

    fn ids(d: &[Document]) -> Vec<String> {
        d.iter().map(|d| d.id.clone().unwrap_or_else(|| d.page_content.clone())).collect()
    }

    #[tokio::test]
    async fn modes() {
        let ctx = ExecutionContext::new();
        let i = idx().await;
        let sim = VectorStoreRetriever::new(i.clone(), 2).retrieve("cat", &ctx).await.unwrap();
        assert_eq!(ids(&sim), vec!["c1", "c2"]);
        let mmr = VectorStoreRetriever::new(i.clone(), 2).with_mode(SearchMode::Mmr { fetch_k: 4, lambda_mult: 0.0 }).retrieve("cat", &ctx).await.unwrap();
        assert_ne!(ids(&mmr)[1], "c2");
        let thr = VectorStoreRetriever::new(i.clone(), 4)
            .with_mode(SearchMode::SimilarityScoreThreshold { threshold: 0.9 })
            .retrieve("cat", &ctx)
            .await
            .unwrap();
        assert_eq!(ids(&thr), vec!["c1", "c2"]);
        let filtered = VectorStoreRetriever::new(i, 4).with_filter(Filter::eq("nope", 1)).retrieve("cat", &ctx).await.unwrap();
        assert!(filtered.is_empty());
    }

    #[test]
    fn dedupe_by_id_then_content() {
        let a = Document::new("x").with_id("1");
        let a2 = Document::new("other").with_id("1");
        let b = Document::new("y");
        let b2 = Document::new("y");
        let out = dedupe_documents(vec![vec![a.clone(), b.clone()], vec![b2, a2, Document::new("z")]]);
        assert_eq!(out.iter().map(|d| d.page_content.as_str()).collect::<Vec<_>>(), vec!["x", "y", "z"]);
    }

    struct Expander;
    #[async_trait]
    impl QueryExpander for Expander {
        async fn expand(&self, _q: &str, _c: &ExecutionContext) -> Result<Vec<String>> {
            Ok(vec!["dog".into(), "cat".into()])
        }
    }

    #[tokio::test]
    async fn multi_query_unions_and_dedupes() {
        let ctx = ExecutionContext::new();
        let base: Arc<dyn Retriever> = Arc::new(VectorStoreRetriever::new(idx().await, 1));
        let mq = MultiQueryRetriever::new(base.clone(), Arc::new(Expander));
        let r = mq.retrieve("cat", &ctx).await.unwrap();
        assert_eq!(ids(&r), vec!["c1", "d"]); // "cat" duplicate query is dropped; c1 deduped
        let no_orig = MultiQueryRetriever::new(base, Arc::new(Expander)).include_original(false);
        assert_eq!(ids(&no_orig.retrieve("zzz", &ctx).await.unwrap()), vec!["d", "c1"]);
    }

    struct LenReranker;
    #[async_trait]
    impl Reranker for LenReranker {
        async fn rerank(&self, _q: &str, docs: &[Document], _c: &ExecutionContext) -> Result<Vec<(usize, f32)>> {
            Ok(docs.iter().enumerate().map(|(i, d)| (i, d.page_content.len() as f32)).collect())
        }
    }

    struct BadReranker;
    #[async_trait]
    impl Reranker for BadReranker {
        async fn rerank(&self, _q: &str, _d: &[Document], _c: &ExecutionContext) -> Result<Vec<(usize, f32)>> {
            Ok(vec![(99, 1.0)])
        }
    }

    #[tokio::test]
    async fn compression_with_reranker() {
        let ctx = ExecutionContext::new();
        let base: Arc<dyn Retriever> = Arc::new(VectorStoreRetriever::new(idx().await, 4));
        let r = ContextualCompressionRetriever::new(base.clone(), Arc::new(RerankCompressor::new(Arc::new(LenReranker), 2)));
        assert_eq!(ids(&r.retrieve("cat", &ctx).await.unwrap())[0], "mix");
        assert_eq!(r.retrieve("cat", &ctx).await.unwrap().len(), 2);
        let bad = ContextualCompressionRetriever::new(base, Arc::new(RerankCompressor::new(Arc::new(BadReranker), 2)));
        assert!(bad.retrieve("cat", &ctx).await.is_err());
    }

    struct FakeModel;
    #[async_trait]
    impl RerankModel for FakeModel {
        fn model_id(&self) -> &str {
            "fake:rerank"
        }
        async fn rerank(&self, request: RerankRequest, _ctx: &ExecutionContext) -> Result<nexura_core::RerankResult> {
            assert_eq!(request.query, "cat");
            assert!(request.top_n.is_none());
            let hits = request
                .documents
                .iter()
                .enumerate()
                .map(|(i, d)| nexura_core::RerankHit { index: i, relevance_score: d.len() as f32, document: None })
                .collect();
            Ok(nexura_core::RerankResult { results: hits, ..Default::default() }.normalize(request.documents.len(), None))
        }
    }

    #[tokio::test]
    async fn model_reranker_adapts_core_rerank_model() {
        let ctx = ExecutionContext::new();
        let docs = vec![Document::new("a"), Document::new("longest"), Document::new("mid")];
        let rr = ModelReranker::new(Arc::new(FakeModel));
        let scores = rr.rerank("cat", &docs, &ctx).await.unwrap();
        assert_eq!(scores, vec![(1, 7.0), (2, 3.0), (0, 1.0)]);
        assert!(rr.rerank("cat", &[], &ctx).await.unwrap().is_empty());

        let base: Arc<dyn Retriever> = Arc::new(VectorStoreRetriever::new(idx().await, 4));
        let r = ContextualCompressionRetriever::new(base, Arc::new(RerankCompressor::new(Arc::new(ModelReranker::new(Arc::new(FakeModel))), 2)));
        let out = r.retrieve("cat", &ctx).await.unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(ids(&out)[0], "mix");
    }
}
