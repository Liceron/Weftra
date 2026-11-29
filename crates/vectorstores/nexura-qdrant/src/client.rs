//! The Qdrant REST client.
//!
//! Endpoints (Qdrant REST, <https://api.qdrant.tech/api-reference>):
//! `PUT|GET|DELETE /collections/{name}`, `PUT /collections/{name}/points?wait=true`,
//! `POST /collections/{name}/points/query` (the Query API, which replaced
//! `/points/search`; response `result.points[]`), `POST /collections/{name}/points` (retrieve by
//! ids), `POST /collections/{name}/points/delete?wait=true`, `POST /collections/{name}/points/count`.
//! Auth is the `api-key` header.
//!
//! Qdrant point ids must be unsigned integers or UUIDs, so every record id is mapped to
//! `uuid5(NAMESPACE_URL, id)` ([`point_id`]) and the original id is stored in the payload as
//! `nexura_id`. Payload layout: `{"nexura_id": .., "text": .., "metadata": {..}}`.
//!
//! Qdrant L2-normalises vectors in Cosine collections on write (`[0,0,5]` is read back as
//! `[0,0,1]`), so `get`/`search` with vectors return the unit-length vector for Cosine
//! collections. Direction (and therefore every Cosine score) is preserved; magnitude is not.
//!
//! Scores: Qdrant returns similarity for Cosine and Dot (higher is better, used as-is) and the
//! actual L2 *distance* for Euclid (lower is better), which is converted to `1 / (1 + d)` so
//! every score follows the "higher is better" convention of [`DistanceMetric::score`].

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

use crate::config::QdrantConfig;
use crate::filter::to_qdrant_filter;

const PROVIDER: &str = "qdrant";
const PATH_ENCODE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

/// Map an arbitrary record id to the deterministic UUID used as Qdrant point id.
pub fn point_id(id: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, id.as_bytes()).to_string()
}

#[derive(Debug, Clone, Copy)]
struct CollInfo {
    dims: usize,
    metric: DistanceMetric,
}

struct Reply {
    status: u16,
    body: Value,
}

/// A [`VectorStore`] backed by Qdrant's REST API.
pub struct QdrantStore {
    config: QdrantConfig,
    transport: DynTransport,
    cache: Mutex<HashMap<String, CollInfo>>,
}

impl std::fmt::Debug for QdrantStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QdrantStore").field("config", &self.config).finish()
    }
}

fn distance_name(m: DistanceMetric) -> &'static str {
    match m {
        DistanceMetric::Cosine => "Cosine",
        DistanceMetric::Dot => "Dot",
        DistanceMetric::Euclidean => "Euclid",
    }
}

fn parse_distance(s: &str) -> Result<DistanceMetric> {
    match s {
        "Cosine" => Ok(DistanceMetric::Cosine),
        "Dot" => Ok(DistanceMetric::Dot),
        "Euclid" => Ok(DistanceMetric::Euclidean),
        other => Err(NexuraError::VectorStore(format!("qdrant collection uses unsupported distance '{other}'"))),
    }
}

impl QdrantStore {
    /// Store using the shared reqwest transport.
    pub fn new(config: QdrantConfig) -> Self {
        Self::with_transport(config, ReqwestTransport::shared())
    }

    /// Store using `QDRANT_URL` / `QDRANT_API_KEY`.
    pub fn from_env() -> Self {
        Self::new(QdrantConfig::from_env())
    }

    /// Store with an injected transport (tests use `MockTransport`).
    pub fn with_transport(config: QdrantConfig, transport: DynTransport) -> Self {
        Self { config, transport, cache: Mutex::new(HashMap::new()) }
    }

    /// The configuration in use.
    pub fn config(&self) -> &QdrantConfig {
        &self.config
    }

    fn col_path(name: &str) -> String {
        format!("/collections/{}", utf8_percent_encode(name, PATH_ENCODE))
    }

