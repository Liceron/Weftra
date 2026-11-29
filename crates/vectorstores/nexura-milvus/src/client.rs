//! The Milvus / Zilliz RESTful v2 client.
//!
//! Endpoints (Milvus RESTful API v2, <https://milvus.io/api-reference/restful/v2.5.x/v2/>; every
//! call is `POST`, body carries `dbName` + `collectionName`):
//! `/v2/vectordb/collections/{has,create,describe,drop}` (create uses the custom-schema form,
//! <https://milvus.io/api-reference/restful/v2.5.x/v2/Collection%20(v2)/Create.md>),
//! `/v2/vectordb/entities/{upsert,search,get,query,delete}`
//! (<https://milvus.io/api-reference/restful/v2.5.x/v2/Vector%20(v2)/Search.md>, `.../Query.md`,
//! `.../Get.md`). Counting is `entities/query` with `outputFields: ["count(*)"]`.
//! Auth is `Authorization: Bearer <token>`.
//!
//! Every response is `{"code": 0, "data": ..}` on success; failures are reported with a non-zero
//! `code` and `message`, often inside an HTTP 200, so the body is always checked.
//!
//! Collection schema: `id` (VarChar primary key, max 512 chars, the record id unchanged),
//! `vector` (FloatVector), `text` (VarChar, `""` is read back as `None`) and `metadata` (JSON).
//! The collection is created with `consistencyLevel: Strong` so acknowledged writes are visible to
//! the next read, and with an `AUTOINDEX` index on `vector` (which also loads the collection).
//!
//! Scores: Milvus returns `distance` as similarity for `COSINE` and `IP` (higher is better,
//! used as-is) and, for `L2`, the Euclidean distance computed *before* the square root (the
//! squared distance, per Milvus' metric-type documentation, recalled rather than re-fetched);
//! it is converted with `1 / (1 + sqrt(d))` to match [`DistanceMetric::score`].

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::http::{safe_error_snippet, DynTransport, HttpRequest, Method, ReqwestTransport};
use nexura_core::vectorstore::validate_records;
use nexura_core::{
    CollectionConfig, DistanceMetric, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::config::MilvusConfig;
use crate::filter::to_milvus_filter;

const PROVIDER: &str = "milvus";
const MAX_ID_LEN: usize = 512;
/// `limit + offset` must stay below this.
const MAX_LIMIT: usize = 16_383;

#[derive(Debug, Clone, Copy)]
struct CollInfo {
    dims: usize,
    metric: DistanceMetric,
}

/// A [`VectorStore`] backed by Milvus / Zilliz Cloud's RESTful v2 API.
pub struct MilvusStore {
    config: MilvusConfig,
    transport: DynTransport,
    cache: Mutex<HashMap<String, CollInfo>>,
}

impl std::fmt::Debug for MilvusStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MilvusStore").field("config", &self.config).finish()
    }
}

fn metric_name(m: DistanceMetric) -> &'static str {
    match m {
        DistanceMetric::Cosine => "COSINE",
        DistanceMetric::Dot => "IP",
        DistanceMetric::Euclidean => "L2",
    }
}

fn parse_metric(s: &str) -> Result<DistanceMetric> {
    match s.to_ascii_uppercase().as_str() {
        "COSINE" => Ok(DistanceMetric::Cosine),
        "IP" => Ok(DistanceMetric::Dot),
        "L2" => Ok(DistanceMetric::Euclidean),
        other => Err(NexuraError::VectorStore(format!("milvus collection uses unsupported metric '{other}'"))),
    }
}

fn to_score(metric: DistanceMetric, raw: f64) -> f32 {
    match metric {
        DistanceMetric::Euclidean => (1.0 / (1.0 + raw.max(0.0).sqrt())) as f32,
        _ => raw as f32,
    }
}

/// `"a", "b"` JSON-quoted id list for `id in [..]` expressions.
fn id_list(ids: &[String]) -> String {
    Value::Array(ids.iter().map(|i| Value::String(i.clone())).collect()).to_string()
}

