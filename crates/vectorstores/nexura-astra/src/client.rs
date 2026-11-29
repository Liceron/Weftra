//! The Astra DB Data API client.
//!
//! Commands (all `POST`, JSON body whose single top-level key is the command; see
//! <https://docs.datastax.com/en/astra-db-serverless/api-reference/overview.html>):
//!
//! * keyspace level `POST {endpoint}/api/json/v1/{keyspace}`: `createCollection`
//!   (`options.vector.{dimension, metric}`; metric `cosine|dot_product|euclidean`, see
//!   <https://docs.datastax.com/en/astra-db-serverless/api-reference/collection-methods/create-collection.html>),
//!   `findCollections` (`options.explain`), `deleteCollection`.
//! * collection level `POST {endpoint}/api/json/v1/{keyspace}/{collection}`: `findOneAndReplace`
//!   (`options.upsert`, used because `insertMany` rejects existing ids), `find` with
//!   `sort.$vector` and `options.includeSimilarity` (one page of at most 1000 hits, see
//!   <https://docs.datastax.com/en/astra-db-serverless/api-reference/document-methods/find-many.html>),
//!   `deleteMany`, `countDocuments`. Filters: [`crate::to_astra_filter`].
//!
//! Auth is the `Token` header. The Data API reports most failures as HTTP 200 with a top-level
//! `errors` array (`errorCode`, `message`), so every response body is checked for it.
//!
//! Document layout: `{"_id": <record id>, "$vector": [..], "text": .., "metadata": {..}}`.
//! Ids are stored unchanged (any string is a valid `_id`). `null` metadata values are dropped
//! when writing because `$exists` is true for nulls.
//!
//! Scores: with `includeSimilarity` the Data API returns `$similarity` in `[0, 1]`:
//! cosine `(1 + cos) / 2`, dot_product `(1 + dot) / 2` (documented for unit-length vectors) and
//! euclidean `1 / (1 + d^2)`. These are inverted to the "higher is better" convention of
//! [`DistanceMetric::score`]: cosine/dot `2s - 1`, euclidean `1 / (1 + sqrt(1/s - 1))`.
//! Request/response shapes for `findOneAndReplace`, `deleteMany` and `countDocuments` come from
//! recall of the Data API reference (their doc pages were not retrievable); see the README.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use nexura_core::http::{safe_error_snippet, DynTransport, HttpRequest, Method, ReqwestTransport};
use nexura_core::vectorstore::validate_records;
use nexura_core::{
    CollectionConfig, DistanceMetric, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use parking_lot::Mutex;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};

use crate::config::AstraConfig;
use crate::filter::to_astra_filter;

const PROVIDER: &str = "astra";
const PATH_ENCODE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
/// Max `_id`s per `$in` (Data API limit on `$in` is 100 values).
const ID_CHUNK: usize = 100;
/// Vector `find` returns a single page of at most this many documents.
const MAX_VECTOR_LIMIT: usize = 1000;

#[derive(Debug, Clone, Copy)]
struct CollInfo {
    dims: usize,
    metric: DistanceMetric,
}

/// A [`VectorStore`] backed by the Astra DB Data API.
pub struct AstraStore {
    config: AstraConfig,
    transport: DynTransport,
    cache: Mutex<HashMap<String, CollInfo>>,
}

impl std::fmt::Debug for AstraStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AstraStore").field("config", &self.config).finish()
    }
}

fn metric_name(m: DistanceMetric) -> &'static str {
    match m {
        DistanceMetric::Cosine => "cosine",
        DistanceMetric::Dot => "dot_product",
        DistanceMetric::Euclidean => "euclidean",
    }
}

fn parse_metric(s: &str) -> Result<DistanceMetric> {
    match s {
        "cosine" => Ok(DistanceMetric::Cosine),
        "dot_product" => Ok(DistanceMetric::Dot),
        "euclidean" => Ok(DistanceMetric::Euclidean),
        other => Err(NexuraError::VectorStore(format!("astra collection uses unsupported metric '{other}'"))),
    }
}

