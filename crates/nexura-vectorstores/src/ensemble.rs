//! Weighted Reciprocal Rank Fusion across several retrievers.
//!
//! Constants and formula follow the Nexura Python runtime (`knowledge/hybrid.py`):
//! `score(id) = sum_r weight_r / (rrf_k + rank_r(id))` with 1-based ranks and `rrf_k = 60`.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::{Document, ExecutionContext, NexuraError, Result};

use crate::retriever::{doc_key, Retriever};

/// Default RRF damping constant (matches Python `rrf_k=60`).
pub const DEFAULT_RRF_K: u32 = 60;

/// Fuse ranked id lists: `score(id) = sum(weight / (rrf_k + rank))`, rank starting at 1.
/// Each entry of `rankings` is `(ranked ids best-first, weight)`.
pub fn weighted_rrf(rankings: &[(Vec<String>, f64)], rrf_k: u32) -> HashMap<String, f64> {
    let mut fused: HashMap<String, f64> = HashMap::new();
    for (ids, weight) in rankings {
        for (i, id) in ids.iter().enumerate() {
            *fused.entry(id.clone()).or_insert(0.0) += weight / (f64::from(rrf_k) + (i + 1) as f64);
        }
    }
    fused
}

/// Combines retrievers with weighted RRF.
///
/// Ties are broken by: found by more retrievers first, then earlier first appearance
/// (retriever order, then rank).
pub struct EnsembleRetriever {
    members: Vec<(Arc<dyn Retriever>, f64)>,
    rrf_k: u32,
    top_k: Option<usize>,
}

impl EnsembleRetriever {
    /// Equal-weight ensemble.
    pub fn new(retrievers: Vec<Arc<dyn Retriever>>) -> Self {
        Self { members: retrievers.into_iter().map(|r| (r, 1.0)).collect(), rrf_k: DEFAULT_RRF_K, top_k: None }
    }

    /// Ensemble with explicit weights (non-negative; a zero weight disables that retriever).
    pub fn with_weights(members: Vec<(Arc<dyn Retriever>, f64)>) -> Result<Self> {
        if members.iter().any(|(_, w)| !w.is_finite() || *w < 0.0) {
            return Err(NexuraError::validation("ensemble weights must be finite and >= 0"));
        }
        Ok(Self { members, rrf_k: DEFAULT_RRF_K, top_k: None })
    }

    /// Override the RRF constant.
    pub fn rrf_k(mut self, k: u32) -> Self {
        self.rrf_k = k;
        self
    }

    /// Truncate the fused list.
    pub fn top_k(mut self, k: usize) -> Self {
        self.top_k = Some(k);
        self
    }

    /// Fused documents with scores normalised to `0..=1` (1.0 = rank 1 in every enabled
    /// retriever), best first.
    pub async fn retrieve_scored(&self, query: &str, ctx: &ExecutionContext) -> Result<Vec<(Document, f64)>> {
        let active: Vec<&(Arc<dyn Retriever>, f64)> = self.members.iter().filter(|(_, w)| *w > 0.0).collect();
        let lists = futures::future::try_join_all(active.iter().map(|(r, _)| r.retrieve(query, ctx))).await?;
        let mut docs: HashMap<String, Document> = HashMap::new();
        let mut first_seen: HashMap<String, usize> = HashMap::new();
        let mut hits: HashMap<String, usize> = HashMap::new();
        let mut rankings = Vec::new();
        let mut order = 0usize;
        for (list, (_, w)) in lists.into_iter().zip(&active) {
            let mut ids = Vec::new();
            let mut seen_here = std::collections::HashSet::new();
            for d in list {
                let key = doc_key(&d);
                if !seen_here.insert(key.clone()) {
                    continue;
                }
                *hits.entry(key.clone()).or_insert(0) += 1;
                first_seen.entry(key.clone()).or_insert_with(|| {
                    order += 1;
                    order
                });
                docs.entry(key.clone()).or_insert(d);
                ids.push(key);
            }
            rankings.push((ids, *w));
        }
        let fused = weighted_rrf(&rankings, self.rrf_k);
        let best: f64 = active.iter().map(|(_, w)| w / (f64::from(self.rrf_k) + 1.0)).sum();
        let mut keys: Vec<String> = fused.keys().cloned().collect();
        keys.sort_by(|a, b| {
            fused[b]
                .partial_cmp(&fused[a])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(hits[b].cmp(&hits[a]))
                .then(first_seen[a].cmp(&first_seen[b]))
        });
        if let Some(k) = self.top_k {
            keys.truncate(k);
        }
        Ok(keys
            .into_iter()
            .map(|k| {
                let s = if best > 0.0 { fused[&k] / best } else { 0.0 };
                (docs.remove(&k).expect("doc recorded"), s)
            })
            .collect())
    }
}

