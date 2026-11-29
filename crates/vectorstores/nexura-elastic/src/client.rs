//! The Elasticsearch / OpenSearch client.
//!
//! Endpoints: `HEAD|PUT|DELETE /{index}` (create index with a vector mapping:
//! <https://www.elastic.co/docs/reference/elasticsearch/mapping-reference/dense-vector>;
//! OpenSearch `knn_vector` with `index.knn: true`:
//! <https://docs.opensearch.org/latest/mappings/supported-field-types/knn-vector/>),
//! `GET /{index}/_mapping`, `POST /_bulk?refresh=wait_for` (NDJSON, `index` and `delete` actions),
//! `POST /{index}/_mget`, `POST /{index}/_search`, `POST /{index}/_count`.
//!
//! Search: Elasticsearch uses the top-level `knn` option (`field`, `query_vector`, `k`,
//! `num_candidates`, `filter`; <https://www.elastic.co/docs/solutions/search/vector/knn>);
//! OpenSearch uses the query clause `{"knn": {"vector": {"vector": [..], "k": k, "filter": ..}}}`
//! (<https://docs.opensearch.org/latest/query-dsl/specialized/k-nn/index/>), which filters *inside*
//! the k-NN search on the Lucene and Faiss engines (the legacy `nmslib` engine, which cannot, is
//! not offered).
//!
//! Index layout: `vector` (`dense_vector` / `knn_vector`), `text` (stored in `_source` only) and
//! `metadata` (object). Dynamic templates map every `metadata.*` string (and string array element)
//! to `keyword` (`ignore_above` 1024) and every integer/float to `double`, so conformance-style
//! data such as `2020` and `2019.5` in one field works and `term` matches are exact. `null`
//! metadata is kept in `_source` (exact round trip) but not indexed, so it is not "present".
//! The record id is the document `_id` (percent-encoded in URLs).
//!
//! Visibility: bulk writes use `refresh=wait_for`, so the next search/count sees them.
//! Index names must be valid Elasticsearch names (lowercase etc.), see [`valid_index_name`].
//!
//! Similarity: Elasticsearch `cosine`, `l2_norm`, and `max_inner_product` for Dot (not
//! `dot_product`, which requires unit vectors); OpenSearch `cosinesimil`, `l2`, `innerproduct`.
//!
//! Scores: raw `_score` is a normalised positive number. Elasticsearch (documented): cosine
//! `(1+cos)/2`, l2_norm `1/(1+d^2)`, max_inner_product `ip+1` for `ip >= 0` else `1/(1-ip)`.
//! They are inverted to the portable convention (`cos`, `1/(1+d)`, `ip`). OpenSearch, Lucene
//! engine: same formulas; Faiss engine: cosine `1+cos`, l2 `1/(1+d^2)`, innerproduct as above.
//! The OpenSearch formulas are from recall of its "spaces" table (the docs pages could not be
//! retrieved), see the README.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use nexura_core::http::{safe_error_snippet, DynTransport, HttpRequest, Method, ReqwestTransport};
use nexura_core::vectorstore::validate_records;
use nexura_core::{
    CollectionConfig, DistanceMetric, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use parking_lot::Mutex;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Value};

use crate::config::{Dialect, ElasticConfig, OpenSearchEngine};
use crate::filter::to_elastic_filter;

const PROVIDER: &str = "elastic";
const PATH_ENCODE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
const MAX_K: usize = 10_000;
const MGET_CHUNK: usize = 1000;

#[derive(Debug, Clone, Copy)]
struct CollInfo {
    dims: usize,
    metric: DistanceMetric,
}

struct Reply {
    status: u16,
    body: Value,
}

/// A [`VectorStore`] backed by Elasticsearch or OpenSearch.
pub struct ElasticStore {
    config: ElasticConfig,
    transport: DynTransport,
    cache: Mutex<HashMap<String, CollInfo>>,
}

impl std::fmt::Debug for ElasticStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ElasticStore").field("config", &self.config).finish()
    }
}

/// Whether `name` is a legal Elasticsearch/OpenSearch index name (lowercase, no
/// `\ / * ? " < > | space , # :`, not starting with `-`, `_` or `+`, not `.`/`..`, at most 255 bytes).
pub fn valid_index_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.starts_with(['-', '_', '+'])
        && !name.chars().any(|c| c.is_uppercase() || c.is_control() || "\\/*?\"<>| ,#:".contains(c))
}

fn check_index(name: &str) -> Result<()> {
    if valid_index_name(name) {
        Ok(())
    } else {
        Err(NexuraError::validation(format!(
            "'{name}' is not a valid Elasticsearch/OpenSearch index name (lowercase, no spaces or \\ / * ? \" < > | , # :, not starting with - _ +)"
        )))
    }
}

fn similarity_name(dialect: Dialect, m: DistanceMetric) -> &'static str {
    match (dialect, m) {
        (Dialect::Elasticsearch, DistanceMetric::Cosine) => "cosine",
        (Dialect::Elasticsearch, DistanceMetric::Dot) => "max_inner_product",
        (Dialect::Elasticsearch, DistanceMetric::Euclidean) => "l2_norm",
        (Dialect::OpenSearch, DistanceMetric::Cosine) => "cosinesimil",
        (Dialect::OpenSearch, DistanceMetric::Dot) => "innerproduct",
        (Dialect::OpenSearch, DistanceMetric::Euclidean) => "l2",
    }
}