impl MilvusStore {
    /// Store using the shared reqwest transport.
    pub fn new(config: MilvusConfig) -> Self {
        Self::with_transport(config, ReqwestTransport::shared())
    }

    /// Store using `MILVUS_URL` / `MILVUS_TOKEN` / `MILVUS_DB_NAME`.
    pub fn from_env() -> Self {
        Self::new(MilvusConfig::from_env())
    }

    /// Store with an injected transport (tests use `MockTransport`).
    pub fn with_transport(config: MilvusConfig, transport: DynTransport) -> Self {
        Self { config, transport, cache: Mutex::new(HashMap::new()) }
    }

    /// The configuration in use.
    pub fn config(&self) -> &MilvusConfig {
        &self.config
    }

    fn secrets(&self) -> Vec<&str> {
        self.config.token.as_deref().into_iter().collect()
    }

    fn error(&self, status: u16, code: Option<i64>, message: &str) -> NexuraError {
        let provider = PROVIDER.to_string();
        let shown = format!("HTTP {status}{}: {}", code.map(|c| format!(" (code {c})")).unwrap_or_default(), safe_error_snippet(message, &self.secrets()));
        let lower = message.to_lowercase();
        if matches!(status, 401 | 403) || lower.contains("authenticat") || lower.contains("permission denied") || lower.contains("unauthorized") {
            NexuraError::ProviderAuth { provider, message: shown }
        } else if status == 404 || lower.contains("collection not found") || lower.contains("can't find collection") || lower.contains("not exist") {
            NexuraError::NotFound(shown)
        } else if status == 429 || lower.contains("rate limit") {
            NexuraError::ProviderRateLimited { provider, message: shown, retry_after: None, quota_exceeded: false }
        } else if (400..=499).contains(&status) {
            NexuraError::ProviderClient { provider, status, message: shown, code: code.map(|c| c.to_string()) }
        } else if status >= 500 {
            NexuraError::ProviderServer { provider, status, message: shown }
        } else {
            NexuraError::VectorStore(shown)
        }
    }

