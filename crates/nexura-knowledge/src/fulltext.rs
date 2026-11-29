//! Full-text index abstraction plus the in-memory BM25 implementation.

use std::collections::HashMap;

use async_trait::async_trait;
use nexura_core::{Document, NexuraError, Result};
use nexura_vectorstores::{BM25Params, BM25Retriever};
use parking_lot::Mutex;

/// Which generation of which collection an operation addresses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IndexScope {
    /// Workspace id.
    pub workspace_id: String,
    /// Collection id.
    pub collection_id: String,
    /// Index generation id.
    pub generation_id: String,
}

impl IndexScope {
    /// Build a scope.
    pub fn new(workspace_id: impl Into<String>, collection_id: impl Into<String>, generation_id: impl Into<String>) -> Self {
        Self { workspace_id: workspace_id.into(), collection_id: collection_id.into(), generation_id: generation_id.into() }
    }
}

/// One chunk to index.
#[derive(Debug, Clone, PartialEq)]
pub struct FtsRow {
    /// Chunk id (unique inside a scope).
    pub chunk_id: String,
    /// Owning document.
    pub document_id: String,
    /// Text to index.
    pub text: String,
}

/// One keyword match.
#[derive(Debug, Clone, PartialEq)]
pub struct KeywordHit {
    /// Chunk id.
    pub chunk_id: String,
    /// Backend relevance, higher is better (`-bm25()` for SQLite).
    pub score: f64,
}

/// A keyword index over chunk text. Implementations: [`InMemoryFullTextIndex`],
/// [`crate::SqliteFtsIndex`], [`crate::PgFullTextIndex`].
#[async_trait]
pub trait FullTextIndex: Send + Sync {
    /// Backend name.
    fn backend(&self) -> &'static str;

    /// Atomically replace everything indexed for `document_id` in `scope` with `rows`
    /// (`rows` may be empty, which deletes the document).
    async fn replace_document(&self, scope: &IndexScope, document_id: &str, rows: Vec<FtsRow>) -> Result<()>;

    /// Remove a document; returns the number of chunks removed.
    async fn delete_document(&self, scope: &IndexScope, document_id: &str) -> Result<usize>;

    /// Remove every chunk of a scope; returns the number removed.
    async fn delete_scope(&self, scope: &IndexScope) -> Result<usize>;

    /// Rank chunks matching ANY of `terms` (already lowercase, from
    /// [`crate::extract_query_terms`]), best first, at most `limit`.
    async fn search(&self, scope: &IndexScope, terms: &[String], limit: usize) -> Result<Vec<KeywordHit>>;

    /// Chunks indexed in a scope.
    async fn count(&self, scope: &IndexScope) -> Result<usize>;
}

/// In-process BM25 index (k1 = 1.5, b = 0.75) built on `nexura_vectorstores::BM25Retriever`.
/// Insertion order breaks score ties.
#[derive(Default)]
pub struct InMemoryFullTextIndex {
    scopes: Mutex<HashMap<IndexScope, Vec<FtsRow>>>,
}