fn parse_similarity(s: &str) -> Result<DistanceMetric> {
    match s {
        "cosine" | "cosinesimil" => Ok(DistanceMetric::Cosine),
        "max_inner_product" | "innerproduct" => Ok(DistanceMetric::Dot),
        "l2_norm" | "l2" => Ok(DistanceMetric::Euclidean),
        other => Err(NexuraError::VectorStore(format!("index uses unsupported similarity '{other}' (dot_product requires unit vectors and is not managed)"))),
    }
}

/// Convert a raw `_score` back to the portable "higher is better" similarity.
fn to_score(dialect: Dialect, engine: OpenSearchEngine, metric: DistanceMetric, s: f64) -> f32 {
    let v = match metric {
        DistanceMetric::Cosine => match (dialect, engine) {
            (Dialect::OpenSearch, OpenSearchEngine::Faiss) => s - 1.0,
            _ => 2.0 * s - 1.0,
        },
        DistanceMetric::Dot => {
            if s >= 1.0 {
                s - 1.0
            } else if s > 0.0 {
                1.0 - 1.0 / s
            } else {
                f64::NEG_INFINITY
            }
        }
        DistanceMetric::Euclidean => {
            let d = if s <= 0.0 { f64::INFINITY } else { (1.0 / s - 1.0).max(0.0).sqrt() };
            1.0 / (1.0 + d)
        }
    };
    v as f32
}

fn parse_dims(msg: &str) -> Option<(usize, usize)> {
    // "...different number of dimensions [2] than defined in the mapping [3]" (actual, expected)
    let mut nums = msg.split('[').skip(1).filter_map(|s| s.split(']').next()?.parse::<usize>().ok());
    let actual = nums.next()?;
    let expected = nums.next()?;
    Some((expected, actual))
}

impl ElasticStore {
    /// Store using the shared reqwest transport.
    pub fn new(config: ElasticConfig) -> Self {
        Self::with_transport(config, ReqwestTransport::shared())
    }

    /// Store configured from the environment for `dialect` (see [`ElasticConfig::from_env`]).
    pub fn from_env(dialect: Dialect) -> Self {
        Self::new(ElasticConfig::from_env(dialect))
    }

    /// Store with an injected transport (tests use `MockTransport`).
    pub fn with_transport(config: ElasticConfig, transport: DynTransport) -> Self {
        Self { config, transport, cache: Mutex::new(HashMap::new()) }
    }

    /// The configuration in use.
    pub fn config(&self) -> &ElasticConfig {
        &self.config
    }

    fn secrets(&self) -> Vec<String> {
        self.config.auth.secrets()
    }

    fn idx_path(index: &str) -> String {
        format!("/{}", utf8_percent_encode(index, PATH_ENCODE))
    }

    async fn send(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Reply> {
        self.send_raw(method, path, body.map(|b| (b.to_string().into_bytes(), "application/json"))).await
    }

    async fn send_raw(&self, method: Method, path: &str, body: Option<(Vec<u8>, &str)>) -> Result<Reply> {
        let mut req = HttpRequest::new(method, format!("{}{}", self.config.url, path)).timeout(self.config.timeout).header("accept", "application/json");
        if let Some(h) = self.config.auth.header() {
            req = req.header("authorization", h);
        }
        if let Some((b, ct)) = body {
            req = req.header("content-type", ct).body(Bytes::from(b));
        }
        let resp = self.transport.send(req).await?;
        let status = resp.status;
        let text = resp.text().await?;
        let secrets = self.secrets();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let body = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": safe_error_snippet(&text, &refs)}))
        };
        Ok(Reply { status, body })
    }