    /// POST an operation; returns the `data` member. HTTP errors and non-zero `code`s become typed errors.
    async fn call(&self, op: &str, collection: Option<&str>, extra: Value) -> Result<Value> {
        let mut body = json!({"dbName": self.config.db_name});
        if let Some(c) = collection {
            body["collectionName"] = json!(c);
        }
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                b.insert(k.clone(), v.clone());
            }
        }
        let mut req = HttpRequest::new(Method::Post, format!("{}/v2/vectordb/{op}", self.config.url))
            .timeout(self.config.timeout)
            .header("accept", "application/json");
        if let Some(t) = &self.config.token {
            req = req.bearer(t);
        }
        let resp = self.transport.send(req.json(&body)).await?;
        let status = resp.status;
        let text = resp.text().await?;
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let code = parsed.get("code").and_then(Value::as_i64);
        if !(200..300).contains(&status) || code.is_some_and(|c| c != 0) {
            let msg = parsed.get("message").and_then(Value::as_str).unwrap_or(text.as_str());
            return Err(self.error(status, code, msg));
        }
        if code.is_none() {
            return Err(NexuraError::ProviderResponse { provider: PROVIDER.into(), message: format!("response to {op} has no `code`") });
        }
        Ok(parsed.get("data").cloned().unwrap_or(Value::Null))
    }

    async fn has(&self, name: &str) -> Result<bool> {
        let d = self.call("collections/has", Some(name), json!({})).await?;
        d.get("has")
            .and_then(Value::as_bool)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "collections/has response has no data.has".into() })
    }

    async fn describe(&self, name: &str) -> Result<CollInfo> {
        let d = self.call("collections/describe", Some(name), json!({})).await?;
        let fields = d.get("fields").and_then(Value::as_array).cloned().unwrap_or_default();
        let vector = fields
            .iter()
            .find(|f| f.get("name").or_else(|| f.get("fieldName")).and_then(Value::as_str) == Some("vector"))
            .ok_or_else(|| NexuraError::VectorStore(format!("milvus collection '{name}' has no `vector` field (not created by nexura-milvus?)")))?;
        // params are `[{"key":"dim","value":"5"}]` in describe responses; accept an object form too
        let params = vector.get("params").or_else(|| vector.get("elementTypeParams"));
        let dim = match params {
            Some(Value::Array(a)) => a.iter().find(|p| p.get("key").and_then(Value::as_str) == Some("dim")).and_then(|p| p.get("value")).cloned(),
            Some(o @ Value::Object(_)) => o.get("dim").cloned(),
            _ => None,
        };
        let dims = match dim {
            Some(Value::String(s)) => s.parse::<usize>().ok(),
            Some(Value::Number(n)) => n.as_u64().map(|n| n as usize),
            _ => None,
        }
        .ok_or_else(|| NexuraError::VectorStore(format!("milvus collection '{name}': cannot read vector dimension")))?;
        let metric = d
            .get("indexes")
            .and_then(Value::as_array)
            .and_then(|a| a.iter().find(|i| i.get("fieldName").and_then(Value::as_str) == Some("vector")).or_else(|| a.first()))
            .and_then(|i| i.get("metricType"))
            .and_then(Value::as_str)
            .ok_or_else(|| NexuraError::VectorStore(format!("milvus collection '{name}' has no vector index with a metricType")))?;
        Ok(CollInfo { dims, metric: parse_metric(metric)? })
    }

    async fn info(&self, name: &str) -> Result<CollInfo> {
        if let Some(i) = self.cache.lock().get(name).copied() {
            return Ok(i);
        }
        if !self.has(name).await? {
            return Err(NexuraError::NotFound(format!("collection '{name}' does not exist")));
        }
        let i = self.describe(name).await?;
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

    fn check_ids<'a>(ids: impl IntoIterator<Item = &'a String>) -> Result<()> {
        for id in ids {
            if id.chars().count() > MAX_ID_LEN {
                return Err(NexuraError::validation(format!("Milvus ids are limited to {MAX_ID_LEN} characters")));
            }
        }
        Ok(())
    }

    fn entity(r: &VectorRecord) -> Value {
        json!({"id": r.id, "vector": r.vector, "text": r.text.clone().unwrap_or_default(), "metadata": r.metadata})
    }

    fn record(e: &Value) -> Result<VectorRecord> {
        let id = e
            .get("id")
            .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "entity without id".into() })?;
        let vector = match e.get("vector") {
            Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect(),
            _ => Vec::new(),
        };
        Ok(VectorRecord {
            id,
            vector,
            text: e.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string),
            metadata: e.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default(),
        })
    }
}