/// Convert the Data API `$similarity` (0..1) back to the portable "higher is better" score.
fn to_score(metric: DistanceMetric, sim: f64) -> f32 {
    match metric {
        DistanceMetric::Cosine | DistanceMetric::Dot => (2.0 * sim - 1.0) as f32,
        DistanceMetric::Euclidean => {
            let d = if sim <= 0.0 { f64::INFINITY } else { (1.0 / sim - 1.0).max(0.0).sqrt() };
            (1.0 / (1.0 + d)) as f32
        }
    }
}

fn strip_nulls(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().filter(|(_, x)| !x.is_null()).map(|(k, x)| (k.clone(), strip_nulls(x))).collect()),
        other => other.clone(),
    }
}

fn valid_collection_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 48 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(NexuraError::validation(format!(
            "Astra collection names must be 1-48 characters of letters, digits and underscores, got '{name}'"
        )));
    }
    Ok(())
}

impl AstraStore {
    /// Store using the shared reqwest transport.
    pub fn new(config: AstraConfig) -> Self {
        Self::with_transport(config, ReqwestTransport::shared())
    }

    /// Store using `ASTRA_DB_API_ENDPOINT` / `ASTRA_DB_APPLICATION_TOKEN` / `ASTRA_DB_KEYSPACE`;
    /// `None` when the endpoint variable is unset.
    pub fn from_env() -> Option<Self> {
        AstraConfig::from_env().map(Self::new)
    }

    /// Store with an injected transport (tests use `MockTransport`).
    pub fn with_transport(config: AstraConfig, transport: DynTransport) -> Self {
        Self { config, transport, cache: Mutex::new(HashMap::new()) }
    }

    /// The configuration in use.
    pub fn config(&self) -> &AstraConfig {
        &self.config
    }

    fn secrets(&self) -> Vec<&str> {
        self.config.token.as_deref().into_iter().collect()
    }

    fn url(&self, collection: Option<&str>) -> String {
        let ks = utf8_percent_encode(&self.config.keyspace, PATH_ENCODE);
        match collection {
            Some(c) => format!("{}/api/json/v1/{ks}/{}", self.config.endpoint, utf8_percent_encode(c, PATH_ENCODE)),
            None => format!("{}/api/json/v1/{ks}", self.config.endpoint),
        }
    }

    fn error(&self, status: u16, code: Option<&str>, raw: &str) -> NexuraError {
        let provider = PROVIDER.to_string();
        let message = format!("HTTP {status}{}: {}", code.map(|c| format!(" ({c})")).unwrap_or_default(), safe_error_snippet(raw, &self.secrets()));
        match (status, code) {
            (401 | 403, _) | (_, Some("UNAUTHENTICATED_REQUEST" | "UNAUTHORIZED_ACCESS")) => NexuraError::ProviderAuth { provider, message },
            (404, _) | (_, Some("COLLECTION_NOT_EXIST")) => NexuraError::NotFound(message),
            (_, Some("EXISTING_COLLECTION_DIFFERENT_SETTINGS")) => NexuraError::Conflict(message),
            (429, _) => NexuraError::ProviderRateLimited { provider, message, retry_after: None, quota_exceeded: false },
            (400..=499, _) => NexuraError::ProviderClient { provider, status, message, code: code.map(str::to_string) },
            (200..=299, Some(_)) => NexuraError::VectorStore(message),
            (200..=299, None) => NexuraError::ProviderResponse { provider, message },
            _ => NexuraError::ProviderServer { provider, status, message },
        }
    }

