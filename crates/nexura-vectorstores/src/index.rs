//! LangChain-style high-level API over a [`VectorStore`] and an [`EmbeddingModel`].

use std::sync::Arc;

use nexura_core::{
    CollectionConfig, DistanceMetric, Document, EmbedPurpose, EmbeddingModel, ExecutionContext, Filter, NexuraError, Result,
    VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use futures::StreamExt;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::mmr::maximal_marginal_relevance;

/// Default number of texts embedded and upserted per request.
pub const DEFAULT_BATCH_SIZE: usize = 64;

/// Default number of embedding batches in flight at once during [`VectorStoreIndex::add_documents`].
pub const DEFAULT_MAX_CONCURRENCY: usize = 4;

/// Per-call options for [`VectorStoreIndex::add_documents`].
#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    /// Explicit ids, one per document (overrides everything else).
    pub ids: Option<Vec<String>>,
    /// When set, documents without an id get the deterministic id
    /// `uuid5(NAMESPACE_URL, "{source_id}:{position}")`, so re-ingesting the same source replaces
    /// its records instead of duplicating them.
    pub source_id: Option<String>,
}

/// A collection of embedded documents: the high-level entry point most applications use.
pub struct VectorStoreIndex {
    store: Arc<dyn VectorStore>,
    embedder: Arc<dyn EmbeddingModel>,
    collection: String,
    metric: DistanceMetric,
    batch_size: usize,
    max_concurrency: usize,
    ready_dims: Mutex<Option<usize>>,
}

impl std::fmt::Debug for VectorStoreIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VectorStoreIndex")
            .field("backend", &self.store.backend())
            .field("embedder", &self.embedder.model_id())
            .field("collection", &self.collection)
            .field("metric", &self.metric)
            .finish()
    }
}

impl VectorStoreIndex {
    /// Create an index over `collection`. The collection is created lazily (cosine metric by
    /// default) on first use, once the embedding dimension is known.
    pub fn new(store: Arc<dyn VectorStore>, embedder: Arc<dyn EmbeddingModel>, collection: impl Into<String>) -> Self {
        Self {
            store,
            embedder,
            collection: collection.into(),
            metric: DistanceMetric::Cosine,
            batch_size: DEFAULT_BATCH_SIZE,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            ready_dims: Mutex::new(None),
        }
    }

    /// Distance metric used when the collection is created.
    pub fn with_metric(mut self, metric: DistanceMetric) -> Self {
        self.metric = metric;
        self
    }

    /// Texts per embedding / upsert batch (minimum 1).
    pub fn with_batch_size(mut self, n: usize) -> Self {
        self.batch_size = n.max(1);
        self
    }

    /// Embedding batches requested concurrently while adding documents (minimum 1; default
    /// [`DEFAULT_MAX_CONCURRENCY`]). `1` embeds strictly one batch after another. The number of
    /// embedding calls and the texts in each call do not depend on this; results are consumed in
    /// input order and every upsert still runs one batch at a time, in order. If the embedder
    /// splits a batch into several requests with its own concurrency, the two limits multiply.
    pub fn with_max_concurrency(mut self, n: usize) -> Self {
        self.max_concurrency = n.max(1);
        self
    }

    /// The underlying store.
    pub fn store(&self) -> &Arc<dyn VectorStore> {
        &self.store
    }

    /// The collection name.
    pub fn collection(&self) -> &str {
        &self.collection
    }

    async fn ensure(&self, dims: usize) -> Result<()> {
        if *self.ready_dims.lock() == Some(dims) {
            return Ok(());
        }
        self.store
            .ensure_collection(&CollectionConfig { name: self.collection.clone(), dimensions: dims, metric: self.metric })
            .await?;
        *self.ready_dims.lock() = Some(dims);
        Ok(())
    }

    /// Embed `texts` as documents (batched) and return the vectors.
    async fn embed_batch(&self, texts: &[String], ctx: &ExecutionContext) -> Result<Vec<Vec<f32>>> {
        let r = self.embedder.embed(texts, EmbedPurpose::Document, ctx).await?;
        if r.vectors.len() != texts.len() {
            return Err(NexuraError::ProviderResponse {
                provider: self.embedder.model_id().to_string(),
                message: format!("expected {} embeddings, got {}", texts.len(), r.vectors.len()),
            });
        }
        Ok(r.vectors)
    }