    async fn send(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Reply> {
        let mut req = HttpRequest::new(method, format!("{}{}", self.config.url, path)).timeout(self.config.timeout);
        if let Some(k) = &self.config.api_key {
            req = req.header("api-key", k.clone());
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
            serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": safe_error_snippet(&text, &self.secrets())}))
        };
        Ok(Reply { status, body })
    }

    fn secrets(&self) -> Vec<&str> {
        self.config.api_key.as_deref().into_iter().collect()
    }

    fn error(&self, status: u16, body: &Value) -> NexuraError {
        let raw = body
            .pointer("/status/error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| body.to_string());
        let message = format!("HTTP {status}: {}", safe_error_snippet(&raw, &self.secrets()));
        let provider = PROVIDER.to_string();
        match status {
            401 | 403 => NexuraError::ProviderAuth { provider, message },
            404 => NexuraError::NotFound(message),
            429 => NexuraError::ProviderRateLimited { provider, message, retry_after: None, quota_exceeded: false },
            400 if raw.to_lowercase().contains("dimension") => {
                match parse_dims(&raw) {
                    Some((expected, actual)) => NexuraError::DimensionMismatch { expected, actual },
                    None => NexuraError::VectorStore(message),
                }
            }
            400..=499 => NexuraError::ProviderClient { provider, status, message, code: None },
            _ => NexuraError::ProviderServer { provider, status, message },
        }
    }

    async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let r = self.send(method, path, body).await?;
        if (200..300).contains(&r.status) {
            Ok(r.body)
        } else {
            Err(self.error(r.status, &r.body))
        }
    }

    fn parse_info(body: &Value) -> Result<CollInfo> {
        let vectors = body
            .pointer("/result/config/params/vectors")
            .ok_or_else(|| NexuraError::VectorStore("qdrant collection response has no vectors config".into()))?;
        let (Some(size), Some(dist)) = (vectors.get("size").and_then(Value::as_u64), vectors.get("distance").and_then(Value::as_str)) else {
            return Err(NexuraError::VectorStore("qdrant collection uses named vectors, which nexura-qdrant does not manage".into()));
        };
        Ok(CollInfo { dims: size as usize, metric: parse_distance(dist)? })
    }

    /// Fetch (uncached) collection info; `None` when the collection does not exist.
    async fn fetch_info(&self, name: &str) -> Result<Option<CollInfo>> {
        let r = self.send(Method::Get, &Self::col_path(name), None).await?;
        match r.status {
            200..=299 => Ok(Some(Self::parse_info(&r.body)?)),
            404 => Ok(None),
            s => Err(self.error(s, &r.body)),
        }
    }

    async fn info(&self, name: &str) -> Result<CollInfo> {
        if let Some(i) = self.cache.lock().get(name).copied() {
            return Ok(i);
        }
        let i = self
            .fetch_info(name)
            .await?
            .ok_or_else(|| NexuraError::NotFound(format!("collection '{name}' does not exist")))?;
        self.cache.lock().insert(name.to_string(), i);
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

    /// Builds the stored payload (the vector itself is stored as the point vector only).
    fn payload(r: &VectorRecord) -> Value {
        let mut p = Map::new();
        p.insert("nexura_id".into(), json!(r.id));
        if let Some(t) = &r.text {
            p.insert("text".into(), json!(t));
        }
        p.insert("metadata".into(), Value::Object(r.metadata.clone()));
        Value::Object(p)
    }

    fn record_from_point(p: &Value) -> Result<VectorRecord> {
        let payload = p.get("payload").cloned().unwrap_or(Value::Null);
        let id = payload
            .get("nexura_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| p.get("id").map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))
            .ok_or_else(|| NexuraError::VectorStore("qdrant point without id".into()))?;
        let vector = match p.get("vector") {
            Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect(),
            _ => Vec::new(),
        };
        Ok(VectorRecord {
            id,
            vector,
            text: payload.get("text").and_then(Value::as_str).map(str::to_string),
            metadata: payload.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default(),
        })
    }

    fn to_similarity(metric: DistanceMetric, raw: f32) -> f32 {
        match metric {
            DistanceMetric::Euclidean => 1.0 / (1.0 + raw),
            _ => raw,
        }
    }
}

fn parse_dims(msg: &str) -> Option<(usize, usize)> {
    // e.g. "Wrong input: Vector dimension error: expected dim: 3, got 2"
    let after = msg.split("expected dim:").nth(1)?;
    let mut nums = after.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty());
    Some((nums.next()?.parse().ok()?, nums.next()?.parse().ok()?))
}

#[async_trait]
impl VectorStore for QdrantStore {
    fn backend(&self) -> &'static str {
        "qdrant"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        if config.name.is_empty() {
            return Err(NexuraError::validation("collection name must not be empty"));
        }
        if config.dimensions == 0 {
            return Err(NexuraError::validation("collection dimensions must be > 0"));
        }
        let info = match self.fetch_info(&config.name).await? {
            Some(existing) => {
                Self::verify(config, existing)?;
                existing
            }
            None => {
                let body = json!({"vectors": {"size": config.dimensions, "distance": distance_name(config.metric)}});
                let r = self.send(Method::Put, &Self::col_path(&config.name), Some(&body)).await?;
                match r.status {
                    200..=299 => {}
                    409 => {
                        // created concurrently: verify what is there
                        let existing = self
                            .fetch_info(&config.name)
                            .await?
                            .ok_or_else(|| NexuraError::VectorStore("collection reported as existing but cannot be read".into()))?;
                        Self::verify(config, existing)?;
                    }
                    s => return Err(self.error(s, &r.body)),
                }
                CollInfo { dims: config.dimensions, metric: config.metric }
            }
        };
        self.cache.lock().insert(config.name.clone(), info);
        Ok(())
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        self.cache.lock().remove(name);
        let r = self.send(Method::Delete, &Self::col_path(name), None).await?;
        match r.status {
            200..=299 | 404 => Ok(()),
            s => Err(self.error(s, &r.body)),
        }
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        let r = self.send(Method::Get, &Self::col_path(name), None).await?;
        match r.status {
            200..=299 => Ok(true),
            404 => {
                self.cache.lock().remove(name);
                Ok(false)
            }
            s => Err(self.error(s, &r.body)),
        }
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let info = self.info(collection).await?;
        validate_records(&records, Some(info.dims))?;
        let path = format!("{}/points?wait=true", Self::col_path(collection));
        for chunk in records.chunks(self.config.batch_size) {
            let points: Vec<Value> = chunk
                .iter()
                .map(|r| json!({"id": point_id(&r.id), "vector": r.vector, "payload": Self::payload(r)}))
                .collect();
            self.call(Method::Put, &path, Some(&json!({"points": points}))).await?;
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
        let mut body = json!({
            "query": query.vector,
            "limit": query.top_k,
            "with_payload": true,
            "with_vector": query.include_vectors,
        });
        if let Some(f) = &query.filter {
            let f = to_qdrant_filter(f)?;
            if f.as_object().is_some_and(|o| !o.is_empty()) {
                body["filter"] = f;
            }
        }
        let resp = self.call(Method::Post, &format!("{}/points/query", Self::col_path(collection)), Some(&body)).await?;
        let points = resp
            .pointer("/result/points")
            .and_then(Value::as_array)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "query response has no result.points".into() })?;
        let mut out = Vec::with_capacity(points.len());
        for p in points {
            let raw = p
                .get("score")
                .and_then(Value::as_f64)
                .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "point without score".into() })?
                as f32;
            let score = Self::to_similarity(info.metric, raw);
            if query.min_score.is_some_and(|m| score < m) {
                continue;
            }
            out.push(VectorSearchResult { record: Self::record_from_point(p)?, score });
        }
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        Ok(out)
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let body = json!({"ids": ids.iter().map(|i| point_id(i)).collect::<Vec<_>>(), "with_payload": true, "with_vector": true});
        let resp = self.call(Method::Post, &format!("{}/points", Self::col_path(collection)), Some(&body)).await?;
        let points = resp
            .get("result")
            .and_then(Value::as_array)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "retrieve response has no result array".into() })?;
        let mut by_id: HashMap<String, VectorRecord> = HashMap::new();
        for p in points {
            let r = Self::record_from_point(p)?;
            by_id.insert(r.id.clone(), r);
        }
        Ok(ids.iter().filter_map(|i| by_id.get(i).cloned()).collect())
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let body = json!({"points": ids.iter().map(|i| point_id(i)).collect::<Vec<_>>()});
        self.call(Method::Post, &format!("{}/points/delete?wait=true", Self::col_path(collection)), Some(&body)).await?;
        Ok(ids.len())
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        let mut body = json!({"exact": true});
        if let Some(f) = filter {
            let f = to_qdrant_filter(f)?;
            if f.as_object().is_some_and(|o| !o.is_empty()) {
                body["filter"] = f;
            }
        }
        let resp = self.call(Method::Post, &format!("{}/points/count", Self::col_path(collection)), Some(&body)).await?;
        resp.pointer("/result/count")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "count response has no result.count".into() })
    }
}

