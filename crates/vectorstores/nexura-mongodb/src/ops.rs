//! Pure construction of MongoDB commands/documents and parsing of results (all plain
//! `serde_json` values; the store converts them to BSON).
//!
//! Sources: `$vectorSearch` stage <https://www.mongodb.com/docs/atlas/atlas-vector-search/vector-search-stage/>
//! (fields `index`, `path`, `queryVector`, `numCandidates` (<= 10000, >= `limit`), `limit`,
//! `filter`, `exact`; the score is `{$meta: "vectorSearchScore"}` in `[0, 1]`) and the vector
//! search index definition (`{"fields": [{"type": "vector", "path", "numDimensions",
//! "similarity": "euclidean|cosine|dotProduct"}, {"type": "filter", "path"}]}`, created with the
//! `createSearchIndexes` command and `"type": "vectorSearch"`).
//!
//! Score formulas (MongoDB's similarity-function docs; the part of the page that states them was
//! not retrievable here, so they are documented but unverified): `cosine`: `(1 + cos) / 2`,
//! `dotProduct`: `(1 + dot) / 2` (vectors should be normalised), `euclidean`:
//! `1 / (1 + d^2)` (Lucene; see [`crate::MongoDbConfig::euclidean_score_squared`]).

use nexura_core::{DistanceMetric, NexuraError, Result, VectorRecord};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

/// Name of the vector search index created on every collection.
pub const SEARCH_INDEX_NAME: &str = "nexura_vector_index";
/// Field holding the vector.
pub const VECTOR_PATH: &str = "embedding";
/// Maximum `numCandidates` / `limit` accepted by Atlas.
pub const MAX_CANDIDATES: usize = 10_000;
/// Maximum dimensions of an Atlas vector field.
pub const MAX_DIMENSIONS: usize = 8192;

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect()
}

/// MongoDB collection name for a Nexura collection: `<prefix><sanitized (<=40)>_<sha256 prefix>`.
pub fn collection_name(prefix: &str, name: &str) -> String {
    let hash = hex::encode(&Sha256::digest(name.as_bytes())[..4]);
    format!("{prefix}{}_{hash}", sanitize(name).chars().take(40).collect::<String>())
}

/// Atlas `similarity` value of a metric.
pub fn similarity_name(m: DistanceMetric) -> &'static str {
    match m {
        DistanceMetric::Cosine => "cosine",
        DistanceMetric::Dot => "dotProduct",
        DistanceMetric::Euclidean => "euclidean",
    }
}

pub(crate) fn parse_metric(s: &str) -> Result<DistanceMetric> {
    match s {
        "cosine" => Ok(DistanceMetric::Cosine),
        "dotProduct" => Ok(DistanceMetric::Dot),
        "euclidean" => Ok(DistanceMetric::Euclidean),
        other => Err(NexuraError::VectorStore(format!("registry holds unknown similarity '{other}'"))),
    }
}

/// Vector search index definition: the vector field plus one `filter` field per metadata path.
pub fn vector_index_definition(dims: usize, metric: DistanceMetric, filter_fields: &[String]) -> Result<Value> {
    if dims == 0 || dims > MAX_DIMENSIONS {
        return Err(NexuraError::validation(format!("Atlas vector fields support 1..={MAX_DIMENSIONS} dimensions, got {dims}")));
    }
    let mut fields = vec![json!({"type": "vector", "path": VECTOR_PATH, "numDimensions": dims, "similarity": similarity_name(metric)})];
    for f in filter_fields {
        if f.is_empty() || f.split('.').any(str::is_empty) || f.contains('\0') {
            return Err(NexuraError::validation(format!("invalid filter field '{f}'")));
        }
        fields.push(json!({"type": "filter", "path": format!("metadata.{f}")}));
    }
    Ok(json!({"fields": fields}))
}

/// The `createSearchIndexes` database command.
pub fn create_search_index_command(collection: &str, dims: usize, metric: DistanceMetric, filter_fields: &[String]) -> Result<Value> {
    Ok(json!({
        "createSearchIndexes": collection,
        "indexes": [{"name": SEARCH_INDEX_NAME, "type": "vectorSearch", "definition": vector_index_definition(dims, metric, filter_fields)?}]
    }))
}

