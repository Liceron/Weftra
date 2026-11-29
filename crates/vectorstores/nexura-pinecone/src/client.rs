//! The Pinecone client.
//!
//! Data plane (host of the index; header `Api-Key` plus `X-Pinecone-Api-Version`):
//! `POST /vectors/upsert` (<https://docs.pinecone.io/reference/api/2025-10/data-plane/upsert>),
//! `POST /query` (<https://docs.pinecone.io/reference/api/2025-10/data-plane/query>),
//! `GET /vectors/fetch?ids=..&namespace=..` (`.../fetch`), `POST /vectors/delete` (`.../delete`),
//! `POST /describe_index_stats` (`.../describeindexstats`), `POST /namespaces`
//! (`.../createnamespace`; serverless only), plus `GET|DELETE /namespaces/{namespace}` (from
//! recall: the doc pages for those two could not be retrieved).
//! Control plane (`https://api.pinecone.io`): `POST /indexes`
//! (`.../control-plane/create_index`), `GET /indexes/{name}` (`.../describe_index`),
//! `DELETE /indexes/{name}`; see [`PineconeStore::create_index`] and friends.
//!
//! The API key header is `Api-Key` (as documented; the Pinecone docs spell the version header
//! `X-Pinecone-Api-Version`).
//!
//! # Collection <-> namespace mapping
//! A *collection* is a namespace of the configured index. The index (dimension and metric) is
//! provisioned out of band (or with [`PineconeStore::create_index`]). `ensure_collection` checks
//! that the index dimension equals the requested one (else `DimensionMismatch`) and that the metric
//! matches (else `Conflict`), then creates the namespace explicitly if it does not exist.
//! `collection_exists` is a namespace lookup, `delete_collection` deletes the namespace. Because
//! the index has one dimension and one metric, a single index cannot host collections of different
//! dimensions or metrics.
//!
//! # Record layout
//! Vector ids must be short ASCII strings and `fetch` ids may not contain spaces, so every record id
//! becomes `uuid5(NAMESPACE_URL, id)` ([`vector_id`]). Metadata is flat in Pinecone, so a record
//! stores `nexura_id`, `nexura_text`, `nexura_meta` (the complete metadata as a JSON string, for an
//! exact round trip) and one filterable key `m.<path>` per scalar / string-array leaf (see
//! [`to_pinecone_filter`](crate::to_pinecone_filter)).
//!
//! # Scores and counting
//! Pinecone returns cosine similarity and dot product as-is (higher is better) and, for euclidean,
//! the *squared* L2 distance (lower is better; inferred from the documented query example plus
//! recall of the metric docs), converted with `1 / (1 + sqrt(s))`.
//! Pinecone is eventually consistent. Unfiltered `count` reads `describe_index_stats`
//! (`namespaces.<ns>.vectorCount`, which may lag); a filtered `count` runs a bounded query (the
//! namespace size, at most 10 000) and counts the matches, because `describe_index_stats` filtering
//! is not available on serverless indexes. Namespaces above 10 000 vectors cannot be filter-counted
//! and return an error.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::http::{safe_error_snippet, DynTransport, HttpRequest, Method, ReqwestTransport};
use nexura_core::vectorstore::validate_records;
use nexura_core::{
    CollectionConfig, DistanceMetric, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use parking_lot::Mutex;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::config::PineconeConfig;
use crate::filter::{key, to_pinecone_filter};

const PROVIDER: &str = "pinecone";
const PATH_ENCODE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
const MAX_TOP_K: usize = 10_000;
const FETCH_CHUNK: usize = 100;
const DELETE_CHUNK: usize = 1000;

/// Map an arbitrary record id to the deterministic UUID used as Pinecone vector id.
pub fn vector_id(id: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, id.as_bytes()).to_string()
}

/// Description of an index from the control plane.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexInfo {
    /// Index name.
    pub name: String,
    /// Vector dimension (dense indexes).
    pub dimension: Option<usize>,
    /// `cosine`, `euclidean` or `dotproduct`.
    pub metric: String,
    /// Data-plane host (without scheme).
    pub host: String,
    /// Whether the index is ready.
    pub ready: bool,
}

#[derive(Debug, Clone, Copy)]
struct IndexMeta {
    dims: usize,
    metric: DistanceMetric,
}

struct Reply {
    status: u16,
    body: Value,
}

/// A [`VectorStore`] backed by one Pinecone index (collections are namespaces).
pub struct PineconeStore {
    config: PineconeConfig,
    transport: DynTransport,
    host: Mutex<Option<String>>,
    meta: Mutex<Option<IndexMeta>>,
}

impl std::fmt::Debug for PineconeStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PineconeStore").field("config", &self.config).finish()
    }
}

fn metric_name(m: DistanceMetric) -> &'static str {
    match m {
        DistanceMetric::Cosine => "cosine",
        DistanceMetric::Dot => "dotproduct",
        DistanceMetric::Euclidean => "euclidean",
    }
}