#[async_trait]
impl VectorStore for MilvusStore {
    fn backend(&self) -> &'static str {
        "milvus"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        if config.name.is_empty() {
            return Err(NexuraError::validation("collection name must not be empty"));
        }
        if !(2..=32768).contains(&config.dimensions) {
            return Err(NexuraError::validation("Milvus supports 2 to 32768 vector dimensions"));
        }
        if self.has(&config.name).await? {
            let existing = self.describe(&config.name).await?;
            Self::verify(config, existing)?;
            self.cache.lock().insert(config.name.clone(), existing);
            return Ok(());
        }
        let body = json!({
            "schema": {
                "autoId": false,
                "enableDynamicField": false,
                "fields": [
                    {"fieldName": "id", "dataType": "VarChar", "isPrimary": true, "elementTypeParams": {"max_length": MAX_ID_LEN.to_string()}},
                    {"fieldName": "vector", "dataType": "FloatVector", "elementTypeParams": {"dim": config.dimensions.to_string()}},
                    {"fieldName": "text", "dataType": "VarChar", "elementTypeParams": {"max_length": "65535"}},
                    {"fieldName": "metadata", "dataType": "JSON"}
                ]
            },
            "indexParams": [{"fieldName": "vector", "indexName": "vector_idx", "metricType": metric_name(config.metric), "params": {"index_type": "AUTOINDEX"}}],
            "params": {"consistencyLevel": "Strong"}
        });
        self.call("collections/create", Some(&config.name), body).await?;
        self.cache.lock().insert(config.name.clone(), CollInfo { dims: config.dimensions, metric: config.metric });
        Ok(())
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        self.cache.lock().remove(name);
        if !self.has(name).await? {
            return Ok(());
        }
        self.call("collections/drop", Some(name), json!({})).await?;
        Ok(())
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        let e = self.has(name).await?;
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
        Self::check_ids(records.iter().map(|r| &r.id))?;
        for chunk in records.chunks(self.config.batch_size) {
            let data: Vec<Value> = chunk.iter().map(Self::entity).collect();
            self.call("entities/upsert", Some(collection), json!({"data": data})).await?;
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
        let mut fields = vec!["id", "text", "metadata"];
        if query.include_vectors {
            fields.push("vector");
        }
        let mut body = json!({
            "data": [query.vector],
            "annsField": "vector",
            "limit": query.top_k.min(MAX_LIMIT),
            "outputFields": fields,
            "consistencyLevel": "Strong",
        });
        if let Some(f) = &query.filter {
            body["filter"] = json!(to_milvus_filter(f)?);
        }
        let data = self.call("entities/search", Some(collection), body).await?;
        let hits = data
            .as_array()
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "search response data is not an array".into() })?;
        let mut out = Vec::with_capacity(hits.len());
        for h in hits {
            let raw = h
                .get("distance")
                .and_then(Value::as_f64)
                .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "hit without distance".into() })?;
            let score = to_score(info.metric, raw);
            if query.min_score.is_some_and(|m| score < m) {
                continue;
            }
            out.push(VectorSearchResult { record: Self::record(h)?, score });
        }
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        Ok(out)
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let body = json!({"id": ids, "outputFields": ["id", "text", "metadata", "vector"]});
        let data = self.call("entities/get", Some(collection), body).await?;
        let items = data
            .as_array()
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "get response data is not an array".into() })?;
        let mut by_id: HashMap<String, VectorRecord> = HashMap::new();
        for e in items {
            let r = Self::record(e)?;
            by_id.insert(r.id.clone(), r);
        }
        Ok(ids.iter().filter_map(|i| by_id.get(i).cloned()).collect())
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        // Milvus does not report how many entities matched; every requested id is acknowledged.
        self.call("entities/delete", Some(collection), json!({"filter": format!("id in {}", id_list(ids))})).await?;
        Ok(ids.len())
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        let expr = match filter {
            Some(f) => to_milvus_filter(f)?,
            None => String::new(),
        };
        let body = json!({"filter": expr, "outputFields": ["count(*)"], "consistencyLevel": "Strong"});
        let data = self.call("entities/query", Some(collection), body).await?;
        data.pointer("/0/count(*)")
            .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
            .map(|n| n as usize)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "count response has no count(*)".into() })
    }
}

