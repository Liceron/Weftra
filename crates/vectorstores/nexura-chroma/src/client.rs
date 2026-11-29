//! The Chroma v2 REST client.
//!
//! Endpoints (Chroma HTTP API v2; OpenAPI at <https://api.trychroma.com/openapi.json>,
//! docs <https://docs.trychroma.com/reference/chroma-api/>), all under
//! `/api/v2/tenants/{tenant}/databases/{database}/collections`:
//! `POST` (create, with `get_or_create: true`), `GET|DELETE /{name}`, and per collection id
//! `POST /{id}/upsert`, `POST /{id}/query`, `POST /{id}/get`, `POST /{id}/delete`,
//! `GET /{id}/count`. Auth is `x-chroma-token` (default) or `Authorization: Bearer`.
//!
//! **Distances to scores.** Chroma returns distances (per its docs: `cosine` d = 1 - cos,
//! `ip` d = 1 - dot, `l2` d = *squared* L2). They are converted to the "higher is better"
//! convention of [`DistanceMetric::score`]: cosine `1 - d`, ip `1 - d` (= the dot product), l2
//! `1 / (1 + sqrt(d))` (= `1 / (1 + euclidean distance)`).
//!
//! **Metadata.** Chroma metadata is flat and scalar-only. Each record stores its scalar
//! top-level metadata fields natively (for filtering) plus the complete metadata as JSON in the
//! reserved key `_nexura_meta`, so nested values, arrays and nulls round-trip exactly.
//! Text `None` is stored as an empty document and read back as `None`.

use std::collections::HashMap;

use async_trait::async_trait;
use nexura_core::http::{safe_error_snippet, DynTransport, HttpRequest, Method, ReqwestTransport};
use nexura_core::vectorstore::validate_records;
use nexura_core::{
    CollectionConfig, DistanceMetric, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use parking_lot::Mutex;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};

use crate::config::{ChromaAuth, ChromaConfig};
use crate::filter::{to_chroma_filter, META_KEY};

const PROVIDER: &str = "chroma";
const PATH_ENCODE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
const COUNT_PAGE: usize = 1000;

#[derive(Debug, Clone)]
struct CollInfo {
    id: String,
    dims: Option<usize>,
    metric: DistanceMetric,
}

struct Reply {
    status: u16,
    body: Value,
}

/// A [`VectorStore`] backed by Chroma's v2 REST API.
pub struct ChromaStore {
    config: ChromaConfig,
    transport: DynTransport,
    cache: Mutex<HashMap<String, CollInfo>>,
}

impl std::fmt::Debug for ChromaStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChromaStore").field("config", &self.config).finish()
    }
}

fn space_name(m: DistanceMetric) -> &'static str {
    match m {
        DistanceMetric::Cosine => "cosine",
        DistanceMetric::Dot => "ip",
        DistanceMetric::Euclidean => "l2",
    }
}

fn metric_from_nexura(s: &str) -> Option<DistanceMetric> {
    match s {
        "cosine" => Some(DistanceMetric::Cosine),
        "dot" => Some(DistanceMetric::Dot),
        "euclidean" => Some(DistanceMetric::Euclidean),
        _ => None,
    }
}

fn metric_label(m: DistanceMetric) -> &'static str {
    match m {
        DistanceMetric::Cosine => "cosine",
        DistanceMetric::Dot => "dot",
        DistanceMetric::Euclidean => "euclidean",
    }
}

fn metric_from_space(s: &str) -> Option<DistanceMetric> {
    match s {
        "cosine" => Some(DistanceMetric::Cosine),
        "ip" => Some(DistanceMetric::Dot),
        "l2" => Some(DistanceMetric::Euclidean),
        _ => None,
    }
}

/// Convert a Chroma distance into a higher-is-better similarity.
fn similarity(metric: DistanceMetric, d: f32) -> f32 {
    match metric {
        DistanceMetric::Cosine | DistanceMetric::Dot => 1.0 - d,
        DistanceMetric::Euclidean => 1.0 / (1.0 + d.max(0.0).sqrt()),
    }
}