fn parse_metric(s: &str) -> Result<DistanceMetric> {
    match s {
        "cosine" => Ok(DistanceMetric::Cosine),
        "dotproduct" => Ok(DistanceMetric::Dot),
        "euclidean" => Ok(DistanceMetric::Euclidean),
        other => Err(NexuraError::VectorStore(format!("pinecone index uses unsupported metric '{other}'"))),
    }
}

fn to_score(metric: DistanceMetric, raw: f64) -> f32 {
    match metric {
        DistanceMetric::Euclidean => (1.0 / (1.0 + raw.max(0.0).sqrt())) as f32,
        _ => raw as f32,
    }
}

fn flatten(prefix: &str, v: &Value, out: &mut Map<String, Value>) {
    match v {
        Value::String(_) | Value::Bool(_) | Value::Number(_) => {
            out.insert(key(prefix), v.clone());
        }
        Value::Array(a) if !a.is_empty() && a.iter().all(Value::is_string) => {
            out.insert(key(prefix), v.clone());
        }
        Value::Object(m) => {
            for (k, x) in m {
                let p = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                flatten(&p, x, out);
            }
        }
        _ => {}
    }
}

fn namespace_ok(ns: &str) -> Result<()> {
    if ns.is_empty() {
        return Err(NexuraError::validation("collection (namespace) name must not be empty"));
    }
    Ok(())
}

impl PineconeStore {
    /// Store using the shared reqwest transport.
    pub fn new(config: PineconeConfig) -> Self {
        Self::with_transport(config, ReqwestTransport::shared())
    }

    /// Store configured from `PINECONE_*` environment variables.
    pub fn from_env() -> Self {
        Self::new(PineconeConfig::from_env())
    }

    /// Store with an injected transport (tests use `MockTransport`).
    pub fn with_transport(config: PineconeConfig, transport: DynTransport) -> Self {
        let host = config.index_host.clone();
        Self { config, transport, host: Mutex::new(host), meta: Mutex::new(None) }
    }

    /// The configuration in use.
    pub fn config(&self) -> &PineconeConfig {
        &self.config
    }

    fn secrets(&self) -> Vec<&str> {
        self.config.api_key.as_deref().into_iter().collect()
    }