/// Convenience: box a store as `Arc<dyn VectorStore>`.
impl From<MilvusStore> for Arc<dyn VectorStore> {
    fn from(s: MilvusStore) -> Self {
        Arc::new(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexura_core::http::{MockResponse, MockTransport};
    use serde_json::Map;

    fn store(token: Option<&str>) -> (MilvusStore, MockTransport) {
        let mock = MockTransport::new();
        let mut cfg = MilvusConfig::new("http://m:19530/");
        if let Some(t) = token {
            cfg = cfg.with_token(t);
        }
        (MilvusStore::with_transport(cfg, mock.clone().arc()), mock)
    }

    fn okd(data: Value) -> MockResponse {
        MockResponse::json(200, json!({"code": 0, "data": data}))
    }

    fn has(b: bool) -> MockResponse {
        okd(json!({"has": b}))
    }

    fn described(dim: &str, metric: &str) -> MockResponse {
        okd(json!({"collectionName": "c", "fields": [
            {"name": "id", "type": "VarChar", "primaryKey": true},
            {"name": "vector", "type": "FloatVector", "params": [{"key": "dim", "value": dim}]}],
            "indexes": [{"fieldName": "vector", "indexName": "vector_idx", "metricType": metric}]}))
    }

    #[test]
    fn score_conversions_match_reference_metrics() {
        let (q, v) = ([1.0f32, 0.1], [0.8f32, 0.6]);
        assert!((to_score(DistanceMetric::Cosine, DistanceMetric::Cosine.score(&q, &v) as f64) - DistanceMetric::Cosine.score(&q, &v)).abs() < 1e-6);
        let d2: f64 = q.iter().zip(&v).map(|(a, b)| ((a - b) * (a - b)) as f64).sum();
        assert!((to_score(DistanceMetric::Euclidean, d2) - DistanceMetric::Euclidean.score(&q, &v)).abs() < 1e-5);
        assert_eq!(to_score(DistanceMetric::Euclidean, 0.0), 1.0);
        assert_eq!(to_score(DistanceMetric::Dot, 7.5), 7.5);
    }

    #[tokio::test]
    async fn ensure_collection_creates_when_missing() {
        let (s, m) = store(Some("root:Milvus"));
        m.push(has(false));
        m.push(okd(json!({})));
        s.ensure_collection(&CollectionConfig { name: "c".into(), dimensions: 4, metric: DistanceMetric::Euclidean }).await.unwrap();
        let reqs = m.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].url, "http://m:19530/v2/vectordb/collections/has");
        assert_eq!(reqs[0].json_body().unwrap(), json!({"dbName": "default", "collectionName": "c"}));
        assert_eq!(reqs[1].url, "http://m:19530/v2/vectordb/collections/create");
        let b = reqs[1].json_body().unwrap();
        assert_eq!(b["collectionName"], "c");
        assert_eq!(b["schema"]["fields"][1], json!({"fieldName": "vector", "dataType": "FloatVector", "elementTypeParams": {"dim": "4"}}));
        assert_eq!(b["schema"]["fields"][0]["isPrimary"], true);
        assert_eq!(b["indexParams"][0]["metricType"], "L2");
        assert_eq!(b["params"]["consistencyLevel"], "Strong");
        for r in &reqs {
            assert_eq!(r.header_value("authorization"), Some("Bearer root:Milvus"));
        }
    }