fn is_scalar(v: &Value) -> bool {
    matches!(v, Value::String(_) | Value::Bool(_) | Value::Number(_))
}

impl ChromaStore {
    /// Store using the shared reqwest transport.
    pub fn new(config: ChromaConfig) -> Self {
        Self::with_transport(config, ReqwestTransport::shared())
    }

    /// Store using `CHROMA_URL` / `CHROMA_API_KEY` (and tenant/database variables).
    pub fn from_env() -> Self {
        Self::new(ChromaConfig::from_env())
    }

    /// Store with an injected transport (tests use `MockTransport`).
    pub fn with_transport(config: ChromaConfig, transport: DynTransport) -> Self {
        Self { config, transport, cache: Mutex::new(HashMap::new()) }
    }

    /// The configuration in use.
    pub fn config(&self) -> &ChromaConfig {
        &self.config
    }

    fn base(&self) -> String {
        format!(
            "/api/v2/tenants/{}/databases/{}/collections",
            utf8_percent_encode(&self.config.tenant, PATH_ENCODE),
            utf8_percent_encode(&self.config.database, PATH_ENCODE)
        )
    }

    fn name_path(&self, name: &str) -> String {
        format!("{}/{}", self.base(), utf8_percent_encode(name, PATH_ENCODE))
    }

    fn id_path(&self, id: &str, op: &str) -> String {
        format!("{}/{}/{op}", self.base(), utf8_percent_encode(id, PATH_ENCODE))
    }

    fn secrets(&self) -> Vec<&str> {
        self.config.api_key.as_deref().into_iter().collect()
    }

    async fn send(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Reply> {
        let mut req = HttpRequest::new(method, format!("{}{}", self.config.url, path)).timeout(self.config.timeout);
        if let Some(k) = &self.config.api_key {
            req = match self.config.auth {
                ChromaAuth::XChromaToken => req.header("x-chroma-token", k.clone()),
                ChromaAuth::Bearer => req.bearer(k),
            };
        }
        req = req.header("accept", "application/json");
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

    fn is_not_found(r: &Reply) -> bool {
        if r.status == 404 {
            return true;
        }
        let m = r.body.to_string().to_lowercase();
        r.status >= 400 && (m.contains("does not exist") || m.contains("notfound") || m.contains("not found"))
    }

    fn error(&self, r: &Reply) -> NexuraError {
        let raw = r
            .body
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| r.body.get("error").and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| r.body.to_string());
        let message = format!("HTTP {}: {}", r.status, safe_error_snippet(&raw, &self.secrets()));
        let provider = PROVIDER.to_string();
        match r.status {
            401 | 403 => NexuraError::ProviderAuth { provider, message },
            404 => NexuraError::NotFound(message),
            429 => NexuraError::ProviderRateLimited { provider, message, retry_after: None, quota_exceeded: false },
            s if Self::is_not_found(r) && s < 500 => NexuraError::NotFound(message),
            400..=499 => NexuraError::ProviderClient { provider, status: r.status, message, code: None },
            _ => NexuraError::ProviderServer { provider, status: r.status, message },
        }
    }

    async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let r = self.send(method, path, body).await?;
        if (200..300).contains(&r.status) {
            Ok(r.body)
        } else {
            Err(self.error(&r))
        }
    }