/// Aggregation listing the collection's search index (`$listSearchIndexes`).
pub fn list_search_index_pipeline() -> Vec<Value> {
    vec![json!({"$listSearchIndexes": {"name": SEARCH_INDEX_NAME}})]
}

/// Whether the `$listSearchIndexes` output reports the index as queryable.
pub fn index_queryable(docs: &[Value]) -> bool {
    docs.iter().any(|d| d.get("queryable").and_then(Value::as_bool).unwrap_or(false))
}

/// A registry entry describing a collection.
#[derive(Debug, Clone, PartialEq)]
pub struct RegistryEntry {
    /// MongoDB collection name.
    pub collection: String,
    /// Vector dimensions.
    pub dims: usize,
    /// Metric.
    pub metric: DistanceMetric,
}

/// Registry document (`_id` = Nexura collection name).
pub fn registry_doc(name: &str, collection: &str, dims: usize, metric: DistanceMetric) -> Value {
    json!({"_id": name, "collection": collection, "dimensions": dims, "similarity": similarity_name(metric)})
}

/// Parse a registry document.
pub fn parse_registry(doc: &Value) -> Result<RegistryEntry> {
    let bad = |what: &str| NexuraError::VectorStore(format!("registry document lacks a valid '{what}'"));
    Ok(RegistryEntry {
        collection: doc.get("collection").and_then(Value::as_str).ok_or_else(|| bad("collection"))?.to_string(),
        dims: doc.get("dimensions").and_then(Value::as_u64).ok_or_else(|| bad("dimensions"))? as usize,
        metric: parse_metric(doc.get("similarity").and_then(Value::as_str).ok_or_else(|| bad("similarity"))?)?,
    })
}

/// The stored document of a record: `{_id, embedding, text?, metadata}`.
pub fn record_document(r: &VectorRecord) -> Result<Value> {
    if r.id.is_empty() {
        return Err(NexuraError::validation("vector record id must not be empty"));
    }
    let mut m = Map::new();
    m.insert("_id".into(), Value::String(r.id.clone()));
    m.insert(VECTOR_PATH.into(), Value::Array(r.vector.iter().map(|x| json!(f64::from(*x))).collect()));
    if let Some(t) = &r.text {
        m.insert("text".into(), Value::String(t.clone()));
    }
    m.insert("metadata".into(), Value::Object(r.metadata.clone()));
    Ok(Value::Object(m))
}

/// `{_id: {$in: ids}}`.
pub fn ids_filter(ids: &[String]) -> Value {
    json!({"_id": {"$in": ids}})
}

/// Search parameters for [`search_pipeline`].
#[derive(Debug, Clone)]
pub struct SearchParams<'a> {
    /// Query vector.
    pub vector: &'a [f32],
    /// Number of results.
    pub top_k: usize,
    /// Translated pre-filter (`None` or an empty document for none).
    pub filter: Option<Value>,
    /// Exact (ENN) search.
    pub exact: bool,
    /// ANN candidates multiplier.
    pub candidates_multiplier: usize,
    /// Return the stored vectors.
    pub include_vectors: bool,
}

/// `numCandidates` for ANN: `top_k * multiplier` clamped to `top_k..=10000`.
pub fn num_candidates(top_k: usize, multiplier: usize) -> usize {
    top_k.saturating_mul(multiplier.max(1)).clamp(top_k, MAX_CANDIDATES)
}