    /// Send a command; HTTP errors and 200-with-`errors` bodies both become typed errors.
    async fn command(&self, collection: Option<&str>, body: Value) -> Result<Value> {
        let mut req = HttpRequest::new(Method::Post, self.url(collection)).timeout(self.config.timeout).header("accept", "application/json");
        if let Some(t) = &self.config.token {
            req = req.header("Token", t.clone());
        }
        let resp = self.transport.send(req.json(&body)).await?;
        let status = resp.status;
        let text = resp.text().await?;
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if let Some(first) = parsed.get("errors").and_then(Value::as_array).and_then(|a| a.first()) {
            let code = first.get("errorCode").and_then(Value::as_str);
            let msg = first.get("message").and_then(Value::as_str).unwrap_or("");
            return Err(self.error(status, code, msg));
        }
        if !(200..300).contains(&status) {
            return Err(self.error(status, None, &text));
        }
        Ok(parsed)
    }

    async fn find_collection(&self, name: &str) -> Result<Option<CollInfo>> {
        let resp = self.command(None, json!({"findCollections": {"options": {"explain": true}}})).await?;
        let cols = resp
            .pointer("/status/collections")
            .and_then(Value::as_array)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "findCollections has no status.collections".into() })?;
        for c in cols {
            // `explain: true` returns objects; tolerate plain names from older servers
            let (n, vector) = match c {
                Value::String(s) => (s.as_str(), None),
                _ => (c.get("name").and_then(Value::as_str).unwrap_or(""), c.pointer("/options/vector")),
            };
            if n != name {
                continue;
            }
            let Some(v) = vector else {
                return Err(NexuraError::VectorStore(format!("astra collection '{name}' has no vector options")));
            };
            let dims = v.get("dimension").and_then(Value::as_u64).ok_or_else(|| NexuraError::VectorStore(format!("astra collection '{name}' is not vector-enabled")))?;
            let metric = parse_metric(v.get("metric").and_then(Value::as_str).unwrap_or("cosine"))?;
            return Ok(Some(CollInfo { dims: dims as usize, metric }));
        }
        Ok(None)
    }

    async fn info(&self, name: &str) -> Result<CollInfo> {
        valid_collection_name(name)?;
        if let Some(i) = self.cache.lock().get(name).copied() {
            return Ok(i);
        }
        let i = self.find_collection(name).await?.ok_or_else(|| NexuraError::NotFound(format!("collection '{name}' does not exist")))?;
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

    fn document(r: &VectorRecord) -> Value {
        let mut d = Map::new();
        d.insert("_id".into(), json!(r.id));
        d.insert("$vector".into(), json!(r.vector));
        if let Some(t) = &r.text {
            d.insert("text".into(), json!(t));
        }
        d.insert("metadata".into(), strip_nulls(&Value::Object(r.metadata.clone())));
        Value::Object(d)
    }

    fn record(doc: &Value) -> Result<VectorRecord> {
        let id = match doc.get("_id") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => return Err(NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "document without _id".into() }),
        };
        let vector = match doc.get("$vector") {
            Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect(),
            _ => Vec::new(),
        };
        Ok(VectorRecord {
            id,
            vector,
            text: doc.get("text").and_then(Value::as_str).map(str::to_string),
            metadata: doc.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default(),
        })
    }

    fn filter_obj(filter: Option<&Filter>) -> Result<Value> {
        Ok(match filter {
            Some(f) => to_astra_filter(f)?.unwrap_or_else(|| json!({})),
            None => json!({}),
        })
    }
}