    fn parse_info(body: &Value) -> Result<CollInfo> {
        let id = body
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "collection response has no id".into() })?
            .to_string();
        let meta = body.get("metadata").and_then(Value::as_object);
        let dims = meta
            .and_then(|m| m.get("nexura_dimensions"))
            .and_then(Value::as_u64)
            .or_else(|| body.get("dimension").and_then(Value::as_u64))
            .map(|d| d as usize);
        let cfg = body.get("configuration_json").or_else(|| body.get("configuration"));
        let metric = meta
            .and_then(|m| m.get("nexura_metric"))
            .and_then(Value::as_str)
            .and_then(metric_from_nexura)
            .or_else(|| {
                ["hnsw", "spann"]
                    .iter()
                    .find_map(|k| cfg.and_then(|c| c.pointer(&format!("/{k}/space"))).and_then(Value::as_str))
                    .and_then(metric_from_space)
            })
            .or_else(|| meta.and_then(|m| m.get("hnsw:space")).and_then(Value::as_str).and_then(metric_from_space))
            .unwrap_or(DistanceMetric::Euclidean); // Chroma's default space is l2
        Ok(CollInfo { id, dims, metric })
    }

    async fn info(&self, name: &str) -> Result<CollInfo> {
        if let Some(i) = self.cache.lock().get(name).cloned() {
            return Ok(i);
        }
        let r = self.send(Method::Get, &self.name_path(name), None).await?;
        if !(200..300).contains(&r.status) {
            return Err(if Self::is_not_found(&r) {
                NexuraError::NotFound(format!("collection '{name}' does not exist"))
            } else {
                self.error(&r)
            });
        }
        let i = Self::parse_info(&r.body)?;
        self.cache.lock().insert(name.to_string(), i.clone());
        Ok(i)
    }

    fn metadata_for(r: &VectorRecord) -> Result<Value> {
        if r.metadata.keys().any(|k| k.starts_with("_nexura_")) {
            return Err(NexuraError::validation("metadata keys starting with '_nexura_' are reserved by nexura-chroma"));
        }
        let mut m: Map<String, Value> = r.metadata.iter().filter(|(_, v)| is_scalar(v)).map(|(k, v)| (k.clone(), v.clone())).collect();
        let full = serde_json::to_string(&r.metadata).map_err(|e| NexuraError::Serialization(e.to_string()))?;
        m.insert(META_KEY.into(), Value::String(full));
        Ok(Value::Object(m))
    }

    fn metadata_from(v: Option<&Value>) -> Map<String, Value> {
        let Some(Value::Object(m)) = v else { return Map::new() };
        if let Some(Value::String(full)) = m.get(META_KEY) {
            if let Ok(Value::Object(orig)) = serde_json::from_str::<Value>(full) {
                return orig;
            }
        }
        m.iter().filter(|(k, _)| !k.starts_with("_nexura_")).map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    fn vector_from(v: Option<&Value>) -> Vec<f32> {
        match v {
            Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect(),
            _ => Vec::new(),
        }
    }

    fn text_from(v: Option<&Value>) -> Option<String> {
        v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
    }
}

fn arr<'a>(v: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    v.get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: format!("response has no '{key}' array") })
}

fn nth<'a>(v: &'a Value, key: &str, i: usize) -> Option<&'a Value> {
    v.get(key).and_then(Value::as_array).and_then(|a| a.get(i))
}