    fn error(&self, status: u16, body: &Value) -> NexuraError {
        let etype = body.pointer("/error/type").and_then(Value::as_str);
        let reason = body.pointer("/error/reason").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| body.to_string());
        self.error_from(status, etype, &reason)
    }

    fn error_from(&self, status: u16, etype: Option<&str>, reason: &str) -> NexuraError {
        let secrets = self.secrets();
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let message = format!("HTTP {status}{}: {}", etype.map(|t| format!(" ({t})")).unwrap_or_default(), safe_error_snippet(reason, &refs));
        let provider = PROVIDER.to_string();
        if let Some((expected, actual)) = parse_dims(reason).filter(|_| reason.contains("dimensions")) {
            return NexuraError::DimensionMismatch { expected, actual };
        }
        match status {
            401 | 403 => NexuraError::ProviderAuth { provider, message },
            404 => NexuraError::NotFound(message),
            409 => NexuraError::Conflict(message),
            429 => NexuraError::ProviderRateLimited { provider, message, retry_after: None, quota_exceeded: false },
            400..=499 => NexuraError::ProviderClient { provider, status, message, code: etype.map(str::to_string) },
            500.. => NexuraError::ProviderServer { provider, status, message },
            _ => NexuraError::VectorStore(message),
        }
    }

    async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let r = self.send(method, path, body).await?;
        if (200..300).contains(&r.status) { Ok(r.body) } else { Err(self.error(r.status, &r.body)) }
    }

    /// `_bulk` with NDJSON; returns the per-item results. Any item error becomes a typed error.
    async fn bulk(&self, lines: Vec<Value>) -> Result<Vec<Value>> {
        let mut nd = String::new();
        for l in &lines {
            nd.push_str(&l.to_string());
            nd.push('\n');
        }
        let r = self.send_raw(Method::Post, "/_bulk?refresh=wait_for", Some((nd.into_bytes(), "application/x-ndjson"))).await?;
        if !(200..300).contains(&r.status) {
            return Err(self.error(r.status, &r.body));
        }
        let items = r.body.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
        if r.body.get("errors").and_then(Value::as_bool).unwrap_or(false) {
            for item in &items {
                let Some(action) = item.as_object().and_then(|o| o.values().next()) else { continue };
                if let Some(err) = action.get("error") {
                    let status = action.get("status").and_then(Value::as_u64).unwrap_or(500) as u16;
                    let etype = err.get("type").and_then(Value::as_str);
                    let reason = err.get("reason").and_then(Value::as_str).unwrap_or("bulk item failed");
                    return Err(self.error_from(status, etype, reason));
                }
            }
            return Err(NexuraError::VectorStore("bulk request reported errors".into()));
        }
        Ok(items)
    }

    async fn index_exists(&self, index: &str) -> Result<bool> {
        let r = self.send(Method::Head, &Self::idx_path(index), None).await?;
        match r.status {
            200..=299 => Ok(true),
            404 => Ok(false),
            s => Err(self.error(s, &r.body)),
        }
    }

    async fn read_info(&self, index: &str) -> Result<CollInfo> {
        let body = self.call(Method::Get, &format!("{}/_mapping", Self::idx_path(index)), None).await?;
        let vector = body
            .as_object()
            .and_then(|o| o.values().next())
            .and_then(|i| i.pointer("/mappings/properties/vector"))
            .ok_or_else(|| NexuraError::VectorStore(format!("index '{index}' has no `vector` mapping (not created by nexura-elastic?)")))?;
        let (dims, sim) = match self.config.dialect {
            Dialect::Elasticsearch => (
                vector.get("dims").and_then(Value::as_u64),
                vector.get("similarity").and_then(Value::as_str).unwrap_or("cosine").to_string(),
            ),
            Dialect::OpenSearch => (
                vector.get("dimension").and_then(Value::as_u64),
                vector
                    .pointer("/method/space_type")
                    .or_else(|| vector.get("space_type"))
                    .and_then(Value::as_str)
                    .unwrap_or("l2")
                    .to_string(),
            ),
        };
        let dims = dims.ok_or_else(|| NexuraError::VectorStore(format!("index '{index}': cannot read vector dimensions")))?;
        Ok(CollInfo { dims: dims as usize, metric: parse_similarity(&sim)? })
    }

    async fn info(&self, index: &str) -> Result<CollInfo> {
        check_index(index)?;
        if let Some(i) = self.cache.lock().get(index).copied() {
            return Ok(i);
        }
        if !self.index_exists(index).await? {
            return Err(NexuraError::NotFound(format!("collection '{index}' does not exist")));
        }
        let i = self.read_info(index).await?;
        self.cache.lock().insert(index.to_string(), i);
        Ok(i)
    }

    fn verify(config: &CollectionConfig, existing: CollInfo) -> Result<()> {
        if existing.dims != config.dimensions {
            return Err(NexuraError::DimensionMismatch { expected: existing.dims, actual: config.dimensions });
        }
        if existing.metric != config.metric {
            return Err(NexuraError::Conflict(format!(
                "collection '{}' exists with metric {:?}, requested {:?}",
                config.name, existing.metric, config.metric
            )));
        }
        Ok(())
    }

    fn create_body(&self, config: &CollectionConfig) -> Value {
        let sim = similarity_name(self.config.dialect, config.metric);
        let (settings, vector) = match self.config.dialect {
            Dialect::Elasticsearch => (
                json!({}),
                json!({"type": "dense_vector", "dims": config.dimensions, "index": true, "similarity": sim, "index_options": {"type": "hnsw"}}),
            ),
            Dialect::OpenSearch => (
                json!({"index.knn": true}),
                json!({"type": "knn_vector", "dimension": config.dimensions,
                       "method": {"name": "hnsw", "engine": self.config.engine.name(), "space_type": sim}}),
            ),
        };
        let kw = json!({"type": "keyword", "ignore_above": 1024});
        json!({
            "settings": settings,
            "mappings": {
                "dynamic_templates": [
                    {"metadata_strings": {"path_match": "metadata.*", "match_mapping_type": "string", "mapping": kw}},
                    {"metadata_longs": {"path_match": "metadata.*", "match_mapping_type": "long", "mapping": {"type": "double"}}},
                    {"metadata_doubles": {"path_match": "metadata.*", "match_mapping_type": "double", "mapping": {"type": "double"}}}
                ],
                "properties": {
                    "vector": vector,
                    "text": {"type": "text", "index": false},
                    "metadata": {"type": "object", "dynamic": true}
                }
            }
        })
    }

    fn doc(r: &VectorRecord) -> Value {
        let mut d = json!({"vector": r.vector, "metadata": r.metadata});
        if let Some(t) = &r.text {
            d["text"] = json!(t);
        }
        d
    }

    fn vector_of(v: &Value) -> Option<Vec<f32>> {
        let arr = match v {
            Value::Array(a) if a.first().is_some_and(Value::is_array) => a[0].as_array()?,
            Value::Array(a) => a,
            _ => return None,
        };
        Some(arr.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect())
    }

    fn record(hit: &Value, id: &str) -> VectorRecord {
        let src = hit.get("_source").cloned().unwrap_or(Value::Null);
        let vector = src
            .get("vector")
            .and_then(Self::vector_of)
            .or_else(|| hit.pointer("/fields/vector").and_then(Self::vector_of))
            .unwrap_or_default();
        VectorRecord {
            id: id.to_string(),
            vector,
            text: src.get("text").and_then(Value::as_str).map(str::to_string),
            metadata: src.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default(),
        }
    }

    fn query_filter(filter: Option<&Filter>) -> Result<Value> {
        match filter {
            Some(f) => to_elastic_filter(f),
            None => Ok(json!({"match_all": {}})),
        }
    }
}