#[async_trait]
impl VectorStore for AstraStore {
    fn backend(&self) -> &'static str {
        "astra"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        valid_collection_name(&config.name)?;
        if config.dimensions == 0 {
            return Err(NexuraError::validation("collection dimensions must be > 0"));
        }
        let info = match self.find_collection(&config.name).await? {
            Some(existing) => {
                Self::verify(config, existing)?;
                existing
            }
            None => {
                let body = json!({"createCollection": {"name": config.name,
                    "options": {"vector": {"dimension": config.dimensions, "metric": metric_name(config.metric)}}}});
                self.command(None, body).await?;
                CollInfo { dims: config.dimensions, metric: config.metric }
            }
        };
        self.cache.lock().insert(config.name.clone(), info);
        Ok(())
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        valid_collection_name(name)?;
        self.cache.lock().remove(name);
        self.command(None, json!({"deleteCollection": {"name": name}})).await?;
        Ok(())
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        valid_collection_name(name)?;
        let found = self.find_collection(name).await?.is_some();
        if !found {
            self.cache.lock().remove(name);
        }
        Ok(found)
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let info = self.info(collection).await?;
        validate_records(&records, Some(info.dims))?;
        let n = records.len();
        let bodies: Vec<Value> = records
            .iter()
            .map(|r| {
                json!({"findOneAndReplace": {
                    "filter": {"_id": r.id},
                    "replacement": Self::document(r),
                    "options": {"upsert": true}}})
            })
            .collect();
        let results: Vec<Result<Value>> = stream::iter(bodies.into_iter().map(|b| self.command(Some(collection), b)))
        .buffered(self.config.concurrency)
        .collect()
        .await;
        for r in results {
            r?;
        }
        Ok(n)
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
        let mut find = json!({
            "sort": {"$vector": query.vector},
            "projection": {"text": 1, "metadata": 1, "$vector": query.include_vectors as u8},
            "options": {"limit": query.top_k.min(MAX_VECTOR_LIMIT), "includeSimilarity": true},
        });
        if !query.include_vectors {
            find["projection"].as_object_mut().expect("object").remove("$vector");
        }
        let f = Self::filter_obj(query.filter.as_ref())?;
        if f.as_object().is_some_and(|o| !o.is_empty()) {
            find["filter"] = f;
        }
        let resp = self.command(Some(collection), json!({"find": find})).await?;
        let docs = resp
            .pointer("/data/documents")
            .and_then(Value::as_array)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "find response has no data.documents".into() })?;
        let mut out = Vec::with_capacity(docs.len());
        for d in docs {
            let sim = d
                .get("$similarity")
                .and_then(Value::as_f64)
                .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "document without $similarity".into() })?;
            let score = to_score(info.metric, sim);
            if query.min_score.is_some_and(|m| score < m) {
                continue;
            }
            out.push(VectorSearchResult { record: Self::record(d)?, score });
        }
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        Ok(out)
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        valid_collection_name(collection)?;
        let mut by_id: HashMap<String, VectorRecord> = HashMap::new();
        for chunk in ids.chunks(ID_CHUNK) {
            let mut page_state: Option<String> = None;
            loop {
                let mut find = json!({
                    "filter": {"_id": {"$in": chunk}},
                    "projection": {"text": 1, "metadata": 1, "$vector": 1},
                });
                if let Some(p) = &page_state {
                    find["options"] = json!({"pageState": p});
                }
                let resp = self.command(Some(collection), json!({"find": find})).await?;
                let docs = resp
                    .pointer("/data/documents")
                    .and_then(Value::as_array)
                    .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "find response has no data.documents".into() })?;
                for d in docs {
                    let r = Self::record(d)?;
                    by_id.insert(r.id.clone(), r);
                }
                page_state = resp.pointer("/data/nextPageState").and_then(Value::as_str).map(str::to_string);
                if page_state.is_none() {
                    break;
                }
            }
        }
        Ok(ids.iter().filter_map(|i| by_id.get(i).cloned()).collect())
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        valid_collection_name(collection)?;
        let mut deleted = 0usize;
        for chunk in ids.chunks(ID_CHUNK) {
            // deleteMany removes a bounded number of documents per call and sets `moreData`
            loop {
                let resp = self.command(Some(collection), json!({"deleteMany": {"filter": {"_id": {"$in": chunk}}}})).await?;
                deleted += resp.pointer("/status/deletedCount").and_then(Value::as_u64).unwrap_or(0) as usize;
                if !resp.pointer("/status/moreData").and_then(Value::as_bool).unwrap_or(false) {
                    break;
                }
            }
        }
        Ok(deleted)
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        valid_collection_name(collection)?;
        let mut cmd = json!({"countDocuments": {}});
        let f = Self::filter_obj(filter)?;
        if f.as_object().is_some_and(|o| !o.is_empty()) {
            cmd["countDocuments"]["filter"] = f;
        }
        let resp = self.command(Some(collection), cmd).await?;
        if resp.pointer("/status/moreData").and_then(Value::as_bool).unwrap_or(false) {
            return Err(NexuraError::VectorStore(
                "astra countDocuments hit the Data API count limit (moreData=true); an exact count is not available".into(),
            ));
        }
        resp.pointer("/status/count")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "countDocuments response has no status.count".into() })
    }
}