#[async_trait]
impl VectorStore for ChromaStore {
    fn backend(&self) -> &'static str {
        "chroma"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        if config.name.is_empty() {
            return Err(NexuraError::validation("collection name must not be empty"));
        }
        if config.dimensions == 0 {
            return Err(NexuraError::validation("collection dimensions must be > 0"));
        }
        let body = json!({
            "name": config.name,
            "get_or_create": true,
            "metadata": {"nexura_dimensions": config.dimensions, "nexura_metric": metric_label(config.metric)},
            "configuration": {"hnsw": {"space": space_name(config.metric)}},
        });
        let resp = self.call(Method::Post, &self.base(), Some(&body)).await?;
        let info = Self::parse_info(&resp)?;
        if let Some(d) = info.dims {
            if d != config.dimensions {
                return Err(NexuraError::DimensionMismatch { expected: d, actual: config.dimensions });
            }
        }
        if info.metric != config.metric {
            return Err(NexuraError::Conflict(format!(
                "collection '{}' exists with metric {:?}, requested {:?}",
                config.name, info.metric, config.metric
            )));
        }
        let info = CollInfo { dims: info.dims.or(Some(config.dimensions)), ..info };
        self.cache.lock().insert(config.name.clone(), info);
        Ok(())
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        self.cache.lock().remove(name);
        let r = self.send(Method::Delete, &self.name_path(name), None).await?;
        if (200..300).contains(&r.status) || Self::is_not_found(&r) {
            Ok(())
        } else {
            Err(self.error(&r))
        }
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        let r = self.send(Method::Get, &self.name_path(name), None).await?;
        if (200..300).contains(&r.status) {
            Ok(true)
        } else if Self::is_not_found(&r) {
            self.cache.lock().remove(name);
            Ok(false)
        } else {
            Err(self.error(&r))
        }
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let info = self.info(collection).await?;
        validate_records(&records, info.dims)?;
        let path = self.id_path(&info.id, "upsert");
        for chunk in records.chunks(self.config.batch_size) {
            let metadatas = chunk.iter().map(Self::metadata_for).collect::<Result<Vec<_>>>()?;
            let body = json!({
                "ids": chunk.iter().map(|r| &r.id).collect::<Vec<_>>(),
                "embeddings": chunk.iter().map(|r| &r.vector).collect::<Vec<_>>(),
                "documents": chunk.iter().map(|r| r.text.clone().unwrap_or_default()).collect::<Vec<_>>(),
                "metadatas": metadatas,
            });
            self.call(Method::Post, &path, Some(&body)).await?;
        }
        Ok(records.len())
    }

    async fn search(&self, collection: &str, query: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        let info = self.info(collection).await?;
        if let Some(d) = info.dims {
            if query.vector.len() != d {
                return Err(NexuraError::DimensionMismatch { expected: d, actual: query.vector.len() });
            }
        }
        if query.vector.iter().any(|x| !x.is_finite()) {
            return Err(NexuraError::validation("query vector has non-finite values"));
        }
        if query.top_k == 0 {
            return Ok(Vec::new());
        }
        let mut include = vec!["documents", "metadatas", "distances"];
        if query.include_vectors {
            include.push("embeddings");
        }
        let mut body = json!({"query_embeddings": [query.vector], "n_results": query.top_k, "include": include});
        if let Some(f) = &query.filter {
            to_chroma_filter(f)?.apply(&mut body);
        }
        let resp = self.call(Method::Post, &self.id_path(&info.id, "query"), Some(&body)).await?;
        let first = |key: &str| resp.get(key).and_then(Value::as_array).and_then(|a| a.first()).cloned().unwrap_or(Value::Null);
        let ids = first("ids");
        let ids = ids.as_array().ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "query response has no ids[0]".into() })?;
        let distances = first("distances");
        let documents = first("documents");
        let metadatas = first("metadatas");
        let embeddings = first("embeddings");
        let mut out = Vec::with_capacity(ids.len());
        for (i, id) in ids.iter().enumerate() {
            let d = distances.as_array().and_then(|a| a.get(i)).and_then(Value::as_f64).ok_or_else(|| NexuraError::ProviderResponse {
                provider: PROVIDER.into(),
                message: "query response is missing distances".into(),
            })? as f32;
            let score = similarity(info.metric, d);
            if query.min_score.is_some_and(|m| score < m) {
                continue;
            }
            let at = |v: &Value| v.as_array().and_then(|a| a.get(i)).cloned();
            let record = VectorRecord {
                id: id.as_str().unwrap_or_default().to_string(),
                vector: if query.include_vectors { Self::vector_from(at(&embeddings).as_ref()) } else { Vec::new() },
                text: Self::text_from(at(&documents).as_ref()),
                metadata: Self::metadata_from(at(&metadatas).as_ref()),
            };
            out.push(VectorSearchResult { record, score });
        }
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        Ok(out)
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let info = self.info(collection).await?;
        let body = json!({"ids": ids, "include": ["documents", "metadatas", "embeddings"]});
        let resp = self.call(Method::Post, &self.id_path(&info.id, "get"), Some(&body)).await?;
        let got = arr(&resp, "ids")?;
        let mut by_id: HashMap<String, VectorRecord> = HashMap::new();
        for (i, id) in got.iter().enumerate() {
            let id = id.as_str().unwrap_or_default().to_string();
            by_id.insert(
                id.clone(),
                VectorRecord {
                    id,
                    vector: Self::vector_from(nth(&resp, "embeddings", i)),
                    text: Self::text_from(nth(&resp, "documents", i)),
                    metadata: Self::metadata_from(nth(&resp, "metadatas", i)),
                },
            );
        }
        Ok(ids.iter().filter_map(|i| by_id.get(i).cloned()).collect())
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let info = self.info(collection).await?;
        self.call(Method::Post, &self.id_path(&info.id, "delete"), Some(&json!({"ids": ids}))).await?;
        Ok(ids.len())
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        let info = self.info(collection).await?;
        let Some(f) = filter else {
            let v = self.call(Method::Get, &self.id_path(&info.id, "count"), None).await?;
            return v
                .as_u64()
                .map(|n| n as usize)
                .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "count response is not an integer".into() });
        };
        let translated = to_chroma_filter(f)?;
        let mut total = 0usize;
        loop {
            let mut body = json!({"include": [], "limit": COUNT_PAGE, "offset": total});
            translated.apply(&mut body);
            let resp = self.call(Method::Post, &self.id_path(&info.id, "get"), Some(&body)).await?;
            let n = arr(&resp, "ids")?.len();
            total += n;
            if n < COUNT_PAGE {
                return Ok(total);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::DOCUMENT_FIELD;
    use nexura_core::http::{MockResponse, MockTransport};

    const P: &str = "http://c:8000/api/v2/tenants/default_tenant/databases/default_database/collections";

    fn store_with(cfg: ChromaConfig) -> (ChromaStore, MockTransport) {
        let mock = MockTransport::new();
        (ChromaStore::with_transport(cfg, mock.clone().arc()), mock)
    }

    fn store() -> (ChromaStore, MockTransport) {
        store_with(ChromaConfig::new("http://c:8000"))
    }

    fn coll(metric: &str, dims: Option<u64>) -> MockResponse {
        let mut md = json!({"nexura_metric": metric});
        if let Some(d) = dims {
            md["nexura_dimensions"] = json!(d);
        }
        MockResponse::json(200, json!({"id":"cid-1","name":"docs","metadata":md}))
    }

    fn ok() -> MockResponse {
        MockResponse::json(200, json!({}))
    }

    #[tokio::test]
    async fn ensure_collection_get_or_create_body_and_headers() {
        let (s, m) = store_with(ChromaConfig::new("http://c:8000/").with_api_key("tok-1"));
        m.push(coll("euclidean", Some(4)));
        s.ensure_collection(&CollectionConfig { name: "docs".into(), dimensions: 4, metric: DistanceMetric::Euclidean }).await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!((r.method, r.url.as_str()), (Method::Post, P));
        assert_eq!(
            r.json_body().unwrap(),
            json!({"name":"docs","get_or_create":true,
                   "metadata":{"nexura_dimensions":4,"nexura_metric":"euclidean"},
                   "configuration":{"hnsw":{"space":"l2"}}})
        );
        assert_eq!(r.header_value("x-chroma-token"), Some("tok-1"));
        assert!(r.header_value("authorization").is_none());
    }

    #[tokio::test]
    async fn bearer_auth_and_custom_tenant() {
        let (s, m) = store_with(ChromaConfig::new("http://c:8000").with_api_key("tok").with_auth(ChromaAuth::Bearer).with_tenant_database("t 1", "db"));
        m.push(coll("cosine", Some(2)));
        s.ensure_collection(&CollectionConfig::new("docs", 2)).await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!(r.url, "http://c:8000/api/v2/tenants/t%201/databases/db/collections");
        assert_eq!(r.header_value("authorization"), Some("Bearer tok"));
        assert!(r.header_value("x-chroma-token").is_none());
    }

    #[tokio::test]
    async fn ensure_collection_detects_mismatch() {
        let (s, m) = store();
        m.push(coll("cosine", Some(3)));
        assert!(matches!(
            s.ensure_collection(&CollectionConfig::new("docs", 5)).await.unwrap_err(),
            NexuraError::DimensionMismatch { expected: 3, actual: 5 }
        ));
        m.push(coll("dot", Some(3)));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("docs", 3)).await.unwrap_err(), NexuraError::Conflict(_)));
        // foreign collection without nexura metadata: metric from configuration_json
        m.push(MockResponse::json(200, json!({"id":"x","name":"docs","metadata":null,"configuration_json":{"hnsw":{"space":"cosine"}}})));
        s.ensure_collection(&CollectionConfig::new("docs", 3)).await.unwrap();
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("", 3)).await.unwrap_err(), NexuraError::Validation(_)));
    }

    #[tokio::test]
    async fn upsert_body_batches_and_metadata_projection() {
        let (s, m) = store_with(ChromaConfig::new("http://c:8000").with_batch_size(2));
        m.push(coll("cosine", Some(2))); // GET by name
        m.push(ok());
        m.push(ok());
        let mut meta = Map::new();
        meta.insert("lang".into(), json!("en"));
        meta.insert("year".into(), json!(2020));
        meta.insert("tags".into(), json!(["a"]));
        meta.insert("nested".into(), json!({"x": 1}));
        let recs = vec![
            VectorRecord::new("a", vec![1.0, 0.0]).with_text("hello").with_metadata(meta.clone()),
            VectorRecord::new("b", vec![0.0, 1.0]),
            VectorRecord::new("c", vec![0.5, 0.5]),
        ];
        assert_eq!(s.upsert("docs", recs).await.unwrap(), 3);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!((reqs[0].method, reqs[0].url.as_str()), (Method::Get, format!("{P}/docs").as_str()));
        assert_eq!(reqs[1].url, format!("{P}/cid-1/upsert"));
        let body = reqs[1].json_body().unwrap();
        assert_eq!(body["ids"], json!(["a", "b"]));
        assert_eq!(body["embeddings"], json!([[1.0, 0.0], [0.0, 1.0]]));
        assert_eq!(body["documents"], json!(["hello", ""]));
        let m0 = body["metadatas"][0].as_object().unwrap();
        assert_eq!(m0["lang"], "en");
        assert_eq!(m0["year"], 2020);
        assert!(!m0.contains_key("tags") && !m0.contains_key("nested"));
        let full: Value = serde_json::from_str(m0["_nexura_meta"].as_str().unwrap()).unwrap();
        assert_eq!(full, Value::Object(meta));
        assert_eq!(reqs[2].json_body().unwrap()["ids"], json!(["c"]));

        // reserved key + dims rejected before any request
        let n = m.requests().len();
        let mut bad = Map::new();
        bad.insert("_nexura_meta".into(), json!("x"));
        assert!(matches!(s.upsert("docs", vec![VectorRecord::new("z", vec![1.0, 1.0]).with_metadata(bad)]).await.unwrap_err(), NexuraError::Validation(_)));
        assert!(matches!(s.upsert("docs", vec![VectorRecord::new("z", vec![1.0])]).await.unwrap_err(), NexuraError::DimensionMismatch { .. }));
        assert_eq!(m.requests().len(), n);
    }

    fn query_resp(ids: &[&str], dists: &[f64]) -> MockResponse {
        MockResponse::json(
            200,
            json!({"ids":[ids],"distances":[dists],"documents":[ids.iter().map(|i| format!("doc-{i}")).collect::<Vec<_>>()],
                   "metadatas":[ids.iter().map(|_| json!({"k":1,"_nexura_meta":"{\"k\":1,\"deep\":{\"a\":[1]}}"})).collect::<Vec<_>>()],
                   "embeddings": null})
        )
    }

    #[tokio::test]
    async fn search_body_filter_and_cosine_conversion() {
        let (s, m) = store();
        m.push(coll("cosine", Some(2)));
        m.push(query_resp(&["a", "b"], &[0.1, 0.6]));
        let q = VectorSearchQuery::new(vec![1.0, 0.0], 3).with_filter(Filter::and(vec![
            Filter::eq("lang", "en"),
            Filter::Contains { field: DOCUMENT_FIELD.into(), value: json!("rust") },
        ]));
        let r = s.search("docs", &q).await.unwrap();
        let req = m.last_request().unwrap();
        assert_eq!(req.url, format!("{P}/cid-1/query"));
        assert_eq!(
            req.json_body().unwrap(),
            json!({"query_embeddings":[[1.0,0.0]],"n_results":3,"include":["documents","metadatas","distances"],
                   "where":{"lang":{"$eq":"en"}},"where_document":{"$contains":"rust"}})
        );
        assert_eq!(r.len(), 2);
        assert!((r[0].score - 0.9).abs() < 1e-6);
        assert!((r[1].score - 0.4).abs() < 1e-6);
        assert_eq!(r[0].record.text.as_deref(), Some("doc-a"));
        assert_eq!(r[0].record.metadata["deep"], json!({"a":[1]})); // exact roundtrip from _nexura_meta
        assert!(r[0].record.vector.is_empty());
    }

    #[tokio::test]
    async fn l2_squared_distance_and_ip_conversion() {
        let (s, m) = store();
        m.push(coll("euclidean", Some(2)));
        // squared distances 0, 4, 9 => euclidean 0, 2, 3 => 1, 1/3, 1/4
        m.push(query_resp(&["a", "b", "c"], &[0.0, 4.0, 9.0]));
        let r = s.search("docs", &VectorSearchQuery::new(vec![0.0, 0.0], 3)).await.unwrap();
        let scores: Vec<f32> = r.iter().map(|x| x.score).collect();
        assert!((scores[0] - 1.0).abs() < 1e-6 && (scores[1] - 1.0 / 3.0).abs() < 1e-6 && (scores[2] - 0.25).abs() < 1e-6, "{scores:?}");

        let (s, m) = store();
        m.push(MockResponse::json(200, json!({"id":"cid-2","name":"d","metadata":{"nexura_metric":"dot","nexura_dimensions":2}})));
        m.push(query_resp(&["a", "b"], &[-1.0, 0.5])); // ip d = 1 - dot => dot 2.0, 0.5
        let mut q = VectorSearchQuery::new(vec![1.0, 1.0], 2);
        q.min_score = Some(1.0);
        let r = s.search("d", &q).await.unwrap();
        assert_eq!(r.len(), 1);
        assert!((r[0].score - 2.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn include_vectors_and_guards() {
        let (s, m) = store();
        m.push(coll("cosine", Some(2)));
        m.push(MockResponse::json(200, json!({"ids":[["a"]],"distances":[[0.0]],"documents":[[""]],"metadatas":[[{}]],"embeddings":[[[0.5,0.25]]]})));
        let mut q = VectorSearchQuery::new(vec![1.0, 0.0], 1);
        q.include_vectors = true;
        let r = s.search("docs", &q).await.unwrap();
        assert_eq!(r[0].record.vector, vec![0.5, 0.25]);
        assert_eq!(r[0].record.text, None);
        assert_eq!(m.last_request().unwrap().json_body().unwrap()["include"], json!(["documents","metadatas","distances","embeddings"]));
        let n = m.requests().len();
        assert!(matches!(s.search("docs", &VectorSearchQuery::new(vec![1.0], 1)).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 2, actual: 1 }));
        assert!(s.search("docs", &VectorSearchQuery::new(vec![1.0, 0.0], 0)).await.unwrap().is_empty());
        // unsupported filter surfaces as a validation error without a request
        let q = VectorSearchQuery::new(vec![1.0, 0.0], 1).with_filter(Filter::eq("a.b", 1));
        assert!(matches!(s.search("docs", &q).await.unwrap_err(), NexuraError::Validation(_)));
        assert_eq!(m.requests().len(), n);
    }

    #[tokio::test]
    async fn get_delete_count() {
        let (s, m) = store();
        m.push(coll("cosine", Some(2)));
        m.push(MockResponse::json(200, json!({
            "ids":["b","a"],"documents":["","txt"],"metadatas":[{"x":1},{"_nexura_meta":"{\"x\":2}"}],
            "embeddings":[[1.0,2.0],[3.0,4.0]]
        })));
        let got = s.get("docs", &["a".into(), "nope".into(), "b".into()]).await.unwrap();
        assert_eq!(got.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(got[0].text.as_deref(), Some("txt"));
        assert_eq!(got[0].metadata["x"], 2);
        assert_eq!(got[1].metadata["x"], 1);
        assert_eq!(got[0].vector, vec![3.0, 4.0]);
        let r = m.last_request().unwrap();
        assert_eq!(r.url, format!("{P}/cid-1/get"));
        assert_eq!(r.json_body().unwrap(), json!({"ids":["a","nope","b"],"include":["documents","metadatas","embeddings"]}));

        m.push(ok());
        assert_eq!(s.delete("docs", &["a".into()]).await.unwrap(), 1);
        let r = m.last_request().unwrap();
        assert_eq!((r.method, r.url.as_str()), (Method::Post, format!("{P}/cid-1/delete").as_str()));
        assert_eq!(r.json_body().unwrap(), json!({"ids":["a"]}));

        m.push(MockResponse::json(200, json!(42)));
        assert_eq!(s.count("docs", None).await.unwrap(), 42);
        let r = m.last_request().unwrap();
        assert_eq!((r.method, r.url.as_str()), (Method::Get, format!("{P}/cid-1/count").as_str()));
        assert!(r.body.is_none());

        m.push(MockResponse::json(200, json!({"ids":["x","y"]})));
        assert_eq!(s.count("docs", Some(&Filter::Gt { field: "n".into(), value: 1.0 })).await.unwrap(), 2);
        assert_eq!(
            m.last_request().unwrap().json_body().unwrap(),
            json!({"include":[],"limit":1000,"offset":0,"where":{"n":{"$gt":1}}})
        );
    }

    #[tokio::test]
    async fn filtered_count_paginates() {
        let (s, m) = store();
        m.push(coll("cosine", Some(2)));
        let page: Vec<String> = (0..1000).map(|i| format!("i{i}")).collect();
        m.push(MockResponse::json(200, json!({"ids": page})));
        m.push(MockResponse::json(200, json!({"ids": ["last"]})));
        assert_eq!(s.count("docs", Some(&Filter::eq("a", 1))).await.unwrap(), 1001);
        let reqs = m.requests();
        assert_eq!(reqs[2].json_body().unwrap()["offset"], 1000);
    }

    #[tokio::test]
    async fn lifecycle_and_errors() {
        let (s, m) = store_with(ChromaConfig::new("http://c:8000").with_api_key("very-secret"));
        m.push(coll("cosine", Some(2)));
        assert!(s.collection_exists("docs").await.unwrap());
        m.push(MockResponse::json(404, json!({"error":"NotFoundError","message":"Collection docs does not exist."})));
        assert!(!s.collection_exists("docs").await.unwrap());
        m.push(MockResponse::json(500, json!({"error":"InternalError","message":"Collection [docs] does not exist"})));
        assert!(!s.collection_exists("docs").await.unwrap());
        m.push(ok());
        s.delete_collection("a b").await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!((r.method, r.url.as_str()), (Method::Delete, format!("{P}/a%20b").as_str()));
        m.push(MockResponse::json(404, json!({"message":"gone"})));
        s.delete_collection("a b").await.unwrap();

        m.push(MockResponse::json(401, json!({"error":"Unauthorized","message":"bad token very-secret"})));
        let e = s.ensure_collection(&CollectionConfig::new("docs", 2)).await.unwrap_err();
        assert!(matches!(e, NexuraError::ProviderAuth { .. }));
        assert!(!e.to_string().contains("very-secret"), "{e}");
        m.push(MockResponse::json(500, json!({"message":"boom"})));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("docs", 2)).await.unwrap_err(), NexuraError::ProviderServer { .. }));
        m.push(MockResponse::json(404, json!({"message":"x"})));
        assert!(matches!(s.count("missing", None).await.unwrap_err(), NexuraError::NotFound(_)));
    }
}