#[async_trait]
impl Retriever for EnsembleRetriever {
    async fn retrieve(&self, query: &str, ctx: &ExecutionContext) -> Result<Vec<Document>> {
        Ok(self.retrieve_scored(query, ctx).await?.into_iter().map(|(d, _)| d).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Vec<Document>);
    #[async_trait]
    impl Retriever for Fixed {
        async fn retrieve(&self, _q: &str, _c: &ExecutionContext) -> Result<Vec<Document>> {
            Ok(self.0.clone())
        }
    }

    fn d(id: &str) -> Document {
        Document::new(format!("text {id}")).with_id(id)
    }

    fn fixed(ids: &[&str]) -> Arc<dyn Retriever> {
        Arc::new(Fixed(ids.iter().map(|i| d(i)).collect()))
    }

    #[test]
    fn rrf_formula() {
        let f = weighted_rrf(&[(vec!["a".into(), "b".into()], 1.0), (vec!["b".into()], 2.0)], 60);
        assert!((f["a"] - 1.0 / 61.0).abs() < 1e-12);
        assert!((f["b"] - (1.0 / 62.0 + 2.0 / 61.0)).abs() < 1e-12);
    }

    #[tokio::test]
    async fn fuses_with_weights_and_normalises() {
        let ctx = ExecutionContext::new();
        let e = EnsembleRetriever::new(vec![fixed(&["a", "b", "c"]), fixed(&["b", "a"])]);
        let r = e.retrieve_scored("q", &ctx).await.unwrap();
        // a: 1/61+1/62, b: 1/62+1/61 -> tie, both found twice; a seen first
        assert_eq!(r.iter().map(|x| x.0.id.clone().unwrap()).collect::<Vec<_>>(), vec!["a", "b", "c"]);
        assert!((r[0].1 - (1.0 / 61.0 + 1.0 / 62.0) / (2.0 / 61.0)).abs() < 1e-12);

        let w = EnsembleRetriever::with_weights(vec![(fixed(&["a"]), 1.0), (fixed(&["b"]), 3.0)]).unwrap();
        let r = w.retrieve("q", &ctx).await.unwrap();
        assert_eq!(r[0].id.as_deref(), Some("b"));
    }

    #[tokio::test]
    async fn zero_weight_disabled_negative_rejected_top_k() {
        let ctx = ExecutionContext::new();
        let e = EnsembleRetriever::with_weights(vec![(fixed(&["a"]), 1.0), (fixed(&["z"]), 0.0)]).unwrap();
        assert_eq!(e.retrieve("q", &ctx).await.unwrap().len(), 1);
        assert!(EnsembleRetriever::with_weights(vec![(fixed(&["a"]), -1.0)]).is_err());
        let e = EnsembleRetriever::new(vec![fixed(&["a", "b", "c"])]).top_k(2).rrf_k(10);
        assert_eq!(e.retrieve("q", &ctx).await.unwrap().len(), 2);
        assert!(EnsembleRetriever::new(vec![]).retrieve("q", &ctx).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn dedupes_by_content_without_ids_and_with_bm25() {
        use crate::bm25::{BM25Params, BM25Retriever};
        let ctx = ExecutionContext::new();
        let bm: Arc<dyn Retriever> = Arc::new(BM25Retriever::from_texts(vec!["red fox".into(), "blue sky".into()], 2, BM25Params::default()).unwrap());
        let same: Arc<dyn Retriever> = Arc::new(Fixed(vec![Document::new("red fox")]));
        let r = EnsembleRetriever::new(vec![bm, same]).retrieve("fox", &ctx).await.unwrap();
        assert_eq!(r.len(), 1);
    }
}