    fn error(&self, status: u16, body: &Value) -> NexuraError {
        let raw = body.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| body.to_string());
        let message = format!("HTTP {status}: {}", safe_error_snippet(&raw, &self.secrets()));
        let provider = PROVIDER.to_string();
        let lower = raw.to_lowercase();
        if lower.contains("dimension") && lower.contains("does not match") {
            let mut nums = raw.split(|c: char| !c.is_ascii_digit()).filter_map(|s| s.parse::<usize>().ok());
            if let (Some(actual), Some(expected)) = (nums.next(), nums.next()) {
                return NexuraError::DimensionMismatch { expected, actual };
            }
        }
        match status {
            401 | 403 => NexuraError::ProviderAuth { provider, message },
            404 => NexuraError::NotFound(message),
            409 => NexuraError::Conflict(message),
            429 => NexuraError::ProviderRateLimited { provider, message, retry_after: None, quota_exceeded: false },
            400..=499 => NexuraError::ProviderClient { provider, status, message, code: body.get("code").map(|c| c.to_string()) },
            _ => NexuraError::ProviderServer { provider, status, message },
        }
    }

    async fn send_to(&self, base: &str, method: Method, path: &str, body: Option<&Value>) -> Result<Reply> {
        let mut req = HttpRequest::new(method, format!("{base}{path}"))
            .timeout(self.config.timeout)
            .header("accept", "application/json")
            .header("X-Pinecone-Api-Version", self.config.api_version.clone());
        if let Some(k) = &self.config.api_key {
            req = req.header("Api-Key", k.clone());
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = self.transport.send(req).await?;
        let status = resp.status;
        let text = resp.text().await?;
        let body = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or_else(|_| json!({"message": safe_error_snippet(&text, &self.secrets())}))
        };
        Ok(Reply { status, body })
    }

    async fn control(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let r = self.send_to(&self.config.control_url, method, path, body).await?;
        if (200..300).contains(&r.status) { Ok(r.body) } else { Err(self.error(r.status, &r.body)) }
    }

    fn parse_index(body: &Value) -> Result<IndexInfo> {
        let s = |p: &str| body.get(p).and_then(Value::as_str).map(str::to_string);
        Ok(IndexInfo {
            name: s("name").ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "index description has no name".into() })?,
            dimension: body.get("dimension").and_then(Value::as_u64).map(|d| d as usize),
            metric: s("metric").unwrap_or_default(),
            host: s("host").unwrap_or_default(),
            ready: body.pointer("/status/ready").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// Control plane: create a serverless dense index (`POST /indexes`).
    pub async fn create_index(&self, name: &str, dimension: usize, metric: DistanceMetric, cloud: &str, region: &str) -> Result<IndexInfo> {
        if name.is_empty() || dimension == 0 {
            return Err(NexuraError::validation("index name and dimension are required"));
        }
        let body = json!({"name": name, "vector_type": "dense", "dimension": dimension, "metric": metric_name(metric),
                          "spec": {"serverless": {"cloud": cloud, "region": region}}});
        Self::parse_index(&self.control(Method::Post, "/indexes", Some(&body)).await?)
    }

    /// Control plane: describe an index (`GET /indexes/{name}`).
    pub async fn describe_index(&self, name: &str) -> Result<IndexInfo> {
        let path = format!("/indexes/{}", utf8_percent_encode(name, PATH_ENCODE));
        Self::parse_index(&self.control(Method::Get, &path, None).await?)
    }

    /// Control plane: delete an index (`DELETE /indexes/{name}`).
    pub async fn delete_index(&self, name: &str) -> Result<()> {
        let path = format!("/indexes/{}", utf8_percent_encode(name, PATH_ENCODE));
        self.control(Method::Delete, &path, None).await?;
        Ok(())
    }

    async fn data_host(&self) -> Result<String> {
        if let Some(h) = self.host.lock().clone() {
            return Ok(h);
        }
        let name = self
            .config
            .index_name
            .clone()
            .ok_or_else(|| NexuraError::validation("PineconeConfig needs an index_host or an index_name"))?;
        let host = self.describe_index(&name).await?.host;
        if host.is_empty() {
            return Err(NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "index description has no host".into() });
        }
        let host = if host.starts_with("http") { host } else { format!("https://{host}") };
        *self.host.lock() = Some(host.clone());
        Ok(host)
    }

    async fn data_send(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Reply> {
        let host = self.data_host().await?;
        self.send_to(&host, method, path, body).await
    }

    async fn data(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let r = self.data_send(method, path, body).await?;
        if (200..300).contains(&r.status) { Ok(r.body) } else { Err(self.error(r.status, &r.body)) }
    }

    async fn stats(&self) -> Result<Value> {
        self.data(Method::Post, "/describe_index_stats", Some(&json!({}))).await
    }

    async fn index_meta(&self) -> Result<IndexMeta> {
        if let Some(m) = *self.meta.lock() {
            return Ok(m);
        }
        let stats = self.stats().await?;
        let dims = stats
            .get("dimension")
            .and_then(Value::as_u64)
            .ok_or_else(|| NexuraError::VectorStore("pinecone index has no dense dimension (sparse index?)".into()))? as usize;
        let metric = parse_metric(stats.get("metric").and_then(Value::as_str).unwrap_or("cosine"))?;
        let m = IndexMeta { dims, metric };
        *self.meta.lock() = Some(m);
        Ok(m)
    }

    fn ns_path(ns: &str) -> String {
        format!("/namespaces/{}", utf8_percent_encode(ns, PATH_ENCODE))
    }

    fn metadata_for(r: &VectorRecord) -> Value {
        let mut m = Map::new();
        m.insert("nexura_id".into(), json!(r.id));
        if let Some(t) = &r.text {
            m.insert("nexura_text".into(), json!(t));
        }
        m.insert("nexura_meta".into(), json!(Value::Object(r.metadata.clone()).to_string()));
        for (k, v) in &r.metadata {
            flatten(k, v, &mut m);
        }
        Value::Object(m)
    }

    fn record(id: &str, values: Option<&Value>, md: &Value) -> Result<VectorRecord> {
        let orig = md.get("nexura_id").and_then(Value::as_str).unwrap_or(id).to_string();
        let vector = match values {
            Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect(),
            _ => Vec::new(),
        };
        let metadata = match md.get("nexura_meta").and_then(Value::as_str) {
            Some(s) => serde_json::from_str::<Value>(s).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default(),
            None => Map::new(),
        };
        Ok(VectorRecord { id: orig, vector, text: md.get("nexura_text").and_then(Value::as_str).map(str::to_string), metadata })
    }

    async fn query(&self, ns: &str, vector: &[f32], top_k: usize, filter: Option<&Filter>, include_values: bool) -> Result<Vec<Value>> {
        let mut body = json!({"namespace": ns, "vector": vector, "topK": top_k, "includeMetadata": true, "includeValues": include_values});
        if let Some(f) = filter {
            body["filter"] = to_pinecone_filter(f)?;
        }
        let resp = self.data(Method::Post, "/query", Some(&body)).await?;
        resp.get("matches")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "query response has no matches".into() })
    }

    async fn namespace_exists(&self, ns: &str) -> Result<bool> {
        let r = self.data_send(Method::Get, &Self::ns_path(ns), None).await?;
        match r.status {
            200..=299 => Ok(true),
            404 => Ok(false),
            s => Err(self.error(s, &r.body)),
        }
    }
}