/// Convenience: box a store as `Arc<dyn VectorStore>`.
impl From<AstraStore> for Arc<dyn VectorStore> {
    fn from(s: AstraStore) -> Self {
        Arc::new(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexura_core::http::{MockResponse, MockTransport};

    const KS: &str = "http://astra.test/api/json/v1/default_keyspace";

    fn store() -> (AstraStore, MockTransport) {
        let mock = MockTransport::new();
        let cfg = AstraConfig::new("http://astra.test/").with_token("AstraCS:secret").with_concurrency(1);
        (AstraStore::with_transport(cfg, mock.clone().arc()), mock)
    }

    fn collections(dims: usize, metric: &str) -> MockResponse {
        MockResponse::json(200, json!({"status": {"collections": [{"name": "docs", "options": {"vector": {"dimension": dims, "metric": metric}}}]}}))
    }

    fn ok() -> MockResponse {
        MockResponse::json(200, json!({"status": {"ok": 1}}))
    }

    #[test]
    fn score_conversions_match_reference_metrics() {
        // inverts the documented $similarity formulas; compare with DistanceMetric::score
        let (q, v) = ([1.0f32, 0.1], [0.8f32, 0.6]);
        let cos = DistanceMetric::Cosine.score(&q, &v);
        assert!((to_score(DistanceMetric::Cosine, ((1.0 + cos) / 2.0) as f64) - cos).abs() < 1e-5);
        let dot = DistanceMetric::Dot.score(&q, &v);
        assert!((to_score(DistanceMetric::Dot, ((1.0 + dot) / 2.0) as f64) - dot).abs() < 1e-5);
        let d2: f32 = q.iter().zip(&v).map(|(a, b)| (a - b) * (a - b)).sum();
        let sim = 1.0 / (1.0 + d2 as f64);
        assert!((to_score(DistanceMetric::Euclidean, sim) - DistanceMetric::Euclidean.score(&q, &v)).abs() < 1e-5);
        assert_eq!(to_score(DistanceMetric::Euclidean, 1.0), 1.0);
        assert_eq!(to_score(DistanceMetric::Euclidean, 0.0), 0.0);
    }

    #[tokio::test]
    async fn ensure_collection_creates_when_missing() {
        let (s, m) = store();
        m.push(MockResponse::json(200, json!({"status": {"collections": []}})));
        m.push(ok());
        s.ensure_collection(&CollectionConfig { name: "docs".into(), dimensions: 4, metric: DistanceMetric::Euclidean }).await.unwrap();
        let reqs = m.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].url, KS);
        assert_eq!(reqs[0].json_body().unwrap(), json!({"findCollections": {"options": {"explain": true}}}));
        assert_eq!(
            reqs[1].json_body().unwrap(),
            json!({"createCollection": {"name": "docs", "options": {"vector": {"dimension": 4, "metric": "euclidean"}}}})
        );
        assert_eq!(reqs[1].method, Method::Post);
        for r in &reqs {
            assert_eq!(r.header_value("token"), Some("AstraCS:secret"));
            assert_eq!(r.header_value("content-type"), Some("application/json"));
        }
    }