#[async_trait]
impl VectorStore for ElasticStore {
    fn backend(&self) -> &'static str {
        match self.config.dialect {
            Dialect::Elasticsearch => "elasticsearch",
            Dialect::OpenSearch => "opensearch",
        }
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        check_index(&config.name)?;
        if config.dimensions == 0 || config.dimensions > 4096 {
            return Err(NexuraError::validation("collection dimensions must be between 1 and 4096"));
        }
        let info = if self.index_exists(&config.name).await? {
            let existing = self.read_info(&config.name).await?;
            Self::verify(config, existing)?;
            existing
        } else {
            let r = self.send(Method::Put, &Self::idx_path(&config.name), Some(&self.create_body(config))).await?;
            match r.status {
                200..=299 => {}
                400 if r.body.pointer("/error/type").and_then(Value::as_str) == Some("resource_already_exists_exception") => {
                    let existing = self.read_info(&config.name).await?;
                    Self::verify(config, existing)?;
                }
                s => return Err(self.error(s, &r.body)),
            }
            CollInfo { dims: config.dimensions, metric: config.metric }
        };
        self.cache.lock().insert(config.name.clone(), info);
        Ok(())
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        check_index(name)?;
        self.cache.lock().remove(name);
        let r = self.send(Method::Delete, &Self::idx_path(name), None).await?;
        match r.status {
            200..=299 | 404 => Ok(()),
            s => Err(self.error(s, &r.body)),
        }
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        check_index(name)?;
        let e = self.index_exists(name).await?;
        if !e {
            self.cache.lock().remove(name);
        }
        Ok(e)
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let info = self.info(collection).await?;
        validate_records(&records, Some(info.dims))?;
        if records.iter().any(|r| r.id.len() > 512) {
            return Err(NexuraError::validation("Elasticsearch document ids are limited to 512 bytes"));
        }
        for chunk in records.chunks(self.config.batch_size) {
            let mut lines = Vec::with_capacity(chunk.len() * 2);
            for r in chunk {
                lines.push(json!({"index": {"_index": collection, "_id": r.id}}));
                lines.push(Self::doc(r));
            }
            self.bulk(lines).await?;
        }
        Ok(records.len())
    }

    async fn search(&self, collection: &str, query: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        let info = self.info(collection).await?;
        if query.vector.len() != info.dims {
            return Err(NexuraError::DimensionMismatch { expected: info.dims, actual: query.vector.len() });
        }
        if query.vector.iter().any(|x| !x.is_finite()) {
            return Err(NexuraError::validation("query vector has non-finite values"));
        }
        if query.top_k == 0 {
            return Ok(Vec::new());
        }
        let k = query.top_k.min(MAX_K);
        let filter = match &query.filter {
            Some(f) => Some(to_elastic_filter(f)?),
            None => None,
        };
        let mut body = match self.config.dialect {
            Dialect::Elasticsearch => {
                let mut knn = json!({"field": "vector", "query_vector": query.vector, "k": k, "num_candidates": (k * 2).clamp(100, MAX_K).max(k)});
                if let Some(f) = filter {
                    knn["filter"] = f;
                }
                json!({"size": k, "knn": knn})
            }
            Dialect::OpenSearch => {
                let mut inner = json!({"vector": query.vector, "k": k});
                if let Some(f) = filter {
                    inner["filter"] = f;
                }
                json!({"size": k, "query": {"knn": {"vector": inner}}})
            }
        };
        if query.include_vectors {
            if self.config.dialect == Dialect::Elasticsearch {
                // Elasticsearch 9 may exclude vectors from `_source`; `fields` always returns them
                body["fields"] = json!(["vector"]);
            }
        } else {
            body["_source"] = json!({"excludes": ["vector"]});
        }
        let resp = self.call(Method::Post, &format!("{}/_search", Self::idx_path(collection)), Some(&body)).await?;
        let hits = resp
            .pointer("/hits/hits")
            .and_then(Value::as_array)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "search response has no hits.hits".into() })?;
        let mut out = Vec::with_capacity(hits.len());
        for h in hits {
            let raw = h
                .get("_score")
                .and_then(Value::as_f64)
                .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "hit without _score".into() })?;
            let id = h
                .get("_id")
                .and_then(Value::as_str)
                .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "hit without _id".into() })?;
            let score = to_score(self.config.dialect, self.config.engine, info.metric, raw);
            if query.min_score.is_some_and(|m| score < m) {
                continue;
            }
            out.push(VectorSearchResult { record: Self::record(h, id), score });
        }
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        Ok(out)
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        check_index(collection)?;
        let mut by_id: HashMap<String, VectorRecord> = HashMap::new();
        for chunk in ids.chunks(MGET_CHUNK) {
            let resp = self.call(Method::Post, &format!("{}/_mget", Self::idx_path(collection)), Some(&json!({"ids": chunk}))).await?;
            let docs = resp
                .get("docs")
                .and_then(Value::as_array)
                .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "_mget response has no docs".into() })?;
            let mut missing_vectors = Vec::new();
            for d in docs {
                if !d.get("found").and_then(Value::as_bool).unwrap_or(false) {
                    continue;
                }
                let Some(id) = d.get("_id").and_then(Value::as_str) else { continue };
                let r = Self::record(d, id);
                if r.vector.is_empty() {
                    missing_vectors.push(id.to_string());
                }
                by_id.insert(id.to_string(), r);
            }
            if !missing_vectors.is_empty() && self.config.dialect == Dialect::Elasticsearch {
                // vectors excluded from `_source` (Elasticsearch 9 default): fetch through `fields`
                let body = json!({"size": missing_vectors.len(), "query": {"ids": {"values": missing_vectors}}, "_source": false, "fields": ["vector"]});
                let resp = self.call(Method::Post, &format!("{}/_search", Self::idx_path(collection)), Some(&body)).await?;
                for h in resp.pointer("/hits/hits").and_then(Value::as_array).into_iter().flatten() {
                    if let (Some(id), Some(v)) = (h.get("_id").and_then(Value::as_str), h.pointer("/fields/vector").and_then(Self::vector_of)) {
                        if let Some(r) = by_id.get_mut(id) {
                            r.vector = v;
                        }
                    }
                }
            }
        }
        Ok(ids.iter().filter_map(|i| by_id.get(i).cloned()).collect())
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        check_index(collection)?;
        let mut deleted = 0;
        for chunk in ids.chunks(self.config.batch_size) {
            let lines = chunk.iter().map(|i| json!({"delete": {"_index": collection, "_id": i}})).collect();
            let items = self.bulk(lines).await?;
            deleted += items.iter().filter(|i| i.pointer("/delete/result").and_then(Value::as_str) == Some("deleted")).count();
        }
        Ok(deleted)
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        check_index(collection)?;
        let body = json!({"query": Self::query_filter(filter)?});
        let resp = self.call(Method::Post, &format!("{}/_count", Self::idx_path(collection)), Some(&body)).await?;
        resp.get("count")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "_count response has no count".into() })
    }
}