/// The `$vectorSearch` + `$project` pipeline.
pub fn search_pipeline(p: &SearchParams<'_>) -> Result<Vec<Value>> {
    if p.top_k == 0 || p.top_k > MAX_CANDIDATES {
        return Err(NexuraError::validation(format!("top_k must be within 1..={MAX_CANDIDATES} for Atlas Vector Search, got {}", p.top_k)));
    }
    let mut stage = Map::new();
    stage.insert("index".into(), json!(SEARCH_INDEX_NAME));
    stage.insert("path".into(), json!(VECTOR_PATH));
    stage.insert("queryVector".into(), Value::Array(p.vector.iter().map(|x| json!(f64::from(*x))).collect()));
    if p.exact {
        stage.insert("exact".into(), json!(true));
    } else {
        stage.insert("numCandidates".into(), json!(num_candidates(p.top_k, p.candidates_multiplier)));
    }
    stage.insert("limit".into(), json!(p.top_k));
    if let Some(f) = &p.filter {
        if f.as_object().is_some_and(|o| !o.is_empty()) {
            stage.insert("filter".into(), f.clone());
        }
    }
    let mut project = json!({"_id": 1, "text": 1, "metadata": 1, "score": {"$meta": "vectorSearchScore"}});
    if p.include_vectors {
        project[VECTOR_PATH] = json!(1);
    }
    Ok(vec![json!({"$vectorSearch": Value::Object(stage)}), json!({"$project": project})])
}

/// Convert Atlas' `vectorSearchScore` (`0..=1`) into a [`DistanceMetric::score`]-compatible value:
/// cosine / dot `2s - 1`; euclidean inverts `s = 1 / (1 + x)` to `x` (squared distance when
/// `euclidean_squared`) and returns `1 / (1 + d)`.
pub fn score_from_vector_search(metric: DistanceMetric, s: f64, euclidean_squared: bool) -> f32 {
    match metric {
        DistanceMetric::Cosine | DistanceMetric::Dot => (2.0 * s - 1.0) as f32,
        DistanceMetric::Euclidean => {
            if s <= 0.0 {
                return 0.0;
            }
            let x = (1.0 / s - 1.0).max(0.0);
            let d = if euclidean_squared { x.sqrt() } else { x };
            (1.0 / (1.0 + d)) as f32
        }
    }
}

/// Build a record from a stored document (`include_vector` data is read when present).
pub fn record_from_doc(doc: &Value) -> Result<VectorRecord> {
    let id = doc.get("_id").and_then(Value::as_str).ok_or_else(|| NexuraError::VectorStore("document lacks a string _id".into()))?.to_string();
    let vector = match doc.get(VECTOR_PATH) {
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| x.as_f64().map(|f| f as f32).ok_or_else(|| NexuraError::VectorStore(format!("embedding of '{id}' holds a non-number"))))
            .collect::<Result<Vec<_>>>()?,
        _ => Vec::new(),
    };
    let metadata = match doc.get("metadata") {
        Some(Value::Object(m)) => m.clone(),
        Some(Value::Null) | None => Map::new(),
        Some(_) => return Err(NexuraError::VectorStore(format!("metadata of '{id}' is not an object"))),
    };
    Ok(VectorRecord { id, vector, text: doc.get("text").and_then(Value::as_str).map(str::to_string), metadata })
}

/// Parse `$vectorSearch` output documents into `(record, score)` in the returned (best first) order.
pub fn parse_hits(docs: &[Value], metric: DistanceMetric, euclidean_squared: bool) -> Result<Vec<(VectorRecord, f32)>> {
    docs.iter()
        .map(|d| {
            let s = d.get("score").and_then(Value::as_f64).ok_or_else(|| NexuraError::VectorStore("search result lacks a score".into()))?;
            Ok((record_from_doc(d)?, score_from_vector_search(metric, s, euclidean_squared)))
        })
        .collect()
}