    #[tokio::test]
    async fn ensure_collection_existing_is_idempotent_and_checks_config() {
        let (s, m) = store();
        m.push(collections(3, "cosine"));
        s.ensure_collection(&CollectionConfig::new("docs", 3)).await.unwrap();
        assert_eq!(m.requests().len(), 1);
        m.push(collections(3, "cosine"));
        let e = s.ensure_collection(&CollectionConfig::new("docs", 5)).await.unwrap_err();
        assert!(matches!(e, NexuraError::DimensionMismatch { expected: 3, actual: 5 }), "{e:?}");
        m.push(collections(3, "dot_product"));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("docs", 3)).await.unwrap_err(), NexuraError::Conflict(_)));
        for bad in ["", "has space", "dash-ed"] {
            assert!(matches!(s.ensure_collection(&CollectionConfig::new(bad, 3)).await.unwrap_err(), NexuraError::Validation(_)));
        }
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("docs", 0)).await.unwrap_err(), NexuraError::Validation(_)));
    }

    #[tokio::test]
    async fn collection_lifecycle_calls() {
        let (s, m) = store();
        m.push(collections(2, "cosine"));
        assert!(s.collection_exists("docs").await.unwrap());
        m.push(MockResponse::json(200, json!({"status": {"collections": []}})));
        assert!(!s.collection_exists("docs").await.unwrap());
        m.push(ok());
        s.delete_collection("docs").await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!(r.url, KS);
        assert_eq!(r.json_body().unwrap(), json!({"deleteCollection": {"name": "docs"}}));
    }

    #[tokio::test]
    async fn upsert_uses_find_one_and_replace_and_checks_dims() {
        let (s, m) = store();
        m.push(collections(2, "cosine"));
        m.route_always(Method::Post, "/default_keyspace/docs", MockResponse::json(200, json!({"status": {"matchedCount": 0, "modifiedCount": 0, "upsertedId": "x"}})));
        let mut meta = Map::new();
        meta.insert("lang".into(), json!("en"));
        meta.insert("note".into(), Value::Null);
        meta.insert("n".into(), json!({"a": null, "b": 1}));
        let recs = vec![VectorRecord::new("doc/1", vec![1.0, 0.0]).with_text("hello").with_metadata(meta), VectorRecord::new("b", vec![0.0, 1.0])];
        assert_eq!(s.upsert("docs", recs).await.unwrap(), 2);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[1].url, format!("{KS}/docs"));
        assert_eq!(
            reqs[1].json_body().unwrap(),
            json!({"findOneAndReplace": {"filter": {"_id": "doc/1"},
                "replacement": {"_id": "doc/1", "$vector": [1.0, 0.0], "text": "hello", "metadata": {"lang": "en", "n": {"b": 1}}},
                "options": {"upsert": true}}})
        );
        assert_eq!(
            reqs[2].json_body().unwrap()["findOneAndReplace"]["replacement"],
            json!({"_id": "b", "$vector": [0.0, 1.0], "metadata": {}})
        );
        let before = m.requests().len();
        assert!(matches!(s.upsert("docs", vec![VectorRecord::new("x", vec![1.0])]).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 2, actual: 1 }));
        assert_eq!(s.upsert("docs", vec![]).await.unwrap(), 0);
        assert_eq!(m.requests().len(), before);
    }

    fn hit(id: &str, sim: f64, v: Option<Vec<f32>>) -> Value {
        let mut d = json!({"_id": id, "text": format!("t-{id}"), "metadata": {"k": 1}, "$similarity": sim});
        if let Some(v) = v {
            d["$vector"] = json!(v);
        }
        d
    }

    #[tokio::test]
    async fn search_request_and_score_conversion() {
        let (s, m) = store();
        m.push(collections(2, "cosine"));
        m.push(MockResponse::json(200, json!({"data": {"documents": [hit("a", 0.95, None), hit("b", 0.7, None), hit("c", 0.5, None)], "nextPageState": null}})));
        let mut q = VectorSearchQuery::new(vec![1.0, 0.0], 5).with_filter(Filter::eq("lang", "en"));
        q.min_score = Some(0.3);
        let r = s.search("docs", &q).await.unwrap();
        assert_eq!(r.iter().map(|x| x.record.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert!((r[0].score - 0.9).abs() < 1e-6 && (r[1].score - 0.4).abs() < 1e-6);
        assert_eq!(r[0].record.text.as_deref(), Some("t-a"));
        assert_eq!(r[0].record.metadata["k"], 1);
        assert!(r[0].record.vector.is_empty());
        assert_eq!(
            m.last_request().unwrap().json_body().unwrap(),
            json!({"find": {"sort": {"$vector": [1.0, 0.0]}, "projection": {"text": 1, "metadata": 1},
                "options": {"limit": 5, "includeSimilarity": true},
                "filter": {"metadata.lang": {"$eq": "en"}}}})
        );
    }

    #[tokio::test]
    async fn euclid_vectors_limit_clamp_and_guards() {
        let (s, m) = store();
        m.push(collections(2, "euclidean"));
        m.push(MockResponse::json(200, json!({"data": {"documents": [hit("n", 1.0, Some(vec![0.0, 0.0])), hit("f", 0.2, None)]}})));
        let mut q = VectorSearchQuery::new(vec![0.0, 0.0], 5000);
        q.include_vectors = true;
        let r = s.search("docs", &q).await.unwrap();
        assert!((r[0].score - 1.0).abs() < 1e-6);
        assert!((r[1].score - 1.0 / 3.0).abs() < 1e-5); // d^2 = 4 -> d = 2 -> 1/3
        assert_eq!(r[0].record.vector, vec![0.0, 0.0]);
        let body = m.last_request().unwrap().json_body().unwrap();
        assert_eq!(body["find"]["options"]["limit"], 1000);
        assert_eq!(body["find"]["projection"]["$vector"], 1);
        let n = m.requests().len();
        assert!(matches!(s.search("docs", &VectorSearchQuery::new(vec![1.0], 1)).await.unwrap_err(), NexuraError::DimensionMismatch { .. }));
        assert!(s.search("docs", &VectorSearchQuery::new(vec![1.0, 1.0], 0)).await.unwrap().is_empty());
        assert_eq!(m.requests().len(), n);
    }

    #[tokio::test]
    async fn get_pages_and_orders() {
        let (s, m) = store();
        m.push(MockResponse::json(200, json!({"data": {"documents": [hit("b", 0.0, Some(vec![1.0, 2.0]))], "nextPageState": "p2"}})));
        m.push(MockResponse::json(200, json!({"data": {"documents": [hit("a", 0.0, Some(vec![3.0, 4.0]))], "nextPageState": null}})));
        let got = s.get("docs", &["a".into(), "zz".into(), "b".into()]).await.unwrap();
        assert_eq!(got.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(got[0].vector, vec![3.0, 4.0]);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(
            reqs[0].json_body().unwrap(),
            json!({"find": {"filter": {"_id": {"$in": ["a", "zz", "b"]}}, "projection": {"text": 1, "metadata": 1, "$vector": 1}}})
        );
        assert_eq!(reqs[1].json_body().unwrap()["find"]["options"], json!({"pageState": "p2"}));
        assert!(s.get("docs", &[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn delete_repeats_while_more_data_and_chunks_ids() {
        let (s, m) = store();
        m.push(MockResponse::json(200, json!({"status": {"deletedCount": 20, "moreData": true}})));
        m.push(MockResponse::json(200, json!({"status": {"deletedCount": 2, "moreData": false}})));
        assert_eq!(s.delete("docs", &["a".into(), "b".into()]).await.unwrap(), 22);
        assert_eq!(m.last_request().unwrap().json_body().unwrap(), json!({"deleteMany": {"filter": {"_id": {"$in": ["a", "b"]}}}}));
        assert_eq!(s.delete("docs", &[]).await.unwrap(), 0);
        let ids: Vec<String> = (0..150).map(|i| format!("i{i}")).collect();
        m.push(MockResponse::json(200, json!({"status": {"deletedCount": 100}})));
        m.push(MockResponse::json(200, json!({"status": {"deletedCount": 50}})));
        let before = m.requests().len();
        assert_eq!(s.delete("docs", &ids).await.unwrap(), 150);
        assert_eq!(m.requests().len() - before, 2);
    }

    #[tokio::test]
    async fn count_with_filter_and_limit_error() {
        let (s, m) = store();
        m.push(MockResponse::json(200, json!({"status": {"count": 7, "moreData": false}})));
        assert_eq!(s.count("docs", None).await.unwrap(), 7);
        assert_eq!(m.last_request().unwrap().json_body().unwrap(), json!({"countDocuments": {}}));
        m.push(MockResponse::json(200, json!({"status": {"count": 2}})));
        s.count("docs", Some(&Filter::Gt { field: "n".into(), value: 1.0 })).await.unwrap();
        assert_eq!(
            m.last_request().unwrap().json_body().unwrap(),
            json!({"countDocuments": {"filter": {"metadata.n": {"$gt": 1.0}}}})
        );
        m.push(MockResponse::json(200, json!({"status": {"count": 1000, "moreData": true}})));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::VectorStore(_)));
        assert!(matches!(
            s.count("docs", Some(&Filter::eq("a", Value::Null))).await.unwrap_err(),
            NexuraError::Validation(_)
        ));
    }

    #[tokio::test]
    async fn errors_are_typed_and_never_leak_the_token() {
        let (s, m) = store();
        // Data API reports errors inside HTTP 200
        m.push(MockResponse::json(200, json!({"errors": [{"errorCode": "UNAUTHENTICATED_REQUEST", "message": "bad AstraCS:secret"}]})));
        let e = s.count("docs", None).await.unwrap_err();
        assert!(matches!(e, NexuraError::ProviderAuth { .. }));
        assert!(!e.to_string().contains("AstraCS:secret"), "{e}");
        m.push(MockResponse::json(200, json!({"errors": [{"errorCode": "COLLECTION_NOT_EXIST", "message": "nope"}]})));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::NotFound(_)));
        m.push(MockResponse::json(200, json!({"errors": [{"errorCode": "EXISTING_COLLECTION_DIFFERENT_SETTINGS", "message": "x"}]})));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::Conflict(_)));
        m.push(MockResponse::json(200, json!({"errors": [{"errorCode": "SOMETHING", "message": "weird"}]})));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::VectorStore(_)));
        m.push(MockResponse::text(401, "unauthorized AstraCS:secret"));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::ProviderAuth { .. }));
        m.push(MockResponse::text(429, "slow"));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::ProviderRateLimited { .. }));
        m.push(MockResponse::text(503, "down"));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::ProviderServer { status: 503, .. }));
    }

    /// Needs a live Astra database: `ASTRA_DB_API_ENDPOINT` (+ `ASTRA_DB_APPLICATION_TOKEN`,
    /// optional `ASTRA_DB_KEYSPACE`). Run with `cargo test -p nexura-astra -- --ignored`.
    #[tokio::test]
    #[ignore = "requires a live Astra DB"]
    async fn live_conformance() {
        let Some(store) = AstraStore::from_env() else {
            eprintln!("ASTRA_DB_API_ENDPOINT not set; skipping");
            return;
        };
        nexura_vectorstores::conformance::run_conformance(Arc::new(store)).await.unwrap();
    }
}