/// Convenience: box a store as `Arc<dyn VectorStore>`.
impl From<ElasticStore> for Arc<dyn VectorStore> {
    fn from(s: ElasticStore) -> Self {
        Arc::new(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ElasticAuth;
    use nexura_core::http::{MockResponse, MockTransport};
    use serde_json::Map;

    fn es(auth: ElasticAuth) -> (ElasticStore, MockTransport) {
        let mock = MockTransport::new();
        (ElasticStore::with_transport(ElasticConfig::elasticsearch("http://es:9200/").with_auth(auth), mock.clone().arc()), mock)
    }

    fn os(engine: OpenSearchEngine) -> (ElasticStore, MockTransport) {
        let mock = MockTransport::new();
        let cfg = ElasticConfig::opensearch("http://os:9200").with_auth(ElasticAuth::Bearer("tok".into())).with_engine(engine);
        (ElasticStore::with_transport(cfg, mock.clone().arc()), mock)
    }

    fn mapping_es(dims: usize, sim: &str) -> MockResponse {
        MockResponse::json(200, json!({"idx": {"mappings": {"properties": {"vector": {"type": "dense_vector", "dims": dims, "similarity": sim}}}}}))
    }

    fn mapping_os(dims: usize, sp: &str) -> MockResponse {
        MockResponse::json(200, json!({"idx": {"mappings": {"properties": {"vector": {"type": "knn_vector", "dimension": dims, "method": {"name": "hnsw", "space_type": sp}}}}}}))
    }

    fn bulk_ok(n: usize) -> MockResponse {
        MockResponse::json(200, json!({"errors": false, "items": (0..n).map(|_| json!({"index": {"status": 200}})).collect::<Vec<_>>()}))
    }

    #[test]
    fn index_names() {
        assert!(valid_index_name("nxconf_life_abc123"));
        assert!(valid_index_name("docs-1.v2"));
        for bad in ["", "Docs", "_x", "-x", "a b", "a/b", "a,b", ".."] {
            assert!(!valid_index_name(bad), "{bad}");
        }
    }

    #[test]
    fn score_conversions_match_reference_metrics() {
        let (q, v) = ([1.0f32, 0.1], [0.8f32, 0.6]);
        let (cos, dot, euc) = (DistanceMetric::Cosine.score(&q, &v), DistanceMetric::Dot.score(&q, &v), DistanceMetric::Euclidean.score(&q, &v));
        let d2: f64 = q.iter().zip(&v).map(|(a, b)| ((a - b) * (a - b)) as f64).sum();
        let l = OpenSearchEngine::Lucene;
        for dialect in [Dialect::Elasticsearch, Dialect::OpenSearch] {
            assert!((to_score(dialect, l, DistanceMetric::Cosine, (1.0 + cos as f64) / 2.0) - cos).abs() < 1e-5);
            assert!((to_score(dialect, l, DistanceMetric::Euclidean, 1.0 / (1.0 + d2)) - euc).abs() < 1e-5);
            // dot: positive and negative inner products
            assert!((to_score(dialect, l, DistanceMetric::Dot, dot as f64 + 1.0) - dot).abs() < 1e-5);
            assert!((to_score(dialect, l, DistanceMetric::Dot, 1.0 / (1.0 + 2.5)) - (-2.5)).abs() < 1e-5);
        }
        assert!((to_score(Dialect::OpenSearch, OpenSearchEngine::Faiss, DistanceMetric::Cosine, 1.0 + cos as f64) - cos).abs() < 1e-5);
        assert_eq!(to_score(Dialect::Elasticsearch, l, DistanceMetric::Euclidean, 1.0), 1.0);
    }

    #[tokio::test]
    async fn es_create_index_body_and_auth() {
        let (s, m) = es(ElasticAuth::ApiKey("QUJD".into()));
        m.push(MockResponse::text(404, ""));
        m.push(MockResponse::json(200, json!({"acknowledged": true})));
        s.ensure_collection(&CollectionConfig { name: "docs".into(), dimensions: 4, metric: DistanceMetric::Dot }).await.unwrap();
        let reqs = m.requests();
        assert_eq!((reqs[0].method, reqs[0].url.as_str()), (Method::Head, "http://es:9200/docs"));
        assert_eq!((reqs[1].method, reqs[1].url.as_str()), (Method::Put, "http://es:9200/docs"));
        let b = reqs[1].json_body().unwrap();
        assert_eq!(b["settings"], json!({}));
        assert_eq!(
            b["mappings"]["properties"]["vector"],
            json!({"type": "dense_vector", "dims": 4, "index": true, "similarity": "max_inner_product", "index_options": {"type": "hnsw"}})
        );
        assert_eq!(b["mappings"]["dynamic_templates"][0]["metadata_strings"]["mapping"]["type"], "keyword");
        assert_eq!(b["mappings"]["dynamic_templates"][1]["metadata_longs"]["mapping"]["type"], "double");
        for r in &reqs {
            assert_eq!(r.header_value("authorization"), Some("ApiKey QUJD"));
        }
    }

    #[tokio::test]
    async fn os_create_index_body_for_both_engines() {
        for (engine, name) in [(OpenSearchEngine::Lucene, "lucene"), (OpenSearchEngine::Faiss, "faiss")] {
            let (s, m) = os(engine);
            m.push(MockResponse::text(404, ""));
            m.push(MockResponse::json(200, json!({"acknowledged": true})));
            s.ensure_collection(&CollectionConfig::new("docs", 3)).await.unwrap();
            let r = &m.requests()[1];
            let b = r.json_body().unwrap();
            assert_eq!(b["settings"], json!({"index.knn": true}));
            assert_eq!(
                b["mappings"]["properties"]["vector"],
                json!({"type": "knn_vector", "dimension": 3, "method": {"name": "hnsw", "engine": name, "space_type": "cosinesimil"}})
            );
            assert_eq!(r.header_value("authorization"), Some("Bearer tok"));
        }
        assert_eq!(os(OpenSearchEngine::Lucene).0.backend(), "opensearch");
        assert_eq!(es(ElasticAuth::None).0.backend(), "elasticsearch");
    }

    #[tokio::test]
    async fn ensure_existing_checks_config_for_both_dialects() {
        let (s, m) = es(ElasticAuth::None);
        m.push(MockResponse::text(200, ""));
        m.push(mapping_es(3, "cosine"));
        s.ensure_collection(&CollectionConfig::new("idx", 3)).await.unwrap();
        assert_eq!(m.requests()[1].url, "http://es:9200/idx/_mapping");
        m.push(MockResponse::text(200, ""));
        m.push(mapping_es(3, "cosine"));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("idx", 5)).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 3, actual: 5 }));
        m.push(MockResponse::text(200, ""));
        m.push(mapping_es(3, "l2_norm"));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("idx", 3)).await.unwrap_err(), NexuraError::Conflict(_)));
        let (o, om) = os(OpenSearchEngine::Lucene);
        om.push(MockResponse::text(200, ""));
        om.push(mapping_os(2, "innerproduct"));
        o.ensure_collection(&CollectionConfig { name: "idx".into(), dimensions: 2, metric: DistanceMetric::Dot }).await.unwrap();
        for bad in ["", "Upper", "a b"] {
            assert!(matches!(s.ensure_collection(&CollectionConfig::new(bad, 3)).await.unwrap_err(), NexuraError::Validation(_)));
        }
    }

    #[tokio::test]
    async fn collection_lifecycle_calls() {
        let (s, m) = es(ElasticAuth::None);
        m.push(MockResponse::text(200, ""));
        assert!(s.collection_exists("c").await.unwrap());
        m.push(MockResponse::text(404, ""));
        assert!(!s.collection_exists("c").await.unwrap());
        m.push(MockResponse::json(200, json!({"acknowledged": true})));
        s.delete_collection("c").await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!((r.method, r.url.as_str()), (Method::Delete, "http://es:9200/c"));
        m.push(MockResponse::json(404, json!({"error": {"type": "index_not_found_exception", "reason": "x"}})));
        s.delete_collection("c").await.unwrap();
    }

    #[tokio::test]
    async fn upsert_sends_ndjson_bulk_with_refresh() {
        let (s, m) = es(ElasticAuth::None);
        let s = ElasticStore::with_transport(s.config.clone().with_batch_size(2), m.clone().arc());
        m.push(MockResponse::text(200, ""));
        m.push(mapping_es(2, "cosine"));
        m.push(bulk_ok(2));
        m.push(bulk_ok(1));
        let mut meta = Map::new();
        meta.insert("lang".into(), json!("en"));
        let recs = vec![
            VectorRecord::new("doc/1", vec![1.0, 0.0]).with_text("hello").with_metadata(meta),
            VectorRecord::new("a", vec![0.0, 1.0]),
            VectorRecord::new("ünï", vec![0.5, 0.5]),
        ];
        assert_eq!(s.upsert("docs", recs).await.unwrap(), 3);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[2].url, "http://es:9200/_bulk?refresh=wait_for");
        assert_eq!(reqs[2].header_value("content-type"), Some("application/x-ndjson"));
        let body = String::from_utf8(reqs[2].body.clone().unwrap().to_vec()).unwrap();
        let lines: Vec<Value> = body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(body.ends_with('\n'));
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], json!({"index": {"_index": "docs", "_id": "doc/1"}}));
        assert_eq!(lines[1], json!({"vector": [1.0, 0.0], "metadata": {"lang": "en"}, "text": "hello"}));
        assert_eq!(lines[3], json!({"vector": [0.0, 1.0], "metadata": {}}));
        let n = m.requests().len();
        assert!(matches!(s.upsert("docs", vec![VectorRecord::new("x", vec![1.0])]).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 2, actual: 1 }));
        assert_eq!(s.upsert("docs", vec![]).await.unwrap(), 0);
        assert_eq!(m.requests().len(), n);
    }

    fn hit(id: &str, score: f64, v: Option<Vec<f32>>) -> Value {
        let mut src = json!({"text": format!("t-{id}"), "metadata": {"k": 1}});
        if let Some(v) = v {
            src["vector"] = json!(v);
        }
        json!({"_id": id, "_score": score, "_source": src})
    }

    #[tokio::test]
    async fn es_search_request_and_scores() {
        let (s, m) = es(ElasticAuth::None);
        m.push(MockResponse::text(200, ""));
        m.push(mapping_es(2, "cosine"));
        m.push(MockResponse::json(200, json!({"hits": {"hits": [hit("a", 0.95, None), hit("b", 0.7, None), hit("c", 0.55, None)]}})));
        let mut q = VectorSearchQuery::new(vec![1.0, 0.0], 5).with_filter(Filter::eq("lang", "en"));
        q.min_score = Some(0.2);
        let r = s.search("docs", &q).await.unwrap();
        assert_eq!(r.iter().map(|x| x.record.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert!((r[0].score - 0.9).abs() < 1e-6 && (r[1].score - 0.4).abs() < 1e-6);
        assert_eq!(r[0].record.text.as_deref(), Some("t-a"));
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "http://es:9200/docs/_search");
        assert_eq!(
            req.json_body().unwrap(),
            json!({"size": 5, "_source": {"excludes": ["vector"]},
                   "knn": {"field": "vector", "query_vector": [1.0, 0.0], "k": 5, "num_candidates": 100,
                           "filter": {"term": {"metadata.lang": "en"}}}})
        );
    }

    #[tokio::test]
    async fn os_search_uses_knn_query_clause_and_faiss_scores() {
        let (s, m) = os(OpenSearchEngine::Faiss);
        m.push(MockResponse::text(200, ""));
        m.push(mapping_os(2, "cosinesimil"));
        m.push(MockResponse::json(200, json!({"hits": {"hits": [hit("a", 1.9, Some(vec![1.0, 0.0])), hit("b", 1.4, None)]}})));
        let mut q = VectorSearchQuery::new(vec![1.0, 0.0], 2).with_filter(Filter::Gt { field: "n".into(), value: 1.0 });
        q.include_vectors = true;
        let r = s.search("docs", &q).await.unwrap();
        assert!((r[0].score - 0.9).abs() < 1e-6 && (r[1].score - 0.4).abs() < 1e-6);
        assert_eq!(r[0].record.vector, vec![1.0, 0.0]);
        assert_eq!(
            m.last_request().unwrap().json_body().unwrap(),
            json!({"size": 2, "query": {"knn": {"vector": {"vector": [1.0, 0.0], "k": 2,
                   "filter": {"range": {"metadata.n": {"gt": 1.0}}}}}}})
        );
    }

    #[tokio::test]
    async fn es_include_vectors_uses_fields_and_k_is_clamped() {
        let (s, m) = es(ElasticAuth::None);
        m.push(MockResponse::text(200, ""));
        m.push(mapping_es(2, "l2_norm"));
        m.push(MockResponse::json(200, json!({"hits": {"hits": [
            {"_id": "n", "_score": 1.0, "_source": {"metadata": {}}, "fields": {"vector": [[0.0, 0.0]]}},
            hit("f", 0.2, None)]}})));
        let mut q = VectorSearchQuery::new(vec![0.0, 0.0], 50_000);
        q.include_vectors = true;
        let r = s.search("docs", &q).await.unwrap();
        assert!((r[0].score - 1.0).abs() < 1e-6);
        assert!((r[1].score - 1.0 / 3.0).abs() < 1e-5); // 1/(1+d^2)=0.2 -> d=2
        assert_eq!(r[0].record.vector, vec![0.0, 0.0]);
        let b = m.last_request().unwrap().json_body().unwrap();
        assert_eq!(b["fields"], json!(["vector"]));
        assert!(b.get("_source").is_none());
        assert_eq!((b["knn"]["k"].as_u64(), b["knn"]["num_candidates"].as_u64()), (Some(10_000), Some(10_000)));
        let n = m.requests().len();
        assert!(matches!(s.search("docs", &VectorSearchQuery::new(vec![1.0], 1)).await.unwrap_err(), NexuraError::DimensionMismatch { .. }));
        assert!(s.search("docs", &VectorSearchQuery::new(vec![1.0, 1.0], 0)).await.unwrap().is_empty());
        assert_eq!(m.requests().len(), n);
    }

    #[tokio::test]
    async fn get_uses_mget_and_falls_back_to_fields_for_vectors() {
        let (s, m) = es(ElasticAuth::None);
        m.push(MockResponse::json(200, json!({"docs": [
            {"_id": "b", "found": true, "_source": {"vector": [1.0, 2.0], "metadata": {}}},
            {"_id": "zz", "found": false},
            {"_id": "a", "found": true, "_source": {"text": "x", "metadata": {"i": 1}}}]})));
        m.push(MockResponse::json(200, json!({"hits": {"hits": [{"_id": "a", "fields": {"vector": [[3.0, 4.0]]}}]}})));
        let got = s.get("c", &["a".into(), "zz".into(), "b".into()]).await.unwrap();
        assert_eq!(got.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(got[0].vector, vec![3.0, 4.0]);
        assert_eq!(got[0].text.as_deref(), Some("x"));
        let reqs = m.requests();
        assert_eq!(reqs[0].url, "http://es:9200/c/_mget");
        assert_eq!(reqs[0].json_body().unwrap(), json!({"ids": ["a", "zz", "b"]}));
        assert_eq!(
            reqs[1].json_body().unwrap(),
            json!({"size": 1, "query": {"ids": {"values": ["a"]}}, "_source": false, "fields": ["vector"]})
        );
        assert!(s.get("c", &[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn delete_and_count_requests() {
        let (s, m) = os(OpenSearchEngine::Lucene);
        m.push(MockResponse::json(200, json!({"errors": false, "items": [{"delete": {"result": "deleted", "status": 200}}, {"delete": {"result": "not_found", "status": 404}}]})));
        assert_eq!(s.delete("c", &["a".into(), "b".into()]).await.unwrap(), 1);
        let r = m.last_request().unwrap();
        assert_eq!(r.url, "http://os:9200/_bulk?refresh=wait_for");
        let body = String::from_utf8(r.body.unwrap().to_vec()).unwrap();
        assert_eq!(body, "{\"delete\":{\"_index\":\"c\",\"_id\":\"a\"}}\n{\"delete\":{\"_index\":\"c\",\"_id\":\"b\"}}\n");
        assert_eq!(s.delete("c", &[]).await.unwrap(), 0);

        m.push(MockResponse::json(200, json!({"count": 7})));
        assert_eq!(s.count("c", None).await.unwrap(), 7);
        let r = m.last_request().unwrap();
        assert_eq!(r.url, "http://os:9200/c/_count");
        assert_eq!(r.json_body().unwrap(), json!({"query": {"match_all": {}}}));
        m.push(MockResponse::json(200, json!({"count": 2})));
        s.count("c", Some(&Filter::Exists { field: "t".into() })).await.unwrap();
        assert_eq!(m.last_request().unwrap().json_body().unwrap(), json!({"query": {"exists": {"field": "metadata.t"}}}));
    }

    #[tokio::test]
    async fn errors_are_typed_even_for_bulk_200_and_never_leak_credentials() {
        let (s, m) = es(ElasticAuth::ApiKey("super-secret".into()));
        m.push(MockResponse::json(401, json!({"error": {"type": "security_exception", "reason": "bad key super-secret"}})));
        let e = s.count("c", None).await.unwrap_err();
        assert!(matches!(e, NexuraError::ProviderAuth { .. }));
        assert!(!e.to_string().contains("super-secret"), "{e}");
        m.push(MockResponse::json(404, json!({"error": {"type": "index_not_found_exception", "reason": "no such index"}})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::NotFound(_)));
        m.push(MockResponse::json(429, json!({"error": {"type": "es_rejected_execution_exception", "reason": "busy"}})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::ProviderRateLimited { .. }));
        m.push(MockResponse::json(503, json!({"error": {"type": "x", "reason": "down"}})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::ProviderServer { status: 503, .. }));
        m.push(MockResponse::json(400, json!({"error": {"type": "illegal_argument_exception", "reason": "The query vector has a different number of dimensions [2] than the index vectors [3]"}})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 3, actual: 2 }));
        // bulk: HTTP 200 with errors=true
        m.push(MockResponse::text(200, ""));
        m.push(mapping_es(2, "cosine"));
        m.push(MockResponse::json(200, json!({"errors": true, "items": [
            {"index": {"status": 200}},
            {"index": {"status": 400, "error": {"type": "mapper_parsing_exception", "reason": "failed to parse super-secret"}}}]})));
        let e = s.upsert("c", vec![VectorRecord::new("a", vec![1.0, 0.0])]).await.unwrap_err();
        assert!(matches!(e, NexuraError::ProviderClient { status: 400, .. }), "{e:?}");
        assert!(!e.to_string().contains("super-secret"));
    }

    /// Needs a live cluster. Elasticsearch: `ELASTICSEARCH_URL` (+ `ELASTICSEARCH_API_KEY` or
    /// `ELASTICSEARCH_USERNAME`/`PASSWORD`). OpenSearch: set `NEXURA_ELASTIC_LIVE_DIALECT=opensearch`
    /// plus `OPENSEARCH_URL` (+ `OPENSEARCH_TOKEN` or `OPENSEARCH_USERNAME`/`PASSWORD`).
    /// Run with `cargo test -p nexura-elastic -- --ignored`.
    #[tokio::test]
    #[ignore = "requires a live Elasticsearch/OpenSearch cluster"]
    async fn live_conformance() {
        let dialect = match std::env::var("NEXURA_ELASTIC_LIVE_DIALECT").as_deref() {
            Ok("opensearch") => Dialect::OpenSearch,
            _ => Dialect::Elasticsearch,
        };
        let var = if dialect == Dialect::OpenSearch { "OPENSEARCH_URL" } else { "ELASTICSEARCH_URL" };
        if std::env::var(var).map(|v| v.trim().is_empty()).unwrap_or(true) {
            eprintln!("{var} not set; skipping");
            return;
        }
        nexura_vectorstores::conformance::run_conformance(Arc::new(ElasticStore::from_env(dialect))).await.unwrap();
    }
}