    #[tokio::test]
    async fn ensure_collection_existing_checks_config() {
        let (s, m) = store(None);
        m.push(has(true));
        m.push(described("3", "COSINE"));
        s.ensure_collection(&CollectionConfig::new("c", 3)).await.unwrap();
        assert_eq!(m.requests().len(), 2);
        assert!(m.requests()[0].header_value("authorization").is_none());
        m.push(has(true));
        m.push(described("3", "COSINE"));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("c", 5)).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 3, actual: 5 }));
        m.push(has(true));
        m.push(described("3", "IP"));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("c", 3)).await.unwrap_err(), NexuraError::Conflict(_)));
        for bad in [CollectionConfig::new("", 3), CollectionConfig::new("c", 1), CollectionConfig::new("c", 40000)] {
            assert!(matches!(s.ensure_collection(&bad).await.unwrap_err(), NexuraError::Validation(_)));
        }
    }

    #[tokio::test]
    async fn collection_lifecycle_calls() {
        let (s, m) = store(None);
        m.push(has(true));
        assert!(s.collection_exists("c").await.unwrap());
        m.push(has(false));
        assert!(!s.collection_exists("c").await.unwrap());
        m.push(has(true));
        m.push(okd(json!({})));
        s.delete_collection("c").await.unwrap();
        assert_eq!(m.last_request().unwrap().url, "http://m:19530/v2/vectordb/collections/drop");
        m.push(has(false));
        let n = m.requests().len();
        s.delete_collection("c").await.unwrap(); // idempotent: no drop call
        assert_eq!(m.requests().len(), n + 1);
    }

    #[tokio::test]
    async fn upsert_batches_and_checks_locally() {
        let (s, m) = store(None);
        let s = MilvusStore::with_transport(s.config.clone().with_batch_size(2).with_db_name("db1"), m.clone().arc());
        m.push(has(true));
        m.push(described("2", "COSINE"));
        m.push(okd(json!({"upsertCount": 2})));
        m.push(okd(json!({"upsertCount": 1})));
        let mut meta = Map::new();
        meta.insert("lang".into(), json!("en"));
        let recs = vec![
            VectorRecord::new("doc/1", vec![1.0, 0.0]).with_text("hello").with_metadata(meta),
            VectorRecord::new("a", vec![0.0, 1.0]),
            VectorRecord::new("a2", vec![0.5, 0.5]),
        ];
        assert_eq!(s.upsert("c", recs).await.unwrap(), 3);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[2].url, "http://m:19530/v2/vectordb/entities/upsert");
        assert_eq!(
            reqs[2].json_body().unwrap(),
            json!({"dbName": "db1", "collectionName": "c", "data": [
                {"id": "doc/1", "vector": [1.0, 0.0], "text": "hello", "metadata": {"lang": "en"}},
                {"id": "a", "vector": [0.0, 1.0], "text": "", "metadata": {}}]})
        );
        let n = m.requests().len();
        assert!(matches!(s.upsert("c", vec![VectorRecord::new("x", vec![1.0])]).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 2, actual: 1 }));
        assert!(matches!(s.upsert("c", vec![VectorRecord::new("x".repeat(513), vec![1.0, 1.0])]).await.unwrap_err(), NexuraError::Validation(_)));
        assert_eq!(s.upsert("c", vec![]).await.unwrap(), 0);
        assert_eq!(m.requests().len(), n);
    }

    fn hit(id: &str, d: f64, v: Option<Vec<f32>>) -> Value {
        let mut h = json!({"id": id, "distance": d, "text": format!("t-{id}"), "metadata": {"k": 1}});
        if let Some(v) = v {
            h["vector"] = json!(v);
        }
        h
    }

    #[tokio::test]
    async fn search_request_and_scores() {
        let (s, m) = store(None);
        m.push(has(true));
        m.push(described("2", "COSINE"));
        m.push(okd(json!([hit("a", 0.9, None), hit("b", 0.4, None), hit("c", 0.1, None)])));
        let mut q = VectorSearchQuery::new(vec![1.0, 0.0], 100_000).with_filter(Filter::eq("lang", "en"));
        q.min_score = Some(0.2);
        let r = s.search("c", &q).await.unwrap();
        assert_eq!(r.iter().map(|x| x.record.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(r[0].record.text.as_deref(), Some("t-a"));
        assert!((r[0].score - 0.9).abs() < 1e-6);
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "http://m:19530/v2/vectordb/entities/search");
        assert_eq!(
            req.json_body().unwrap(),
            json!({"dbName": "default", "collectionName": "c", "data": [[1.0, 0.0]], "annsField": "vector", "limit": 16383,
                   "outputFields": ["id", "text", "metadata"], "consistencyLevel": "Strong",
                   "filter": "metadata[\"lang\"] == \"en\""})
        );
    }

    #[tokio::test]
    async fn l2_distance_conversion_vectors_and_guards() {
        let (s, m) = store(None);
        m.push(has(true));
        m.push(described("2", "L2"));
        m.push(okd(json!([hit("n", 0.0, Some(vec![0.0, 0.0])), hit("f", 4.0, None)])));
        let mut q = VectorSearchQuery::new(vec![0.0, 0.0], 3);
        q.include_vectors = true;
        let r = s.search("c", &q).await.unwrap();
        assert!((r[0].score - 1.0).abs() < 1e-6);
        assert!((r[1].score - 1.0 / 3.0).abs() < 1e-6); // squared distance 4 -> d = 2
        assert_eq!(r[0].record.vector, vec![0.0, 0.0]);
        assert_eq!(m.last_request().unwrap().json_body().unwrap()["outputFields"], json!(["id", "text", "metadata", "vector"]));
        let n = m.requests().len();
        assert!(matches!(s.search("c", &VectorSearchQuery::new(vec![1.0], 1)).await.unwrap_err(), NexuraError::DimensionMismatch { .. }));
        assert!(s.search("c", &VectorSearchQuery::new(vec![1.0, 1.0], 0)).await.unwrap().is_empty());
        assert_eq!(m.requests().len(), n);
    }

    #[tokio::test]
    async fn get_delete_count_requests() {
        let (s, m) = store(None);
        m.push(okd(json!([
            {"id": "b", "text": "", "metadata": {}, "vector": [1.0, 2.0]},
            {"id": "a", "text": "x", "metadata": {"i": 1}, "vector": [3.0, 4.0]}])));
        let got = s.get("c", &["a".into(), "zz".into(), "b".into()]).await.unwrap();
        assert_eq!(got.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(got[0].text.as_deref(), Some("x"));
        assert_eq!(got[1].text, None);
        let r = m.last_request().unwrap();
        assert_eq!(r.url, "http://m:19530/v2/vectordb/entities/get");
        assert_eq!(r.json_body().unwrap()["id"], json!(["a", "zz", "b"]));

        m.push(okd(json!({})));
        assert_eq!(s.delete("c", &["a".into(), "b\"q".into()]).await.unwrap(), 2);
        let r = m.last_request().unwrap();
        assert_eq!(r.url, "http://m:19530/v2/vectordb/entities/delete");
        assert_eq!(r.json_body().unwrap()["filter"], r#"id in ["a","b\"q"]"#);

        m.push(okd(json!([{"count(*)": 7}])));
        assert_eq!(s.count("c", None).await.unwrap(), 7);
        let r = m.last_request().unwrap();
        assert_eq!(r.url, "http://m:19530/v2/vectordb/entities/query");
        assert_eq!(r.json_body().unwrap()["filter"], "");
        assert_eq!(r.json_body().unwrap()["outputFields"], json!(["count(*)"]));
        m.push(okd(json!([{"count(*)": 2}])));
        s.count("c", Some(&Filter::Gt { field: "n".into(), value: 1.0 })).await.unwrap();
        assert_eq!(m.last_request().unwrap().json_body().unwrap()["filter"], "metadata[\"n\"] > 1.0");
        let n = m.requests().len();
        assert!(s.get("c", &[]).await.unwrap().is_empty());
        assert_eq!(s.delete("c", &[]).await.unwrap(), 0);
        assert_eq!(m.requests().len(), n);
    }

    #[tokio::test]
    async fn errors_are_typed_even_inside_http_200_and_never_leak_the_token() {
        let (s, m) = store(Some("root:secret"));
        m.push(MockResponse::json(200, json!({"code": 1800, "message": "user hasn't authenticated root:secret"})));
        let e = s.count("c", None).await.unwrap_err();
        assert!(matches!(e, NexuraError::ProviderAuth { .. }), "{e:?}");
        assert!(!e.to_string().contains("root:secret"), "{e}");
        m.push(MockResponse::json(200, json!({"code": 100, "message": "collection not found[collection=c]"})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::NotFound(_)));
        m.push(MockResponse::json(200, json!({"code": 1100, "message": "invalid parameter"})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::VectorStore(_)));
        m.push(MockResponse::text(401, "nope"));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::ProviderAuth { .. }));
        m.push(MockResponse::text(429, "slow"));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::ProviderRateLimited { .. }));
        m.push(MockResponse::text(502, "bad gateway"));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::ProviderServer { status: 502, .. }));
        m.push(MockResponse::json(200, json!({"data": []})));
        assert!(matches!(s.count("c", None).await.unwrap_err(), NexuraError::ProviderResponse { .. }));
    }

    /// Needs a live Milvus/Zilliz: `MILVUS_URL` (+ optional `MILVUS_TOKEN`, `MILVUS_DB_NAME`).
    /// Run with `cargo test -p nexura-milvus -- --ignored`.
    #[tokio::test]
    #[ignore = "requires a live Milvus server"]
    async fn live_conformance() {
        if std::env::var("MILVUS_URL").map(|v| v.trim().is_empty()).unwrap_or(true) {
            eprintln!("MILVUS_URL not set; skipping");
            return;
        }
        nexura_vectorstores::conformance::run_conformance(Arc::new(MilvusStore::from_env())).await.unwrap();
    }
}