/// Convenience: box a store as `Arc<dyn VectorStore>`.
impl From<QdrantStore> for Arc<dyn VectorStore> {
    fn from(s: QdrantStore) -> Self {
        Arc::new(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexura_core::http::{MockResponse, MockTransport};

    fn store(key: Option<&str>) -> (QdrantStore, MockTransport) {
        let mock = MockTransport::new();
        let mut cfg = QdrantConfig::new("http://q:6333/");
        if let Some(k) = key {
            cfg = cfg.with_api_key(k);
        }
        (QdrantStore::with_transport(cfg, mock.clone().arc()), mock)
    }

    fn coll(size: usize, dist: &str) -> MockResponse {
        MockResponse::json(200, json!({"result":{"config":{"params":{"vectors":{"size":size,"distance":dist}}}},"status":"ok"}))
    }

    fn ok() -> MockResponse {
        MockResponse::json(200, json!({"result":{"status":"completed"},"status":"ok"}))
    }

    #[test]
    fn point_ids_are_stable_uuid5() {
        assert_eq!(point_id("doc/1"), "2e44e388-f616-56df-8aa1-e9583dd1f133");
        assert_eq!(point_id("a"), "e1407479-3136-56c0-9908-bb02fb0339e2");
    }

    #[tokio::test]
    async fn ensure_collection_creates_when_missing() {
        let (s, m) = store(Some("k-123"));
        m.push(MockResponse::json(404, json!({"status":{"error":"Not found: Collection `my col` doesn't exist!"}})));
        m.push(ok());
        s.ensure_collection(&CollectionConfig { name: "my col".into(), dimensions: 4, metric: DistanceMetric::Euclidean }).await.unwrap();
        let reqs = m.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, Method::Get);
        assert_eq!(reqs[0].url, "http://q:6333/collections/my%20col");
        assert_eq!(reqs[1].method, Method::Put);
        assert_eq!(reqs[1].url, "http://q:6333/collections/my%20col");
        assert_eq!(reqs[1].json_body().unwrap(), json!({"vectors":{"size":4,"distance":"Euclid"}}));
        for r in &reqs {
            assert_eq!(r.header_value("api-key"), Some("k-123"));
        }
        assert_eq!(reqs[1].header_value("content-type"), Some("application/json"));
    }

    #[tokio::test]
    async fn ensure_collection_existing_is_idempotent_and_checks_config() {
        let (s, m) = store(None);
        m.push(coll(3, "Cosine"));
        let cfg = CollectionConfig::new("c", 3);
        s.ensure_collection(&cfg).await.unwrap();
        assert_eq!(m.requests().len(), 1);
        assert!(m.requests()[0].header_value("api-key").is_none());

        m.push(coll(3, "Cosine"));
        let err = s.ensure_collection(&CollectionConfig::new("c", 5)).await.unwrap_err();
        assert!(matches!(err, NexuraError::DimensionMismatch { expected: 3, actual: 5 }), "{err:?}");
        m.push(coll(3, "Dot"));
        assert!(matches!(s.ensure_collection(&cfg).await.unwrap_err(), NexuraError::Conflict(_)));
        assert!(matches!(
            s.ensure_collection(&CollectionConfig::new("", 3)).await.unwrap_err(),
            NexuraError::Validation(_)
        ));
    }

    #[tokio::test]
    async fn upsert_maps_ids_batches_and_checks_dims_locally() {
        let (s, m) = store(Some("k"));
        m.push(coll(2, "Cosine"));
        m.push(ok());
        m.push(ok());
        let mut meta = Map::new();
        meta.insert("lang".into(), json!("en"));
        let recs = vec![
            VectorRecord::new("doc/1", vec![1.0, 0.0]).with_text("hello").with_metadata(meta),
            VectorRecord::new("a", vec![0.0, 1.0]),
            VectorRecord::new("a2", vec![0.5, 0.5]),
        ];
        let s = QdrantStore::with_transport(s.config.clone().with_batch_size(2), m.clone().arc());
        assert_eq!(s.upsert("docs", recs).await.unwrap(), 3);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 3); // 1 info GET + 2 batches
        assert_eq!(reqs[1].method, Method::Put);
        assert_eq!(reqs[1].url, "http://q:6333/collections/docs/points?wait=true");
        assert_eq!(
            reqs[1].json_body().unwrap(),
            json!({"points":[
                {"id":"2e44e388-f616-56df-8aa1-e9583dd1f133","vector":[1.0,0.0],
                 "payload":{"nexura_id":"doc/1","text":"hello","metadata":{"lang":"en"}}},
                {"id":"e1407479-3136-56c0-9908-bb02fb0339e2","vector":[0.0,1.0],
                 "payload":{"nexura_id":"a","metadata":{}}}
            ]})
        );
        assert_eq!(reqs[2].json_body().unwrap()["points"].as_array().unwrap().len(), 1);

        // dims known from cache: no further HTTP for a bad record
        let before = m.requests().len();
        let err = s.upsert("docs", vec![VectorRecord::new("x", vec![1.0])]).await.unwrap_err();
        assert!(matches!(err, NexuraError::DimensionMismatch { expected: 2, actual: 1 }));
        assert_eq!(m.requests().len(), before);
        assert_eq!(s.upsert("docs", vec![]).await.unwrap(), 0);
    }