/// Order records to follow the requested ids (first occurrence), skipping missing ones.
pub fn order_records_by_ids(ids: &[String], mut records: Vec<VectorRecord>) -> Vec<VectorRecord> {
    let mut out = Vec::with_capacity(records.len());
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if seen.insert(id.as_str()) {
            if let Some(pos) = records.iter().position(|r| &r.id == id) {
                out.push(records.swap_remove(pos));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_names() {
        let a = collection_name("nx_", "a-b");
        assert_ne!(a, collection_name("nx_", "a_b"));
        assert!(a.starts_with("nx_a_b_"));
        let evil = collection_name("nx_", "x$y.z\0");
        assert!(evil.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'), "{evil}");
    }

    #[test]
    fn index_definition_and_command() {
        let def = vector_index_definition(3, DistanceMetric::Dot, &["lang".into(), "meta.score".into()]).unwrap();
        assert_eq!(
            def,
            json!({"fields": [
                {"type": "vector", "path": "embedding", "numDimensions": 3, "similarity": "dotProduct"},
                {"type": "filter", "path": "metadata.lang"},
                {"type": "filter", "path": "metadata.meta.score"}
            ]})
        );
        let cmd = create_search_index_command("nx_docs", 1536, DistanceMetric::Cosine, &[]).unwrap();
        assert_eq!(
            cmd,
            json!({"createSearchIndexes": "nx_docs", "indexes": [{"name": "nexura_vector_index", "type": "vectorSearch",
                "definition": {"fields": [{"type": "vector", "path": "embedding", "numDimensions": 1536, "similarity": "cosine"}]}}]})
        );
        assert_eq!(similarity_name(DistanceMetric::Euclidean), "euclidean");
        assert!(vector_index_definition(0, DistanceMetric::Cosine, &[]).is_err());
        assert!(vector_index_definition(MAX_DIMENSIONS + 1, DistanceMetric::Cosine, &[]).is_err());
        assert!(vector_index_definition(3, DistanceMetric::Cosine, &["a..b".into()]).is_err());
    }

    #[test]
    fn index_readiness() {
        assert!(index_queryable(&[json!({"name": "nexura_vector_index", "queryable": true, "status": "READY"})]));
        assert!(!index_queryable(&[json!({"queryable": false, "status": "BUILDING"})]));
        assert!(!index_queryable(&[]));
        assert_eq!(list_search_index_pipeline(), vec![json!({"$listSearchIndexes": {"name": "nexura_vector_index"}})]);
    }

    #[test]
    fn registry_roundtrip() {
        let d = registry_doc("docs", "nx_docs_1", 3, DistanceMetric::Euclidean);
        assert_eq!(d, json!({"_id": "docs", "collection": "nx_docs_1", "dimensions": 3, "similarity": "euclidean"}));
        assert_eq!(parse_registry(&d).unwrap(), RegistryEntry { collection: "nx_docs_1".into(), dims: 3, metric: DistanceMetric::Euclidean });
        assert!(parse_registry(&json!({"collection": "x"})).is_err());
        assert!(parse_registry(&json!({"collection": "x", "dimensions": 3, "similarity": "hamming"})).is_err());
    }

    #[test]
    fn record_documents() {
        let mut m = Map::new();
        m.insert("k".into(), json!({"n": 1}));
        let r = VectorRecord::new("doc/1", vec![1.0, 0.5]).with_text("hi").with_metadata(m);
        assert_eq!(record_document(&r).unwrap(), json!({"_id": "doc/1", "embedding": [1.0, 0.5], "text": "hi", "metadata": {"k": {"n": 1}}}));
        let no_text = record_document(&VectorRecord::new("a", vec![0.25])).unwrap();
        assert!(no_text.get("text").is_none());
        assert!(record_document(&VectorRecord::new("", vec![1.0])).is_err());
        let back = record_from_doc(&record_document(&r).unwrap()).unwrap();
        assert_eq!(back, r);
        assert!(record_from_doc(&json!({"_id": 5})).is_err());
        assert!(record_from_doc(&json!({"_id": "a", "metadata": [1]})).is_err());
        assert!(record_from_doc(&json!({"_id": "a", "embedding": ["x"]})).is_err());
        assert_eq!(ids_filter(&["a".into(), "ü".into()]), json!({"_id": {"$in": ["a", "ü"]}}));
    }

    #[test]
    fn candidates() {
        assert_eq!(num_candidates(5, 20), 100);
        assert_eq!(num_candidates(600, 20), 10_000);
        assert_eq!(num_candidates(10_000, 20), 10_000);
        assert_eq!(num_candidates(7, 0), 7);
    }

    #[test]
    fn ann_pipeline_with_filter() {
        let p = SearchParams {
            vector: &[1.0, 0.5],
            top_k: 5,
            filter: Some(json!({"metadata.lang": {"$eq": "en"}})),
            exact: false,
            candidates_multiplier: 20,
            include_vectors: false,
        };
        assert_eq!(
            search_pipeline(&p).unwrap(),
            vec![
                json!({"$vectorSearch": {"index": "nexura_vector_index", "path": "embedding", "queryVector": [1.0, 0.5],
                    "numCandidates": 100, "limit": 5, "filter": {"metadata.lang": {"$eq": "en"}}}}),
                json!({"$project": {"_id": 1, "text": 1, "metadata": 1, "score": {"$meta": "vectorSearchScore"}}}),
            ]
        );
    }

    #[test]
    fn exact_pipeline_without_filter_and_with_vectors() {
        let p = SearchParams { vector: &[1.0], top_k: 3, filter: Some(json!({})), exact: true, candidates_multiplier: 20, include_vectors: true };
        let pl = search_pipeline(&p).unwrap();
        let stage = &pl[0]["$vectorSearch"];
        assert_eq!(stage["exact"], json!(true));
        assert!(stage.get("numCandidates").is_none() && stage.get("filter").is_none());
        assert_eq!(pl[1]["$project"]["embedding"], json!(1));
        let bad = SearchParams { top_k: 0, ..p.clone() };
        assert!(matches!(search_pipeline(&bad), Err(NexuraError::Validation(_))));
        let bad = SearchParams { top_k: MAX_CANDIDATES + 1, ..p };
        assert!(matches!(search_pipeline(&bad), Err(NexuraError::Validation(_))));
    }

    #[test]
    fn score_conversion() {
        // cosine: s = (1 + cos) / 2
        assert!((score_from_vector_search(DistanceMetric::Cosine, 1.0, true) - 1.0).abs() < 1e-6);
        assert!((score_from_vector_search(DistanceMetric::Cosine, 0.5, true)).abs() < 1e-6);
        assert!((score_from_vector_search(DistanceMetric::Cosine, 0.0, true) + 1.0).abs() < 1e-6);
        assert!((score_from_vector_search(DistanceMetric::Dot, 0.75, true) - 0.5).abs() < 1e-6);
        // euclidean (squared): s = 1/(1+d^2); d = 2 -> s = 0.2 -> score 1/3
        assert!((score_from_vector_search(DistanceMetric::Euclidean, 0.2, true) - 1.0 / 3.0).abs() < 1e-6);
        // euclidean (plain): s = 1/(1+d); d = 3 -> s = 0.25 -> score 0.25
        assert!((score_from_vector_search(DistanceMetric::Euclidean, 0.25, false) - 0.25).abs() < 1e-6);
        assert_eq!(score_from_vector_search(DistanceMetric::Euclidean, 1.0, true), 1.0);
        assert_eq!(score_from_vector_search(DistanceMetric::Euclidean, 0.0, true), 0.0);
        // agrees with the reference metric on a cosine example
        let (a, b) = ([1.0f32, 0.1], [0.8f32, 0.6]);
        let cos = DistanceMetric::Cosine.score(&a, &b);
        assert!((score_from_vector_search(DistanceMetric::Cosine, f64::from((1.0 + cos) / 2.0), true) - cos).abs() < 1e-6);
    }

    #[test]
    fn parses_hits() {
        let docs = vec![
            json!({"_id": "a", "text": "t", "metadata": {"k": 1}, "score": 0.9, "embedding": [1.0, 2.0]}),
            json!({"_id": "b", "metadata": {}, "score": 0.5}),
        ];
        let hits = parse_hits(&docs, DistanceMetric::Cosine, true).unwrap();
        assert_eq!(hits[0].0.id, "a");
        assert_eq!(hits[0].0.vector, vec![1.0, 2.0]);
        assert!((hits[0].1 - 0.8).abs() < 1e-6);
        assert!(hits[1].0.text.is_none() && hits[1].0.vector.is_empty());
        assert!(parse_hits(&[json!({"_id": "a"})], DistanceMetric::Cosine, true).is_err());
    }

    #[test]
    fn ordering() {
        let recs = vec![VectorRecord::new("x", vec![]), VectorRecord::new("y", vec![]), VectorRecord::new("z", vec![])];
        let ids = ["z".to_string(), "nope".to_string(), "x".to_string(), "z".to_string()];
        assert_eq!(order_records_by_ids(&ids, recs).iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["z", "x"]);
    }
}