#[async_trait]
impl VectorStore for PineconeStore {
    fn backend(&self) -> &'static str {
        "pinecone"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        namespace_ok(&config.name)?;
        if config.dimensions == 0 {
            return Err(NexuraError::validation("collection dimensions must be > 0"));
        }
        let m = self.index_meta().await?;
        if m.dims != config.dimensions {
            return Err(NexuraError::DimensionMismatch { expected: m.dims, actual: config.dimensions });
        }
        if m.metric != config.metric {
            return Err(NexuraError::Conflict(format!(
                "pinecone index uses metric {:?} for every namespace, requested {:?}; provision a separate index",
                m.metric, config.metric
            )));
        }
        if !self.namespace_exists(&config.name).await? {
            let r = self.data_send(Method::Post, "/namespaces", Some(&json!({"name": config.name}))).await?;
            match r.status {
                200..=299 | 409 => {}
                s => return Err(self.error(s, &r.body)),
            }
        }
        Ok(())
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        namespace_ok(name)?;
        let r = self.data_send(Method::Delete, &Self::ns_path(name), None).await?;
        match r.status {
            200..=299 | 404 => Ok(()),
            s => Err(self.error(s, &r.body)),
        }
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        namespace_ok(name)?;
        self.namespace_exists(name).await
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        namespace_ok(collection)?;
        let m = self.index_meta().await?;
        validate_records(&records, Some(m.dims))?;
        for chunk in records.chunks(self.config.batch_size) {
            let vectors: Vec<Value> =
                chunk.iter().map(|r| json!({"id": vector_id(&r.id), "values": r.vector, "metadata": Self::metadata_for(r)})).collect();
            self.data(Method::Post, "/vectors/upsert", Some(&json!({"namespace": collection, "vectors": vectors}))).await?;
        }
        Ok(records.len())
    }

    async fn search(&self, collection: &str, query: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        namespace_ok(collection)?;
        let m = self.index_meta().await?;
        if query.vector.len() != m.dims {
            return Err(NexuraError::DimensionMismatch { expected: m.dims, actual: query.vector.len() });
        }
        if query.vector.iter().any(|x| !x.is_finite()) {
            return Err(NexuraError::validation("query vector has non-finite values"));
        }
        if query.top_k == 0 {
            return Ok(Vec::new());
        }
        let matches = self.query(collection, &query.vector, query.top_k.min(MAX_TOP_K), query.filter.as_ref(), query.include_vectors).await?;
        let mut out = Vec::with_capacity(matches.len());
        for h in &matches {
            let raw = h
                .get("score")
                .and_then(Value::as_f64)
                .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "match without score".into() })?;
            let id = h.get("id").and_then(Value::as_str).unwrap_or_default();
            let score = to_score(m.metric, raw);
            if query.min_score.is_some_and(|ms| score < ms) {
                continue;
            }
            out.push(VectorSearchResult { record: Self::record(id, h.get("values"), h.get("metadata").unwrap_or(&Value::Null))?, score });
        }
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        Ok(out)
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        namespace_ok(collection)?;
        let mut by_id: HashMap<String, VectorRecord> = HashMap::new();
        for chunk in ids.chunks(FETCH_CHUNK) {
            let mut path = format!("/vectors/fetch?namespace={}", utf8_percent_encode(collection, PATH_ENCODE));
            for i in chunk {
                path.push_str("&ids=");
                path.push_str(&vector_id(i));
            }
            let resp = self.data(Method::Get, &path, None).await?;
            let vectors = resp
                .get("vectors")
                .and_then(Value::as_object)
                .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "fetch response has no vectors".into() })?;
            for (vid, v) in vectors {
                let r = Self::record(vid, v.get("values"), v.get("metadata").unwrap_or(&Value::Null))?;
                by_id.insert(r.id.clone(), r);
            }
        }
        Ok(ids.iter().filter_map(|i| by_id.get(i).cloned()).collect())
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        namespace_ok(collection)?;
        for chunk in ids.chunks(DELETE_CHUNK) {
            let vids: Vec<String> = chunk.iter().map(|i| vector_id(i)).collect();
            self.data(Method::Post, "/vectors/delete", Some(&json!({"namespace": collection, "ids": vids}))).await?;
        }
        Ok(ids.len())
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        namespace_ok(collection)?;
        let m = self.index_meta().await?;
        let stats = self.stats().await?;
        let size = stats.get("namespaces").and_then(|n| n.get(collection)).and_then(|n| n.get("vectorCount")).and_then(Value::as_u64).unwrap_or(0) as usize;
        let Some(f) = filter else { return Ok(size) };
        // validate the filter even for an empty namespace
        to_pinecone_filter(f)?;
        if size == 0 {
            return Ok(0);
        }
        if size > MAX_TOP_K {
            return Err(NexuraError::VectorStore(format!(
                "pinecone cannot count with a filter in namespaces above {MAX_TOP_K} vectors (namespace has {size})"
            )));
        }
        let mut probe = vec![0.0f32; m.dims];
        probe[0] = 1.0;
        let matches = self.query(collection, &probe, size, Some(f), false).await?;
        Ok(matches.len())
    }
}