    fn hit(id: &str, score: f64, vector: Option<Vec<f32>>) -> Value {
        let mut p = json!({"id": point_id(id), "version": 1, "score": score,
            "payload": {"nexura_id": id, "text": format!("t-{id}"), "metadata": {"k": 1}}});
        if let Some(v) = vector {
            p["vector"] = json!(v);
        }
        p
    }

    #[tokio::test]
    async fn search_request_body_and_cosine_scores() {
        let (s, m) = store(Some("k"));
        m.push(coll(2, "Cosine"));
        m.push(MockResponse::json(200, json!({"result":{"points":[hit("a", 0.9, None), hit("b", 0.4, None)]},"status":"ok"})));
        let q = VectorSearchQuery::new(vec![1.0, 0.0], 5).with_filter(Filter::eq("lang", "en"));
        let r = s.search("docs", &q).await.unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].record.id, "a");
        assert_eq!(r[0].record.text.as_deref(), Some("t-a"));
        assert_eq!(r[0].record.metadata["k"], 1);
        assert!((r[0].score - 0.9).abs() < 1e-6);
        let req = m.last_request().unwrap();
        assert_eq!(req.method, Method::Post);
        assert_eq!(req.url, "http://q:6333/collections/docs/points/query");
        assert_eq!(
            req.json_body().unwrap(),
            json!({"query":[1.0,0.0],"limit":5,"with_payload":true,"with_vector":false,
                   "filter":{"must":[{"key":"metadata.lang","match":{"value":"en"}}]}})
        );
        assert_eq!(req.header_value("api-key"), Some("k"));
    }

    #[tokio::test]
    async fn euclid_distance_is_converted_and_min_score_applies() {
        let (s, m) = store(None);
        m.push(coll(2, "Euclid"));
        m.push(MockResponse::json(
            200,
            json!({"result":{"points":[hit("near", 0.0, Some(vec![0.0, 0.0])), hit("mid", 1.0, None), hit("far", 3.0, None)]}}),
        ));
        let mut q = VectorSearchQuery::new(vec![0.0, 0.0], 3);
        q.include_vectors = true;
        q.min_score = Some(0.3);
        let r = s.search("c", &q).await.unwrap();
        assert_eq!(r.iter().map(|x| x.record.id.as_str()).collect::<Vec<_>>(), vec!["near", "mid"]);
        assert!((r[0].score - 1.0).abs() < 1e-6);
        assert!((r[1].score - 0.5).abs() < 1e-6); // 1/(1+1)
        assert_eq!(r[0].record.vector, vec![0.0, 0.0]);
        assert_eq!(m.last_request().unwrap().json_body().unwrap()["with_vector"], true);

        m.push(MockResponse::json(200, json!({"result":{"points":[hit("far", 3.0, None)]}})));
        let r = s.search("c", &VectorSearchQuery::new(vec![0.0, 0.0], 1)).await.unwrap();
        assert!((r[0].score - 0.25).abs() < 1e-6); // 1/(1+3)
    }

    #[tokio::test]
    async fn dot_scores_pass_through_and_search_guards() {
        let (s, m) = store(None);
        m.push(coll(2, "Dot"));
        m.push(MockResponse::json(200, json!({"result":{"points":[hit("a", 7.5, None)]}})));
        assert!((s.search("c", &VectorSearchQuery::new(vec![1.0, 1.0], 1)).await.unwrap()[0].score - 7.5).abs() < 1e-6);
        let n = m.requests().len();
        assert!(matches!(
            s.search("c", &VectorSearchQuery::new(vec![1.0], 1)).await.unwrap_err(),
            NexuraError::DimensionMismatch { expected: 2, actual: 1 }
        ));
        assert!(s.search("c", &VectorSearchQuery::new(vec![1.0, 1.0], 0)).await.unwrap().is_empty());
        assert_eq!(m.requests().len(), n);
    }

    #[tokio::test]
    async fn cosine_upsert_does_not_duplicate_vector_in_payload() {
        let (s, m) = store(None);
        m.push(coll(3, "Cosine"));
        m.push(MockResponse::json(200, json!({"result":{"status":"completed"}})));
        s.upsert("c", vec![VectorRecord::new("a", vec![0.0, 0.0, 5.0])]).await.unwrap();
        let body = m.last_request().unwrap().json_body().unwrap();
        assert_eq!(body["points"][0]["vector"], json!([0.0, 0.0, 5.0]));
        assert!(body["points"][0]["payload"].get("nexura_vector").is_none());
    }

    #[tokio::test]
    async fn get_delete_count_requests() {
        let (s, m) = store(Some("k"));
        m.push(MockResponse::json(200, json!({"result":[
            {"id": point_id("b"), "payload":{"nexura_id":"b","metadata":{}}, "vector":[1.0,2.0]},
            {"id": point_id("a"), "payload":{"nexura_id":"a","text":"x","metadata":{}}, "vector":[3.0,4.0]}
        ]})));
        let got = s.get("c", &["a".into(), "zz".into(), "b".into()]).await.unwrap();
        assert_eq!(got.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(got[0].vector, vec![3.0, 4.0]);
        let r = m.last_request().unwrap();
        assert_eq!(r.url, "http://q:6333/collections/c/points");
        assert_eq!(
            r.json_body().unwrap(),
            json!({"ids":[point_id("a"),point_id("zz"),point_id("b")],"with_payload":true,"with_vector":true})
        );

        m.push(ok());
        assert_eq!(s.delete("c", &["a".into(), "b".into()]).await.unwrap(), 2);
        let r = m.last_request().unwrap();
        assert_eq!(r.url, "http://q:6333/collections/c/points/delete?wait=true");
        assert_eq!(r.json_body().unwrap(), json!({"points":[point_id("a"),point_id("b")]}));

        m.push(MockResponse::json(200, json!({"result":{"count":7}})));
        assert_eq!(s.count("c", None).await.unwrap(), 7);
        assert_eq!(m.last_request().unwrap().url, "http://q:6333/collections/c/points/count");
        assert_eq!(m.last_request().unwrap().json_body().unwrap(), json!({"exact":true}));
        m.push(MockResponse::json(200, json!({"result":{"count":2}})));
        s.count("c", Some(&Filter::Gt { field: "n".into(), value: 1.0 })).await.unwrap();
        assert_eq!(
            m.last_request().unwrap().json_body().unwrap(),
            json!({"exact":true,"filter":{"must":[{"key":"metadata.n","range":{"gt":1.0}}]}})
        );
        let n = m.requests().len();
        assert!(s.get("c", &[]).await.unwrap().is_empty());
        assert_eq!(s.delete("c", &[]).await.unwrap(), 0);
        assert_eq!(m.requests().len(), n);
    }

    #[tokio::test]
    async fn collection_lifecycle_calls() {
        let (s, m) = store(Some("k"));
        m.push(coll(2, "Cosine"));
        assert!(s.collection_exists("c").await.unwrap());
        m.push(MockResponse::json(404, json!({"status":{"error":"nope"}})));
        assert!(!s.collection_exists("c").await.unwrap());
        m.push(ok());
        s.delete_collection("c").await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!((r.method, r.url.as_str()), (Method::Delete, "http://q:6333/collections/c"));
        m.push(MockResponse::json(404, json!({"status":{"error":"nope"}})));
        s.delete_collection("c").await.unwrap(); // idempotent
    }

    #[tokio::test]
    async fn errors_are_typed_and_never_leak_the_key() {
        let (s, m) = store(Some("super-secret"));
        m.push(MockResponse::json(403, json!({"status":{"error":"Forbidden: bad key super-secret"}})));
        let e = s.count("c", None).await.unwrap_err();
        assert!(matches!(e, NexuraError::ProviderAuth { .. }));
        assert!(!e.to_string().contains("super-secret"), "{e}");
        m.push(MockResponse::json(500, json!({"status":{"error":"boom"}})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::ProviderServer { status: 500, .. }));
        m.push(MockResponse::json(429, json!({"status":{"error":"slow down"}})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::ProviderRateLimited { .. }));
        m.push(MockResponse::json(404, json!({"status":{"error":"missing"}})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::NotFound(_)));
        m.push(MockResponse::json(400, json!({"status":{"error":"Wrong input: Vector dimension error: expected dim: 3, got 2"}})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 3, actual: 2 }));
        m.push(MockResponse::json(400, json!({"status":{"error":"bad filter"}})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::ProviderClient { status: 400, .. }));
    }

    #[tokio::test]
    async fn missing_collection_on_search_is_not_found() {
        let (s, m) = store(None);
        m.push(MockResponse::json(404, json!({"status":{"error":"x"}})));
        assert!(matches!(s.search("nope", &VectorSearchQuery::new(vec![1.0], 1)).await.unwrap_err(), NexuraError::NotFound(_)));
    }
}
