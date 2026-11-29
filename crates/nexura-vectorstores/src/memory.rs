//! In-memory [`VectorStore`] with JSON persistence.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use async_trait::async_trait;
use nexura_core::vectorstore::validate_records;
use nexura_core::{
    CollectionConfig, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Collection {
    config: CollectionConfig,
    /// Sorted by id so ties break deterministically.
    records: BTreeMap<String, VectorRecord>,
}

/// A `VectorStore` that keeps everything in process memory (exact brute-force search).
///
/// Filters use [`Filter::matches`], the reference semantics. State can be written to and read
/// from a JSON file with [`save_to_file`](Self::save_to_file) / [`load_from_file`](Self::load_from_file).
#[derive(Debug, Default)]
pub struct InMemoryVectorStore {
    collections: RwLock<HashMap<String, Collection>>,
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    collections: Vec<Collection>,
}

impl InMemoryVectorStore {
    /// Empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Names of all collections, sorted.
    pub fn collection_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.collections.read().keys().cloned().collect();
        v.sort();
        v
    }

    /// Serialize the whole store to a JSON string.
    pub fn to_json(&self) -> Result<String> {
        let g = self.collections.read();
        let mut cols: Vec<Collection> = g.values().cloned().collect();
        cols.sort_by(|a, b| a.config.name.cmp(&b.config.name));
        serde_json::to_string(&Snapshot { version: 1, collections: cols }).map_err(|e| NexuraError::Serialization(e.to_string()))
    }

    /// Rebuild a store from [`to_json`](Self::to_json) output, validating every record.
    pub fn from_json(s: &str) -> Result<Self> {
        let snap: Snapshot = serde_json::from_str(s).map_err(|e| NexuraError::Serialization(format!("invalid snapshot: {e}")))?;
        if snap.version != 1 {
            return Err(NexuraError::Serialization(format!("unsupported snapshot version {}", snap.version)));
        }
        let mut map = HashMap::new();
        for c in snap.collections {
            let recs: Vec<VectorRecord> = c.records.values().cloned().collect();
            validate_records(&recs, Some(c.config.dimensions))?;
            map.insert(c.config.name.clone(), c);
        }
        Ok(Self { collections: RwLock::new(map) })
    }

    /// Persist to `path` (written to a sibling temp file, then renamed).
    pub fn save_to_file(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        let json = self.to_json()?;
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = std::path::PathBuf::from(tmp);
        std::fs::write(&tmp, json).map_err(|e| NexuraError::Storage(format!("write {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, path).map_err(|e| NexuraError::Storage(format!("rename to {}: {e}", path.display())))
    }

    /// Load a store previously written by [`save_to_file`](Self::save_to_file).
    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let s = std::fs::read_to_string(path).map_err(|e| NexuraError::Storage(format!("read {}: {e}", path.display())))?;
        Self::from_json(&s)
    }

    fn missing(name: &str) -> NexuraError {
        NexuraError::NotFound(format!("collection '{name}' does not exist"))
    }
}

#[async_trait]
impl VectorStore for InMemoryVectorStore {
    fn backend(&self) -> &'static str {
        "memory"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        if config.name.is_empty() {
            return Err(NexuraError::validation("collection name must not be empty"));
        }
        if config.dimensions == 0 {
            return Err(NexuraError::validation("collection dimensions must be > 0"));
        }
        let mut g = self.collections.write();
        if let Some(existing) = g.get(&config.name) {
            if existing.config.dimensions != config.dimensions {
                return Err(NexuraError::DimensionMismatch { expected: existing.config.dimensions, actual: config.dimensions });
            }
            if existing.config.metric != config.metric {
                return Err(NexuraError::Conflict(format!(
                    "collection '{}' exists with metric {:?}, requested {:?}",
                    config.name, existing.config.metric, config.metric
                )));
            }
            return Ok(());
        }
        g.insert(config.name.clone(), Collection { config: config.clone(), records: BTreeMap::new() });
        Ok(())
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        self.collections.write().remove(name);
        Ok(())
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        Ok(self.collections.read().contains_key(name))
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        let mut g = self.collections.write();
        let col = g.get_mut(collection).ok_or_else(|| Self::missing(collection))?;
        validate_records(&records, Some(col.config.dimensions))?;
        let n = records.len();
        for r in records {
            col.records.insert(r.id.clone(), r);
        }
        Ok(n)
    }

    async fn search(&self, collection: &str, query: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        let g = self.collections.read();
        let col = g.get(collection).ok_or_else(|| Self::missing(collection))?;
        if query.vector.len() != col.config.dimensions {
            return Err(NexuraError::DimensionMismatch { expected: col.config.dimensions, actual: query.vector.len() });
        }
        if query.vector.iter().any(|x| !x.is_finite()) {
            return Err(NexuraError::validation("query vector has non-finite values"));
        }
        if query.top_k == 0 {
            return Ok(Vec::new());
        }
        let scored: Vec<(f32, &VectorRecord)> = col
            .records
            .values()
            .filter(|r| query.filter.as_ref().is_none_or(|f| f.matches(&r.metadata)))
            .map(|r| (col.config.metric.score(&query.vector, &r.vector), r))
            .filter(|(s, _)| query.min_score.is_none_or(|m| *s >= m))
            .collect();
        // BTreeMap iteration is id-ordered; ranking by (score desc, position asc) keeps ties in id
        // order. Only the top k are selected and sorted (O(n) + O(k log k), not a full sort).
        let rank = |a: &(usize, &(f32, &VectorRecord)), b: &(usize, &(f32, &VectorRecord))| {
            b.1 .0.partial_cmp(&a.1 .0).unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(&b.0))
        };
        let mut idx: Vec<(usize, &(f32, &VectorRecord))> = scored.iter().enumerate().collect();
        if idx.len() > query.top_k {
            idx.select_nth_unstable_by(query.top_k - 1, rank);
            idx.truncate(query.top_k);
        }
        idx.sort_by(rank);
        let scored: Vec<(f32, &VectorRecord)> = idx.into_iter().map(|(_, s)| *s).collect();
        Ok(scored
            .into_iter()
            .map(|(score, r)| {
                let mut record = r.clone();
                if !query.include_vectors {
                    record.vector = Vec::new();
                }
                VectorSearchResult { record, score }
            })
            .collect())
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        let g = self.collections.read();
        let col = g.get(collection).ok_or_else(|| Self::missing(collection))?;
        Ok(ids.iter().filter_map(|id| col.records.get(id).cloned()).collect())
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        let mut g = self.collections.write();
        let col = g.get_mut(collection).ok_or_else(|| Self::missing(collection))?;
        for id in ids {
            col.records.remove(id);
        }
        Ok(ids.len())
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        let g = self.collections.read();
        let col = g.get(collection).ok_or_else(|| Self::missing(collection))?;
        Ok(match filter {
            None => col.records.len(),
            Some(f) => col.records.values().filter(|r| f.matches(&r.metadata)).count(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexura_core::DistanceMetric;
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn top_k_selection_matches_a_full_stable_sort_including_ties() {
        let store = InMemoryVectorStore::new();
        store.ensure_collection(&CollectionConfig::new("c", 19)).await.unwrap();
        // deterministic pseudo-random vectors (dimension 19: exercises the lane remainder), plus exact
        // duplicates so equal scores must keep id order
        let mut x: u64 = 0x9e3779b97f4a7c15;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ((x % 2001) as f32 - 1000.0) / 1000.0
        };
        let mut recs = Vec::new();
        for i in 0..600 {
            let v: Vec<f32> = (0..19).map(|_| next()).collect();
            recs.push(VectorRecord::new(format!("d{i:04}"), v.clone()));
            if i % 50 == 0 {
                recs.push(VectorRecord::new(format!("e{i:04}"), v));
            }
        }
        store.upsert("c", recs.clone()).await.unwrap();
        for q in 0..20 {
            let qv: Vec<f32> = if q < 12 { (0..19).map(|_| next()).collect() } else { recs[(q - 12) * 51].vector.clone() };
            let mut want: Vec<(f32, String)> = recs.iter().map(|r| (DistanceMetric::Cosine.score(&qv, &r.vector), r.id.clone())).collect();
            want.sort_by(|a, b| a.1.cmp(&b.1));
            want.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
            for k in [1, 4, 25, 700] {
                let got = store.search("c", &VectorSearchQuery::new(qv.clone(), k)).await.unwrap();
                let got: Vec<String> = got.into_iter().map(|r| r.record.id).collect();
                let exp: Vec<String> = want.iter().take(k).map(|w| w.1.clone()).collect();
                assert_eq!(got, exp, "query {q}, k {k}");
            }
        }
    }

    #[test]
    fn lane_reductions_match_the_scalar_definition() {
        for n in [0usize, 1, 7, 8, 9, 256, 1003] {
            let a: Vec<f32> = (0..n).map(|i| ((i * 37 % 101) as f32 - 50.0) / 25.0).collect();
            let b: Vec<f32> = (0..n).map(|i| ((i * 53 % 97) as f32 - 48.0) / 24.0).collect();
            let (d, na, nb) = nexura_core::vectorstore::dot_norms(&a, &b);
            let (sd, sa, sb) = a.iter().zip(&b).fold((0f64, 0f64, 0f64), |(d, x, y), (p, q)| (d + (*p as f64) * (*q as f64), x + (*p as f64).powi(2), y + (*q as f64).powi(2)));
            for (got, want) in [(d, sd), (na, sa), (nb, sb)] {
                assert!((got as f64 - want).abs() <= 1e-4 * want.abs().max(1.0), "n {n}: {got} vs {want}");
            }
        }
    }

    #[tokio::test]
    async fn passes_conformance() {
        crate::conformance::run_conformance(Arc::new(InMemoryVectorStore::new())).await.unwrap();
    }

    #[tokio::test]
    async fn persistence_roundtrip_via_file() {
        let store = InMemoryVectorStore::new();
        let cfg = CollectionConfig { name: "c".into(), dimensions: 2, metric: DistanceMetric::Dot };
        store.ensure_collection(&cfg).await.unwrap();
        let mut m = serde_json::Map::new();
        m.insert("k".into(), json!({"n": 1}));
        store.upsert("c", vec![VectorRecord::new("a", vec![1.0, 2.0]).with_text("hello").with_metadata(m)]).await.unwrap();

        let dir = std::env::temp_dir().join(format!("nexura-vs-mem-{}", uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b"persist")));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("store.json");
        store.save_to_file(&path).unwrap();
        let loaded = InMemoryVectorStore::load_from_file(&path).unwrap();
        let got = loaded.get("c", &["a".to_string()]).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text.as_deref(), Some("hello"));
        assert_eq!(got[0].metadata["k"]["n"], 1);
        // metric survived: dot product of [1,2].[1,2] = 5
        let r = loaded.search("c", &VectorSearchQuery::new(vec![1.0, 2.0], 1)).await.unwrap();
        assert!((r[0].score - 5.0).abs() < 1e-6);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn bad_snapshot_rejected() {
        assert!(InMemoryVectorStore::from_json("{}").is_err());
        let bad = r#"{"version":1,"collections":[{"config":{"name":"c","dimensions":3,"metric":"cosine"},"records":{"a":{"id":"a","vector":[1.0],"metadata":{}}}}]}"#;
        assert!(matches!(InMemoryVectorStore::from_json(bad), Err(NexuraError::DimensionMismatch { .. })));
    }

    #[tokio::test]
    async fn min_score_and_include_vectors() {
        let s = InMemoryVectorStore::new();
        s.ensure_collection(&CollectionConfig::new("c", 2)).await.unwrap();
        s.upsert("c", vec![VectorRecord::new("a", vec![1.0, 0.0]), VectorRecord::new("b", vec![0.0, 1.0])]).await.unwrap();
        let mut q = VectorSearchQuery::new(vec![1.0, 0.0], 5);
        q.min_score = Some(0.5);
        let r = s.search("c", &q).await.unwrap();
        assert_eq!(r.len(), 1);
        assert!(r[0].record.vector.is_empty());
        q.include_vectors = true;
        assert_eq!(s.search("c", &q).await.unwrap()[0].record.vector, vec![1.0, 0.0]);
    }
}