/// Convenience: box a store as `Arc<dyn VectorStore>`.
impl From<PineconeStore> for Arc<dyn VectorStore> {
    fn from(s: PineconeStore) -> Self {
        Arc::new(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexura_core::http::{MockResponse, MockTransport};

    const HOST: &str = "https://idx.svc.pinecone.io";

    fn store() -> (PineconeStore, MockTransport) {
        let mock = MockTransport::new();
        let cfg = PineconeConfig::new(HOST).with_api_key("pc-secret");
        (PineconeStore::with_transport(cfg, mock.clone().arc()), mock)
    }

    fn stats(dim: usize, metric: &str, ns: Value) -> MockResponse {
        MockResponse::json(200, json!({"dimension": dim, "metric": metric, "namespaces": ns, "totalVectorCount": 0}))
    }

    #[test]
    fn ids_are_stable_uuid5() {
        assert_eq!(vector_id("doc/1"), "2e44e388-f616-56df-8aa1-e9583dd1f133");
    }

    #[test]
    fn score_conversions_match_reference_metrics() {
        let (q, v) = ([1.0f32, 0.1], [0.8f32, 0.6]);
        let d2: f64 = q.iter().zip(&v).map(|(a, b)| ((a - b) * (a - b)) as f64).sum();
        assert!((to_score(DistanceMetric::Euclidean, d2) - DistanceMetric::Euclidean.score(&q, &v)).abs() < 1e-5);
        assert_eq!(to_score(DistanceMetric::Euclidean, 0.0), 1.0);
        assert_eq!(to_score(DistanceMetric::Cosine, 0.25), 0.25);
        assert_eq!(to_score(DistanceMetric::Dot, 7.5), 7.5);
    }

    #[test]
    fn metadata_is_flattened_and_round_trips() {
        let mut meta = Map::new();
        meta.insert("lang".into(), json!("en"));
        meta.insert("n".into(), json!({"score": 5, "deep": {"x": true}}));
        meta.insert("tags".into(), json!(["a", "b"]));
        meta.insert("mixed".into(), json!([1, "a"]));
        meta.insert("note".into(), Value::Null);
        let r = VectorRecord::new("doc/1", vec![1.0]).with_text("hi").with_metadata(meta.clone());
        let md = PineconeStore::metadata_for(&r);
        assert_eq!(md["m.lang"], "en");
        assert_eq!(md["m.n.score"], 5);
        assert_eq!(md["m.n.deep.x"], true);
        assert_eq!(md["m.tags"], json!(["a", "b"]));
        assert!(md.get("m.mixed").is_none() && md.get("m.note").is_none());
        assert_eq!(md["nexura_id"], "doc/1");
        let back = PineconeStore::record("x", Some(&json!([1.0])), &md).unwrap();
        assert_eq!((back.id.as_str(), back.text.as_deref(), back.metadata), ("doc/1", Some("hi"), meta));
        assert_eq!(back.vector, vec![1.0]);
    }

    #[tokio::test]
    async fn ensure_collection_checks_index_and_creates_namespace() {
        let (s, m) = store();
        m.push(stats(4, "euclidean", json!({})));
        m.push(MockResponse::json(404, json!({"code": 5, "message": "Namespace not found"})));
        m.push(MockResponse::json(200, json!({"name": "ns1", "record_count": 0})));
        s.ensure_collection(&CollectionConfig { name: "ns1".into(), dimensions: 4, metric: DistanceMetric::Euclidean }).await.unwrap();
        let reqs = m.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!((reqs[0].method, reqs[0].url.as_str()), (Method::Post, "https://idx.svc.pinecone.io/describe_index_stats"));
        assert_eq!(reqs[0].json_body().unwrap(), json!({}));
        assert_eq!((reqs[1].method, reqs[1].url.as_str()), (Method::Get, "https://idx.svc.pinecone.io/namespaces/ns1"));
        assert_eq!((reqs[2].method, reqs[2].url.as_str()), (Method::Post, "https://idx.svc.pinecone.io/namespaces"));
        assert_eq!(reqs[2].json_body().unwrap(), json!({"name": "ns1"}));
        for r in &reqs {
            assert_eq!(r.header_value("api-key"), Some("pc-secret"));
            assert_eq!(r.header_value("x-pinecone-api-version"), Some("2025-10"));
        }
        // index info is cached: existing namespace needs only the GET (idempotent)
        m.push(MockResponse::json(200, json!({"name": "ns1"})));
        s.ensure_collection(&CollectionConfig { name: "ns1".into(), dimensions: 4, metric: DistanceMetric::Euclidean }).await.unwrap();
        assert_eq!(m.requests().len(), 4);
        // a concurrent create (409) is fine
        m.push(MockResponse::json(404, json!({"message": "nf"})));
        m.push(MockResponse::json(409, json!({"message": "exists"})));
        s.ensure_collection(&CollectionConfig { name: "ns2".into(), dimensions: 4, metric: DistanceMetric::Euclidean }).await.unwrap();
    }

    #[tokio::test]
    async fn ensure_collection_rejects_mismatches() {
        let (s, m) = store();
        m.push(stats(3, "cosine", json!({})));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("n", 5)).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 3, actual: 5 }));
        let e = s.ensure_collection(&CollectionConfig { name: "n".into(), dimensions: 3, metric: DistanceMetric::Dot }).await.unwrap_err();
        assert!(matches!(e, NexuraError::Conflict(_)), "{e:?}");
        assert_eq!(m.requests().len(), 1); // cached after the first stats call
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("", 3)).await.unwrap_err(), NexuraError::Validation(_)));
    }

    #[tokio::test]
    async fn namespace_lifecycle_calls() {
        let (s, m) = store();
        m.push(MockResponse::json(200, json!({"name": "n"})));
        assert!(s.collection_exists("n").await.unwrap());
        m.push(MockResponse::json(404, json!({"message": "nf"})));
        assert!(!s.collection_exists("n").await.unwrap());
        m.push(MockResponse::json(200, json!({})));
        s.delete_collection("a b").await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!((r.method, r.url.as_str()), (Method::Delete, "https://idx.svc.pinecone.io/namespaces/a%20b"));
        m.push(MockResponse::json(404, json!({"message": "nf"})));
        s.delete_collection("a b").await.unwrap();
    }

    #[tokio::test]
    async fn upsert_maps_ids_batches_and_checks_dims_locally() {
        let (s, m) = store();
        let s = PineconeStore::with_transport(s.config.clone().with_batch_size(2), m.clone().arc());
        m.push(stats(2, "cosine", json!({})));
        m.push(MockResponse::json(200, json!({"upsertedCount": 2})));
        m.push(MockResponse::json(200, json!({"upsertedCount": 1})));
        let mut meta = Map::new();
        meta.insert("lang".into(), json!("en"));
        let recs = vec![
            VectorRecord::new("doc/1", vec![1.0, 0.0]).with_text("hello").with_metadata(meta),
            VectorRecord::new("a", vec![0.0, 1.0]),
            VectorRecord::new("ünï 2", vec![0.5, 0.5]),
        ];
        assert_eq!(s.upsert("ns", recs).await.unwrap(), 3);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[1].url, "https://idx.svc.pinecone.io/vectors/upsert");
        assert_eq!(
            reqs[1].json_body().unwrap(),
            json!({"namespace": "ns", "vectors": [
                {"id": vector_id("doc/1"), "values": [1.0, 0.0],
                 "metadata": {"nexura_id": "doc/1", "nexura_text": "hello", "nexura_meta": "{\"lang\":\"en\"}", "m.lang": "en"}},
                {"id": vector_id("a"), "values": [0.0, 1.0], "metadata": {"nexura_id": "a", "nexura_meta": "{}"}}]})
        );
        let n = m.requests().len();
        assert!(matches!(s.upsert("ns", vec![VectorRecord::new("x", vec![1.0])]).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 2, actual: 1 }));
        assert_eq!(s.upsert("ns", vec![]).await.unwrap(), 0);
        assert_eq!(m.requests().len(), n);
    }

    fn hit(id: &str, score: f64, values: Option<Vec<f32>>) -> Value {
        let mut h = json!({"id": vector_id(id), "score": score, "metadata": {"nexura_id": id, "nexura_text": format!("t-{id}"), "nexura_meta": "{\"k\":1}"}});
        if let Some(v) = values {
            h["values"] = json!(v);
        }
        h
    }

    #[tokio::test]
    async fn search_request_and_scores() {
        let (s, m) = store();
        m.push(stats(2, "cosine", json!({})));
        m.push(MockResponse::json(200, json!({"matches": [hit("b", 0.4, None), hit("a", 0.9, None), hit("c", 0.1, None)], "namespace": "ns"})));
        let mut q = VectorSearchQuery::new(vec![1.0, 0.0], 5).with_filter(Filter::eq("lang", "en"));
        q.min_score = Some(0.2);
        let r = s.search("ns", &q).await.unwrap();
        assert_eq!(r.iter().map(|x| x.record.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(r[0].record.text.as_deref(), Some("t-a"));
        assert_eq!(r[0].record.metadata["k"], 1);
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "https://idx.svc.pinecone.io/query");
        assert_eq!(
            req.json_body().unwrap(),
            json!({"namespace": "ns", "vector": [1.0, 0.0], "topK": 5, "includeMetadata": true, "includeValues": false,
                   "filter": {"m.lang": {"$eq": "en"}}})
        );
    }

    #[tokio::test]
    async fn euclid_conversion_vectors_clamp_and_guards() {
        let (s, m) = store();
        m.push(stats(2, "euclidean", json!({})));
        m.push(MockResponse::json(200, json!({"matches": [hit("n", 0.0, Some(vec![0.0, 0.0])), hit("f", 4.0, None)]})));
        let mut q = VectorSearchQuery::new(vec![0.0, 0.0], 50_000);
        q.include_vectors = true;
        let r = s.search("ns", &q).await.unwrap();
        assert!((r[0].score - 1.0).abs() < 1e-6);
        assert!((r[1].score - 1.0 / 3.0).abs() < 1e-6); // squared distance 4 -> d = 2
        assert_eq!(r[0].record.vector, vec![0.0, 0.0]);
        let b = m.last_request().unwrap().json_body().unwrap();
        assert_eq!((b["topK"].as_u64(), b["includeValues"].as_bool()), (Some(10_000), Some(true)));
        let n = m.requests().len();
        assert!(matches!(s.search("ns", &VectorSearchQuery::new(vec![1.0], 1)).await.unwrap_err(), NexuraError::DimensionMismatch { .. }));
        assert!(s.search("ns", &VectorSearchQuery::new(vec![1.0, 1.0], 0)).await.unwrap().is_empty());
        assert_eq!(m.requests().len(), n);
    }

    #[tokio::test]
    async fn get_fetches_mapped_ids_in_request_order() {
        let (s, m) = store();
        m.push(MockResponse::json(200, json!({"vectors": {
            vector_id("b"): {"id": vector_id("b"), "values": [1.0, 2.0], "metadata": {"nexura_id": "b", "nexura_meta": "{}"}},
            vector_id("a"): {"id": vector_id("a"), "values": [3.0, 4.0], "metadata": {"nexura_id": "a", "nexura_text": "x", "nexura_meta": "{\"i\":1}"}}}})));
        let got = s.get("my ns", &["a".into(), "zz".into(), "b".into()]).await.unwrap();
        assert_eq!(got.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(got[0].vector, vec![3.0, 4.0]);
        assert_eq!(got[0].metadata["i"], 1);
        let r = m.last_request().unwrap();
        assert_eq!(r.method, Method::Get);
        assert_eq!(r.url, format!("https://idx.svc.pinecone.io/vectors/fetch?namespace=my%20ns&ids={}&ids={}&ids={}", vector_id("a"), vector_id("zz"), vector_id("b")));
        assert!(s.get("ns", &[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn delete_chunks_and_maps_ids() {
        let (s, m) = store();
        m.push(MockResponse::json(200, json!({})));
        assert_eq!(s.delete("ns", &["a".into(), "b".into()]).await.unwrap(), 2);
        let r = m.last_request().unwrap();
        assert_eq!(r.url, "https://idx.svc.pinecone.io/vectors/delete");
        assert_eq!(r.json_body().unwrap(), json!({"namespace": "ns", "ids": [vector_id("a"), vector_id("b")]}));
        assert_eq!(s.delete("ns", &[]).await.unwrap(), 0);
        let ids: Vec<String> = (0..1500).map(|i| i.to_string()).collect();
        m.push(MockResponse::json(200, json!({})));
        m.push(MockResponse::json(200, json!({})));
        let before = m.requests().len();
        assert_eq!(s.delete("ns", &ids).await.unwrap(), 1500);
        assert_eq!(m.requests().len() - before, 2);
    }

    #[tokio::test]
    async fn count_uses_stats_or_a_bounded_filtered_query() {
        let (s, m) = store();
        m.push(stats(3, "cosine", json!({"ns": {"vectorCount": 7}})));
        m.push(stats(3, "cosine", json!({"ns": {"vectorCount": 7}})));
        assert_eq!(s.count("ns", None).await.unwrap(), 7);
        m.push(stats(3, "cosine", json!({"ns": {"vectorCount": 7}})));
        m.push(MockResponse::json(200, json!({"matches": [hit("a", 0.5, None), hit("b", 0.4, None)]})));
        let f = Filter::Gt { field: "n".into(), value: 1.0 };
        assert_eq!(s.count("ns", Some(&f)).await.unwrap(), 2);
        let b = m.last_request().unwrap().json_body().unwrap();
        assert_eq!(b, json!({"namespace": "ns", "vector": [1.0, 0.0, 0.0], "topK": 7, "includeMetadata": true, "includeValues": false,
                              "filter": {"m.n": {"$gt": 1.0}}}));
        // empty namespace: no query
        m.push(stats(3, "cosine", json!({})));
        let n = m.requests().len();
        assert_eq!(s.count("other", Some(&f)).await.unwrap(), 0);
        assert_eq!(m.requests().len(), n + 1);
        // too large to count exactly
        m.push(stats(3, "cosine", json!({"big": {"vectorCount": 20000}})));
        assert!(matches!(s.count("big", Some(&f)).await.unwrap_err(), NexuraError::VectorStore(_)));
        m.push(stats(3, "cosine", json!({})));
        assert!(matches!(s.count("ns", Some(&Filter::eq("a", Value::Null))).await.unwrap_err(), NexuraError::Validation(_)));
    }

    #[tokio::test]
    async fn control_plane_and_host_resolution() {
        let mock = MockTransport::new();
        let s = PineconeStore::with_transport(PineconeConfig::for_index("my-idx").with_api_key("k"), mock.clone().arc());
        mock.push(MockResponse::json(200, json!({"name": "my-idx", "dimension": 3, "metric": "cosine", "host": "my-idx-1.svc.pinecone.io", "status": {"ready": true}})));
        mock.push(MockResponse::json(200, json!({"collection_exists": true})));
        assert!(s.collection_exists("n").await.unwrap());
        let reqs = mock.requests();
        assert_eq!(reqs[0].url, "https://api.pinecone.io/indexes/my-idx");
        assert_eq!(reqs[0].header_value("api-key"), Some("k"));
        assert_eq!(reqs[1].url, "https://my-idx-1.svc.pinecone.io/namespaces/n");

        mock.push(MockResponse::json(201, json!({"name": "new", "dimension": 8, "metric": "dotproduct", "host": "h", "status": {"ready": false}})));
        let info = s.create_index("new", 8, DistanceMetric::Dot, "aws", "us-east-1").await.unwrap();
        assert_eq!((info.dimension, info.metric.as_str(), info.ready), (Some(8), "dotproduct", false));
        assert_eq!(
            mock.last_request().unwrap().json_body().unwrap(),
            json!({"name": "new", "vector_type": "dense", "dimension": 8, "metric": "dotproduct", "spec": {"serverless": {"cloud": "aws", "region": "us-east-1"}}})
        );
        mock.push(MockResponse::json(202, json!({})));
        s.delete_index("new").await.unwrap();
        let r = mock.last_request().unwrap();
        assert_eq!((r.method, r.url.as_str()), (Method::Delete, "https://api.pinecone.io/indexes/new"));
        let none = PineconeStore::with_transport(PineconeConfig::default(), MockTransport::new().arc());
        assert!(matches!(none.collection_exists("n").await.unwrap_err(), NexuraError::Validation(_)));
    }

    #[tokio::test]
    async fn errors_are_typed_and_never_leak_the_key() {
        let (s, m) = store();
        m.push(MockResponse::json(401, json!({"code": 16, "message": "Invalid API Key pc-secret"})));
        let e = s.delete_collection("n").await.unwrap_err();
        assert!(!matches!(e, NexuraError::Validation(_)));
        assert!(matches!(e, NexuraError::ProviderAuth { .. }), "{e:?}");
        assert!(!e.to_string().contains("pc-secret"), "{e}");
        m.push(MockResponse::json(429, json!({"message": "slow"})));
        assert!(matches!(s.delete_collection("n").await.unwrap_err(), NexuraError::ProviderRateLimited { .. }));
        m.push(MockResponse::json(500, json!({"message": "boom"})));
        assert!(matches!(s.delete_collection("n").await.unwrap_err(), NexuraError::ProviderServer { status: 500, .. }));
        m.push(MockResponse::json(400, json!({"message": "Vector dimension 2 does not match the dimension of the index 3"})));
        assert!(matches!(s.delete_collection("n").await.unwrap_err(), NexuraError::DimensionMismatch { expected: 3, actual: 2 }));
        m.push(MockResponse::json(400, json!({"message": "bad filter"})));
        assert!(matches!(s.delete_collection("n").await.unwrap_err(), NexuraError::ProviderClient { status: 400, .. }));
    }

    /// Needs a live Pinecone *serverless* index whose dimension is 3 and metric cosine (the
    /// conformance suite also creates dimension-2 collections and uses dot/euclidean, which a single
    /// Pinecone index cannot host, so the full suite cannot pass against one index: see the README).
    /// Set `PINECONE_API_KEY` and `PINECONE_INDEX_HOST` (or `PINECONE_INDEX_NAME`).
    /// Run with `cargo test -p nexura-pinecone -- --ignored`.
    #[tokio::test]
    #[ignore = "requires a live Pinecone index"]
    async fn live_conformance() {
        let cfg = PineconeConfig::from_env();
        if cfg.api_key.is_none() || (cfg.index_host.is_none() && cfg.index_name.is_none()) {
            eprintln!("PINECONE_API_KEY and PINECONE_INDEX_HOST/PINECONE_INDEX_NAME not set; skipping");
            return;
        }
        nexura_vectorstores::conformance::run_conformance(Arc::new(PineconeStore::new(cfg))).await.unwrap();
    }
}