    /// Embed and upsert documents. Returns the ids used, in input order.
    pub async fn add_documents(&self, docs: Vec<Document>, opts: AddOptions, ctx: &ExecutionContext) -> Result<Vec<String>> {
        if let Some(ids) = &opts.ids {
            if ids.len() != docs.len() {
                return Err(NexuraError::validation(format!("ids length {} != documents length {}", ids.len(), docs.len())));
            }
        }
        let mut all_ids = Vec::with_capacity(docs.len());
        for (i, d) in docs.iter().enumerate() {
            let id = if let Some(ids) = &opts.ids {
                ids[i].clone()
            } else if let Some(id) = &d.id {
                id.clone()
            } else if let Some(src) = &opts.source_id {
                Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("{src}:{i}").as_bytes()).to_string()
            } else {
                Uuid::new_v4().to_string()
            };
            all_ids.push(id);
        }
        // Embed up to `max_concurrency` batches at once; `buffered` yields them in input order,
        // so the collection is created from the first batch and upserts stay sequential.
        let ranges: Vec<(usize, usize)> =
            (0..docs.len()).step_by(self.batch_size).map(|start| (start, (start + self.batch_size).min(docs.len()))).collect();
        let docs_ref = &docs;
        let futs: Vec<_> = ranges
            .iter()
            .map(|&(start, end)| async move {
                ctx.check_cancelled()?;
                let texts: Vec<String> = docs_ref[start..end].iter().map(|d| d.page_content.clone()).collect();
                self.embed_batch(&texts, ctx).await
            })
            .collect();
        let mut embedded = futures::stream::iter(futs).buffered(self.max_concurrency);
        for &(start, end) in &ranges {
            ctx.check_cancelled()?;
            let vectors = embedded.next().await.ok_or_else(|| NexuraError::Other("embedding stream ended early".into()))??;
            if let Some(first) = vectors.first() {
                self.ensure(first.len()).await?;
            }
            let records: Vec<VectorRecord> = docs[start..end]
                .iter()
                .zip(vectors)
                .zip(&all_ids[start..end])
                .map(|((d, v), id)| VectorRecord {
                    id: id.clone(),
                    vector: v,
                    text: Some(d.page_content.clone()),
                    metadata: d.metadata.clone(),
                })
                .collect();
            self.store.upsert(&self.collection, records).await?;
        }
        Ok(all_ids)
    }

    /// Embed and upsert raw texts with optional per-text metadata and ids.
    pub async fn add_texts(
        &self,
        texts: Vec<String>,
        metadatas: Option<Vec<Map<String, Value>>>,
        ids: Option<Vec<String>>,
        ctx: &ExecutionContext,
    ) -> Result<Vec<String>> {
        if let Some(m) = &metadatas {
            if m.len() != texts.len() {
                return Err(NexuraError::validation("metadatas length must equal texts length"));
            }
        }
        let docs = texts
            .into_iter()
            .enumerate()
            .map(|(i, t)| Document {
                id: None,
                page_content: t,
                metadata: metadatas.as_ref().map(|m| m[i].clone()).unwrap_or_default(),
            })
            .collect();
        self.add_documents(docs, AddOptions { ids, source_id: None }, ctx).await
    }

    async fn query_vector(&self, query: &str, ctx: &ExecutionContext) -> Result<Vec<f32>> {
        let v = self.embedder.embed_query(query, ctx).await?;
        self.ensure(v.len()).await?;
        Ok(v)
    }

    /// Top-`k` most similar documents.
    pub async fn similarity_search(&self, query: &str, k: usize, filter: Option<Filter>, ctx: &ExecutionContext) -> Result<Vec<Document>> {
        Ok(self.similarity_search_with_score(query, k, filter, ctx).await?.into_iter().map(|(d, _)| d).collect())
    }

    /// Top-`k` documents with their scores (higher is more similar).
    pub async fn similarity_search_with_score(
        &self,
        query: &str,
        k: usize,
        filter: Option<Filter>,
        ctx: &ExecutionContext,
    ) -> Result<Vec<(Document, f32)>> {
        let v = self.query_vector(query, ctx).await?;
        self.similarity_search_by_vector_with_score(v, k, filter).await
    }

    /// Like [`similarity_search`](Self::similarity_search) for a precomputed query vector.
    pub async fn similarity_search_by_vector(&self, vector: Vec<f32>, k: usize, filter: Option<Filter>) -> Result<Vec<Document>> {
        Ok(self.similarity_search_by_vector_with_score(vector, k, filter).await?.into_iter().map(|(d, _)| d).collect())
    }

    /// Scored search by vector.
    pub async fn similarity_search_by_vector_with_score(
        &self,
        vector: Vec<f32>,
        k: usize,
        filter: Option<Filter>,
    ) -> Result<Vec<(Document, f32)>> {
        let mut q = VectorSearchQuery::new(vector, k);
        q.filter = filter;
        let hits = self.store.search(&self.collection, &q).await?;
        Ok(hits.into_iter().map(|h| (h.record.to_document(), h.score)).collect())
    }

    /// Maximal marginal relevance search: fetch `fetch_k` nearest candidates, then pick `k`
    /// balancing relevance and diversity (`lambda_mult` 1.0 = relevance only, 0.0 = diversity only).
    pub async fn max_marginal_relevance_search(
        &self,
        query: &str,
        k: usize,
        fetch_k: usize,
        lambda_mult: f32,
        filter: Option<Filter>,
        ctx: &ExecutionContext,
    ) -> Result<Vec<Document>> {
        let v = self.query_vector(query, ctx).await?;
        self.max_marginal_relevance_search_by_vector(v, k, fetch_k, lambda_mult, filter).await
    }

    /// MMR search for a precomputed query vector.
    pub async fn max_marginal_relevance_search_by_vector(
        &self,
        vector: Vec<f32>,
        k: usize,
        fetch_k: usize,
        lambda_mult: f32,
        filter: Option<Filter>,
    ) -> Result<Vec<Document>> {
        if !(0.0..=1.0).contains(&lambda_mult) {
            return Err(NexuraError::validation("lambda_mult must be within [0, 1]"));
        }
        let mut q = VectorSearchQuery::new(vector.clone(), fetch_k.max(k));
        q.filter = filter;
        q.include_vectors = true;
        let hits: Vec<VectorSearchResult> = self.store.search(&self.collection, &q).await?;
        let vecs: Vec<Vec<f32>> = hits.iter().map(|h| h.record.vector.clone()).collect();
        if vecs.iter().any(Vec::is_empty) {
            return Err(NexuraError::VectorStore(format!(
                "backend '{}' did not return vectors; MMR needs them",
                self.store.backend()
            )));
        }
        let picks = maximal_marginal_relevance(&vector, &vecs, lambda_mult, k)?;
        Ok(picks.into_iter().map(|i| hits[i].record.to_document()).collect())
    }

    /// Delete records by id. Returns the number acknowledged by the store.
    pub async fn delete(&self, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        self.store.delete(&self.collection, ids).await
    }

    /// Fetch documents by id (missing ids are skipped, order follows `ids`).
    pub async fn get_by_ids(&self, ids: &[String]) -> Result<Vec<Document>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.store.get(&self.collection, ids).await?.iter().map(VectorRecord::to_document).collect())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use async_trait::async_trait;
    use nexura_core::EmbeddingResult;

    /// Deterministic bag-of-keywords embedder: dimension i counts keyword i.
    pub struct KeywordEmbedder {
        pub keywords: Vec<&'static str>,
        pub calls: Mutex<Vec<(usize, EmbedPurpose)>>,
    }

    impl KeywordEmbedder {
        pub fn new(keywords: &[&'static str]) -> Self {
            Self { keywords: keywords.to_vec(), calls: Mutex::new(vec![]) }
        }
    }

    #[async_trait]
    impl EmbeddingModel for KeywordEmbedder {
        fn model_id(&self) -> &str {
            "keyword-test"
        }
        async fn embed(&self, texts: &[String], purpose: EmbedPurpose, _ctx: &ExecutionContext) -> Result<EmbeddingResult> {
            self.calls.lock().push((texts.len(), purpose));
            let vectors = texts
                .iter()
                .map(|t| {
                    let t = t.to_lowercase();
                    self.keywords.iter().map(|k| t.matches(k).count() as f32).collect()
                })
                .collect();
            Ok(EmbeddingResult { vectors, usage: None, model: None })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::KeywordEmbedder;
    use super::*;
    use crate::memory::InMemoryVectorStore;
    use serde_json::json;

    fn index(embedder: Arc<KeywordEmbedder>) -> VectorStoreIndex {
        VectorStoreIndex::new(Arc::new(InMemoryVectorStore::new()), embedder, "docs").with_batch_size(2)
    }

    #[tokio::test]
    async fn add_and_search_batches_and_ids() {
        let emb = Arc::new(KeywordEmbedder::new(&["cat", "dog", "fish"]));
        let idx = index(emb.clone());
        let ctx = ExecutionContext::new();
        let docs = vec![
            Document::new("cat cat").with_id("c"),
            Document::new("dog dog"),
            Document::new("fish").with_metadata("kind", json!("water")),
            Document::new("cat dog"),
            Document::new("fish fish"),
        ];
        let ids = idx.add_documents(docs, AddOptions::default(), &ctx).await.unwrap();
        assert_eq!(ids.len(), 5);
        assert_eq!(ids[0], "c");
        assert!(Uuid::parse_str(&ids[1]).is_ok());
        // batch_size 2 over 5 docs => 3 embed calls, all Document purpose
        let calls = emb.calls.lock().clone();
        assert_eq!(calls.iter().map(|c| c.0).collect::<Vec<_>>(), vec![2, 2, 1]);
        assert!(calls.iter().all(|c| c.1 == EmbedPurpose::Document));

        let hits = idx.similarity_search("cat", 2, None, &ctx).await.unwrap();
        assert_eq!(hits[0].id.as_deref(), Some("c"));
        assert_eq!(emb.calls.lock().last().unwrap().1, EmbedPurpose::Query);
        let scored = idx.similarity_search_with_score("fish", 5, Some(Filter::eq("kind", "water")), &ctx).await.unwrap();
        assert_eq!(scored.len(), 1);
        assert!((scored[0].1 - 1.0).abs() < 1e-5);
        let by_vec = idx.similarity_search_by_vector(vec![0.0, 1.0, 0.0], 1, None).await.unwrap();
        assert_eq!(by_vec[0].page_content, "dog dog");
    }

    #[tokio::test]
    async fn deterministic_ids_replace_on_reingest() {
        let idx = index(Arc::new(KeywordEmbedder::new(&["a"])));
        let ctx = ExecutionContext::new();
        let opts = AddOptions { ids: None, source_id: Some("file://x.md".into()) };
        let first = idx.add_documents(vec![Document::new("a"), Document::new("aa")], opts.clone(), &ctx).await.unwrap();
        let second = idx.add_documents(vec![Document::new("a a a"), Document::new("aa")], opts, &ctx).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(idx.store().count("docs", None).await.unwrap(), 2);
        assert_eq!(idx.get_by_ids(&first[..1]).await.unwrap()[0].page_content, "a a a");
        assert_eq!(first[0], Uuid::new_v5(&Uuid::NAMESPACE_URL, b"file://x.md:0").to_string());
    }

    #[tokio::test]
    async fn add_texts_validates_and_delete_get() {
        let idx = index(Arc::new(KeywordEmbedder::new(&["a"])));
        let ctx = ExecutionContext::new();
        assert!(idx.add_texts(vec!["a".into()], Some(vec![]), None, &ctx).await.is_err());
        assert!(idx.add_texts(vec!["a".into()], None, Some(vec![]), &ctx).await.is_err());
        let mut m = Map::new();
        m.insert("n".into(), json!(1));
        let ids = idx.add_texts(vec!["a".into(), "b".into()], Some(vec![m.clone(), Map::new()]), Some(vec!["x".into(), "y".into()]), &ctx).await.unwrap();
        assert_eq!(ids, vec!["x", "y"]);
        let got = idx.get_by_ids(&["y".into(), "nope".into(), "x".into()]).await.unwrap();
        assert_eq!(got.iter().map(|d| d.id.clone().unwrap()).collect::<Vec<_>>(), vec!["y", "x"]);
        assert_eq!(got[1].metadata, m);
        assert_eq!(idx.delete(&["x".into()]).await.unwrap(), 1);
        assert_eq!(idx.delete(&[]).await.unwrap(), 0);
        assert_eq!(idx.get_by_ids(&["x".into()]).await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn mmr_prefers_diverse_results() {
        let idx = index(Arc::new(KeywordEmbedder::new(&["cat", "dog"])));
        let ctx = ExecutionContext::new();
        idx.add_texts(
            vec!["cat".into(), "cat".into(), "cat dog dog".into(), "dog".into()],
            None,
            Some(vec!["c1".into(), "c2".into(), "mix".into(), "d".into()]),
            &ctx,
        )
        .await
        .unwrap();
        let rel = idx.max_marginal_relevance_search("cat", 2, 4, 1.0, None, &ctx).await.unwrap();
        assert_eq!(rel.iter().map(|d| d.id.clone().unwrap()).collect::<Vec<_>>(), vec!["c1", "c2"]);
        let div = idx.max_marginal_relevance_search("cat", 2, 4, 0.0, None, &ctx).await.unwrap();
        assert_eq!(div[0].id.as_deref(), Some("c1"));
        assert_ne!(div[1].id.as_deref(), Some("c2"));
        assert!(idx.max_marginal_relevance_search("cat", 2, 4, 2.0, None, &ctx).await.is_err());
    }

    /// Embeds `"<n>"` as `[n]`, sleeping longer for earlier batches so later ones finish first;
    /// records every call and the peak number of calls in flight. Texts starting with `fail`
    /// make the call fail with a message naming that text.
    struct SlowEmbedder {
        calls: Mutex<Vec<Vec<String>>>,
        in_flight: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
    }

    impl SlowEmbedder {
        fn new() -> Arc<Self> {
            Arc::new(Self { calls: Mutex::new(vec![]), in_flight: 0.into(), peak: 0.into() })
        }
    }

    #[async_trait::async_trait]
    impl EmbeddingModel for SlowEmbedder {
        fn model_id(&self) -> &str {
            "slow-test"
        }
        async fn embed(&self, texts: &[String], _p: EmbedPurpose, _ctx: &ExecutionContext) -> Result<nexura_core::EmbeddingResult> {
            use std::sync::atomic::Ordering::SeqCst;
            self.calls.lock().push(texts.to_vec());
            let now = self.in_flight.fetch_add(1, SeqCst) + 1;
            self.peak.fetch_max(now, SeqCst);
            let first: usize = texts[0].trim_start_matches("fail").parse().unwrap_or(0);
            tokio::time::sleep(std::time::Duration::from_millis(80u64.saturating_sub(first as u64 * 10))).await;
            self.in_flight.fetch_sub(1, SeqCst);
            if let Some(bad) = texts.iter().find(|t| t.starts_with("fail")) {
                return Err(NexuraError::Other(format!("embed failed at {bad}")));
            }
            Ok(nexura_core::EmbeddingResult { vectors: texts.iter().map(|t| vec![t.parse::<f32>().unwrap(), 1.0]).collect(), usage: None, model: None })
        }
    }

    fn numbered(n: usize) -> Vec<Document> {
        (0..n).map(|i| Document::new(i.to_string()).with_id(format!("d{i}"))).collect()
    }

    #[tokio::test]
    async fn concurrent_batches_keep_order_count_and_composition() {
        let emb = SlowEmbedder::new();
        let idx = VectorStoreIndex::new(Arc::new(InMemoryVectorStore::new()), emb.clone(), "docs").with_batch_size(2).with_max_concurrency(3);
        let ids = idx.add_documents(numbered(7), AddOptions::default(), &ExecutionContext::new()).await.unwrap();
        assert_eq!(ids, (0..7).map(|i| format!("d{i}")).collect::<Vec<_>>());
        // same requests and same inputs per request as sequential batching
        let mut calls = emb.calls.lock().clone();
        calls.sort();
        assert_eq!(calls, vec![vec!["0", "1"], vec!["2", "3"], vec!["4", "5"], vec!["6"]]);
        assert_eq!(emb.peak.load(std::sync::atomic::Ordering::SeqCst), 3);
        // every vector landed on its own document although later batches finished first
        let got = idx.store().get(&idx.collection, &ids).await.unwrap();
        assert_eq!(got.len(), 7);
        for r in got {
            assert_eq!(r.id, format!("d{}", r.text.as_deref().unwrap()));
            assert_eq!(r.vector[0], r.text.unwrap().parse::<f32>().unwrap());
        }
    }

    #[tokio::test]
    async fn max_concurrency_one_is_sequential() {
        let emb = SlowEmbedder::new();
        let idx = VectorStoreIndex::new(Arc::new(InMemoryVectorStore::new()), emb.clone(), "docs").with_batch_size(2).with_max_concurrency(0);
        idx.add_documents(numbered(5), AddOptions::default(), &ExecutionContext::new()).await.unwrap();
        assert_eq!(emb.peak.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(emb.calls.lock().clone(), vec![vec!["0", "1"], vec!["2", "3"], vec!["4"]]);
    }

    #[tokio::test]
    async fn first_error_in_input_order_is_returned() {
        let emb = SlowEmbedder::new();
        let idx = VectorStoreIndex::new(Arc::new(InMemoryVectorStore::new()), emb.clone(), "docs").with_batch_size(1).with_max_concurrency(4);
        // batch 3 fails fast (short sleep), batch 1 fails later: the earlier batch's error wins
        let docs = ["0", "fail1", "2", "fail3"].iter().map(|t| Document::new(*t)).collect();
        let err = idx.add_documents(docs, AddOptions::default(), &ExecutionContext::new()).await.unwrap_err();
        assert!(err.to_string().contains("fail1"), "{err}");
        // batch 0 was upserted before the failure, nothing after it
        assert_eq!(idx.store().count("docs", None).await.unwrap(), 1);
    }
}