impl InMemoryFullTextIndex {
    /// Empty index.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl FullTextIndex for InMemoryFullTextIndex {
    fn backend(&self) -> &'static str {
        "memory-bm25"
    }

    async fn replace_document(&self, scope: &IndexScope, document_id: &str, rows: Vec<FtsRow>) -> Result<()> {
        let mut g = self.scopes.lock();
        let entry = g.entry(scope.clone()).or_default();
        entry.retain(|r| r.document_id != document_id);
        entry.extend(rows);
        if entry.is_empty() {
            g.remove(scope);
        }
        Ok(())
    }

    async fn delete_document(&self, scope: &IndexScope, document_id: &str) -> Result<usize> {
        let mut g = self.scopes.lock();
        let Some(entry) = g.get_mut(scope) else { return Ok(0) };
        let before = entry.len();
        entry.retain(|r| r.document_id != document_id);
        let removed = before - entry.len();
        if entry.is_empty() {
            g.remove(scope);
        }
        Ok(removed)
    }

    async fn delete_scope(&self, scope: &IndexScope) -> Result<usize> {
        Ok(self.scopes.lock().remove(scope).map_or(0, |v| v.len()))
    }

    async fn search(&self, scope: &IndexScope, terms: &[String], limit: usize) -> Result<Vec<KeywordHit>> {
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let docs: Vec<Document> = match self.scopes.lock().get(scope) {
            Some(rows) => rows.iter().map(|r| Document::new(r.text.clone()).with_id(r.chunk_id.clone())).collect(),
            None => return Ok(Vec::new()),
        };
        let bm25 = BM25Retriever::from_documents(docs, limit, BM25Params::default())?;
        Ok(bm25
            .search_with_score(&terms.join(" "))
            .into_iter()
            .filter_map(|(d, s)| d.id.map(|id| KeywordHit { chunk_id: id, score: s }))
            .collect())
    }

    async fn count(&self, scope: &IndexScope) -> Result<usize> {
        Ok(self.scopes.lock().get(scope).map_or(0, Vec::len))
    }
}

pub(crate) fn storage_err(e: impl std::fmt::Display) -> NexuraError {
    NexuraError::Storage(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, doc: &str, text: &str) -> FtsRow {
        FtsRow { chunk_id: id.into(), document_id: doc.into(), text: text.into() }
    }

    fn terms(s: &str) -> Vec<String> {
        s.split(' ').map(str::to_string).collect()
    }

    #[tokio::test]
    async fn bm25_ranks_rarer_and_denser_matches_first() {
        let idx = InMemoryFullTextIndex::new();
        let s = IndexScope::new("w", "c", "g1");
        idx.replace_document(&s, "d1", vec![row("a", "d1", "rust is fast"), row("b", "d1", "rust rust rust ownership"), row("c", "d1", "python is slow")]).await.unwrap();
        let hits = idx.search(&s, &terms("rust ownership"), 10).await.unwrap();
        assert_eq!(hits.iter().map(|h| h.chunk_id.as_str()).collect::<Vec<_>>(), ["b", "a"]);
        assert!(hits[0].score > hits[1].score && hits[1].score > 0.0);
        assert!(idx.search(&s, &terms("absent"), 10).await.unwrap().is_empty());
        assert_eq!(idx.search(&s, &terms("rust"), 1).await.unwrap().len(), 1);
        assert_eq!(idx.count(&s).await.unwrap(), 3);
    }

    #[tokio::test]
    async fn scopes_and_generations_are_isolated_and_replace_is_atomic() {
        let idx = InMemoryFullTextIndex::new();
        let g1 = IndexScope::new("w", "c", "g1");
        let g2 = IndexScope::new("w", "c", "g2");
        let other = IndexScope::new("w2", "c", "g1");
        idx.replace_document(&g1, "d", vec![row("a", "d", "hello")]).await.unwrap();
        idx.replace_document(&g2, "d", vec![row("b", "d", "hello")]).await.unwrap();
        idx.replace_document(&other, "d", vec![row("z", "d", "hello")]).await.unwrap();
        assert_eq!(idx.search(&g1, &terms("hello"), 5).await.unwrap()[0].chunk_id, "a");
        assert_eq!(idx.search(&g2, &terms("hello"), 5).await.unwrap()[0].chunk_id, "b");
        // replace swaps old rows for new
        idx.replace_document(&g1, "d", vec![row("a2", "d", "goodbye")]).await.unwrap();
        assert!(idx.search(&g1, &terms("hello"), 5).await.unwrap().is_empty());
        assert_eq!(idx.search(&g1, &terms("goodbye"), 5).await.unwrap()[0].chunk_id, "a2");
        assert_eq!(idx.delete_document(&g1, "d").await.unwrap(), 1);
        assert_eq!(idx.delete_document(&g1, "d").await.unwrap(), 0);
        assert_eq!(idx.delete_scope(&g2).await.unwrap(), 1);
        assert_eq!(idx.count(&other).await.unwrap(), 1);
    }
}
