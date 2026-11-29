//! The Weaviate client.
//!
//! Endpoints (<https://docs.weaviate.io/weaviate/api/rest>, `Authorization: Bearer <key>`):
//! `GET|POST /v1/schema[/{Class}]`, `DELETE /v1/schema/{Class}`, `POST /v1/schema/{Class}/properties`,
//! `POST /v1/batch/objects`, `GET|DELETE /v1/objects/{Class}/{id}` (`?include=vector`), and
//! GraphQL `POST /v1/graphql` for search (`Get` with `nearVector` and `where`, see
//! <https://docs.weaviate.io/weaviate/api/graphql/filters>) and counting (`Aggregate { meta { count } }`).
//! Class/property naming rules: <https://docs.weaviate.io/weaviate/config-refs/collections>.
//!
//! # Mapping
//! * Collection names become class names with [`class_name`]: valid characters are kept, the first
//!   letter is upper-cased, every other byte is encoded `_xHH_`, and a `C` is prepended when the
//!   result would not start with `A-Z`. Names differing only in the case of their first letter
//!   therefore map to the same class (Weaviate itself treats them as one).
//! * Record ids become `uuid5(NAMESPACE_URL, id)` ([`object_id`]) because Weaviate ids are UUIDs;
//!   the original id is stored in the `nx_id` property.
//! * A class is created with `vectorizer: none`, `invertedIndexConfig.indexNullState: true`, the
//!   metric in `vectorIndexConfig.distance` (`cosine`, `dot`, `l2-squared`) and the dimension in
//!   `description` (`nexura dims=N`), because Weaviate does not expose a fixed dimension.
//!   Properties: `nx_id`, `nx_text`, `nx_meta` (full metadata as JSON text, exact round trip), plus
//!   typed filterable metadata properties created on demand (see [`to_weaviate_where`]).
//! * Batch imports replace an existing object with the same id (assumed from Weaviate's batch
//!   semantics; the docs pages for the batch endpoint could not be retrieved).
//!
//! # Scores
//! The search requests `_additional { id distance [vector] }` (`certainty` is only valid for cosine
//! and is deliberately not requested). Weaviate distances: cosine `1 - cos` (0..2), dot `-dot`,
//! l2-squared `sum((a-b)^2`) (<https://docs.weaviate.io/weaviate/config-refs/distances>). They are
//! converted to `1 - d`, `-d` and `1 / (1 + sqrt(d))` respectively.
//!
//! GraphQL responses can carry `errors` inside HTTP 200, and batch responses carry per-object
//! `result.errors`; both are turned into errors.

use std::collections::{HashMap, HashSet};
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
use uuid::Uuid;

use crate::config::WeaviateConfig;
use crate::filter::{flatten_metadata, render_where, to_weaviate_where, Kind, Where};

const PROVIDER: &str = "weaviate";
const PATH_ENCODE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
const MAX_LIMIT: usize = 10_000;
const CONCURRENCY: usize = 8;

/// Deterministic Weaviate class name for a collection name; see the module docs for the rules.
pub fn class_name(collection: &str) -> String {
    let mut out = String::with_capacity(collection.len() + 1);
    for (i, c) in collection.chars().enumerate() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(if i == 0 { c.to_ascii_uppercase() } else { c });
        } else {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("_x{b:02x}_"));
            }
        }
    }
    if !out.starts_with(|c: char| c.is_ascii_uppercase()) {
        out.insert(0, 'C');
    }
    out
}

/// Map an arbitrary record id to the deterministic UUID used as Weaviate object id.
pub fn object_id(id: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, id.as_bytes()).to_string()
}

#[derive(Debug, Clone, Copy)]
struct CollInfo {
    dims: Option<usize>,
    metric: DistanceMetric,
}

struct Reply {
    status: u16,
    body: Value,
}

/// A [`VectorStore`] backed by Weaviate's REST and GraphQL APIs.
pub struct WeaviateStore {
    config: WeaviateConfig,
    transport: DynTransport,
    cache: Mutex<HashMap<String, CollInfo>>,
    props: Mutex<HashMap<String, HashSet<String>>>,
}

impl std::fmt::Debug for WeaviateStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WeaviateStore").field("config", &self.config).finish()
    }
}

fn distance_name(m: DistanceMetric) -> &'static str {
    match m {
        DistanceMetric::Cosine => "cosine",
        DistanceMetric::Dot => "dot",
        DistanceMetric::Euclidean => "l2-squared",
    }
}

fn parse_distance(s: &str) -> Result<DistanceMetric> {
    match s {
        "cosine" => Ok(DistanceMetric::Cosine),
        "dot" => Ok(DistanceMetric::Dot),
        "l2-squared" => Ok(DistanceMetric::Euclidean),
        other => Err(NexuraError::VectorStore(format!("weaviate class uses unsupported distance '{other}'"))),
    }
}

fn to_score(metric: DistanceMetric, d: f64) -> f32 {
    match metric {
        DistanceMetric::Cosine => (1.0 - d) as f32,
        DistanceMetric::Dot => (-d) as f32,
        DistanceMetric::Euclidean => (1.0 / (1.0 + d.max(0.0).sqrt())) as f32,
    }
}

fn description(dims: usize) -> String {
    format!("nexura dims={dims}")
}

fn parse_dims(desc: &str) -> Option<usize> {
    desc.strip_prefix("nexura dims=")?.trim().parse().ok()
}

impl WeaviateStore {
    /// Store using the shared reqwest transport.
    pub fn new(config: WeaviateConfig) -> Self {
        Self::with_transport(config, ReqwestTransport::shared())
    }

    /// Store using `WEAVIATE_URL` / `WEAVIATE_API_KEY`.
    pub fn from_env() -> Self {
        Self::new(WeaviateConfig::from_env())
    }

    /// Store with an injected transport (tests use `MockTransport`).
    pub fn with_transport(config: WeaviateConfig, transport: DynTransport) -> Self {
        Self { config, transport, cache: Mutex::new(HashMap::new()), props: Mutex::new(HashMap::new()) }
    }

    /// The configuration in use.
    pub fn config(&self) -> &WeaviateConfig {
        &self.config
    }

    fn secrets(&self) -> Vec<&str> {
        self.config.api_key.as_deref().into_iter().collect()
    }

    fn enc(s: &str) -> String {
        utf8_percent_encode(s, PATH_ENCODE).to_string()
    }

    async fn send(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Reply> {
        let mut req = HttpRequest::new(method, format!("{}{}", self.config.url, path)).timeout(self.config.timeout).header("accept", "application/json");
        if let Some(k) = &self.config.api_key {
            req = req.bearer(k);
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
            serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": safe_error_snippet(&text, &self.secrets())}))
        };
        Ok(Reply { status, body })
    }

    fn message_of(body: &Value) -> String {
        body.pointer("/error/0/message")
            .or_else(|| body.pointer("/errors/0/message"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| body.to_string())
    }

    fn error(&self, status: u16, body: &Value) -> NexuraError {
        let message = format!("HTTP {status}: {}", safe_error_snippet(&Self::message_of(body), &self.secrets()));
        let provider = PROVIDER.to_string();
        match status {
            401 | 403 => NexuraError::ProviderAuth { provider, message },
            404 => NexuraError::NotFound(message),
            429 => NexuraError::ProviderRateLimited { provider, message, retry_after: None, quota_exceeded: false },
            400..=499 => NexuraError::ProviderClient { provider, status, message, code: None },
            200..=299 => NexuraError::VectorStore(message),
            _ => NexuraError::ProviderServer { provider, status, message },
        }
    }

    async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let r = self.send(method, path, body).await?;
        if (200..300).contains(&r.status) { Ok(r.body) } else { Err(self.error(r.status, &r.body)) }
    }

    async fn graphql(&self, query: String) -> Result<Value> {
        let resp = self.call(Method::Post, "/v1/graphql", Some(&json!({"query": query}))).await?;
        if resp.get("errors").and_then(Value::as_array).is_some_and(|e| !e.is_empty()) {
            return Err(self.error(200, &resp));
        }
        resp.get("data").cloned().ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "graphql response has no data".into() })
    }

    /// Fetch the class definition; `None` when it does not exist.
    async fn schema(&self, class: &str) -> Result<Option<Value>> {
        let r = self.send(Method::Get, &format!("/v1/schema/{}", Self::enc(class)), None).await?;
        match r.status {
            200..=299 => Ok(Some(r.body)),
            404 => Ok(None),
            s => Err(self.error(s, &r.body)),
        }
    }

    fn parse_schema(&self, class: &str, schema: &Value) -> Result<CollInfo> {
        let metric = parse_distance(schema.pointer("/vectorIndexConfig/distance").and_then(Value::as_str).unwrap_or("cosine"))?;
        let dims = schema.get("description").and_then(Value::as_str).and_then(parse_dims);
        let props = schema
            .get("properties")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|p| p.get("name").and_then(Value::as_str).map(str::to_string)).collect())
            .unwrap_or_default();
        self.props.lock().insert(class.to_string(), props);
        Ok(CollInfo { dims, metric })
    }

    async fn info(&self, collection: &str) -> Result<(String, CollInfo)> {
        let class = class_name(collection);
        if let Some(i) = self.cache.lock().get(&class).copied() {
            return Ok((class, i));
        }
        let schema = self
            .schema(&class)
            .await?
            .ok_or_else(|| NexuraError::NotFound(format!("collection '{collection}' does not exist")))?;
        let info = self.parse_schema(&class, &schema)?;
        self.cache.lock().insert(class.clone(), info);
        Ok((class, info))
    }

    /// Current property names of `class` (always re-read, so filters see properties added by others).
    async fn fresh_props(&self, class: &str) -> Result<HashSet<String>> {
        let schema = self.schema(class).await?.ok_or_else(|| NexuraError::NotFound(format!("class '{class}' does not exist")))?;
        self.parse_schema(class, &schema)?;
        Ok(self.props.lock().get(class).cloned().unwrap_or_default())
    }

    fn verify(config: &CollectionConfig, existing: CollInfo) -> Result<()> {
        if let Some(d) = existing.dims {
            if d != config.dimensions {
                return Err(NexuraError::DimensionMismatch { expected: d, actual: config.dimensions });
            }
        }
        if existing.metric != config.metric {
            return Err(NexuraError::Conflict(format!(
                "collection '{}' exists with metric {:?}, requested {:?}",
                config.name, existing.metric, config.metric
            )));
        }
        Ok(())
    }

    async fn ensure_properties(&self, class: &str, needed: &[(String, Kind)]) -> Result<()> {
        for (name, kind) in needed {
            if self.props.lock().get(class).is_some_and(|p| p.contains(name)) {
                continue;
            }
            let r = self.send(Method::Post, &format!("/v1/schema/{}/properties", Self::enc(class)), Some(&kind.property(name))).await?;
            let exists = r.status == 422 && Self::message_of(&r.body).to_lowercase().contains("already exists");
            if !(200..300).contains(&r.status) && !exists {
                return Err(self.error(r.status, &r.body));
            }
            self.props.lock().entry(class.to_string()).or_default().insert(name.clone());
        }
        Ok(())
    }

    fn properties(r: &VectorRecord, leaves: &[(String, Kind, Value)]) -> Value {
        let mut p = Map::new();
        p.insert("nx_id".into(), json!(r.id));
        if let Some(t) = &r.text {
            p.insert("nx_text".into(), json!(t));
        }
        p.insert("nx_meta".into(), json!(Value::Object(r.metadata.clone()).to_string()));
        for (path, kind, v) in leaves {
            p.insert(crate::filter::prop_name(path, *kind), v.clone());
        }
        Value::Object(p)
    }

    fn record(obj: &Value, id: &Value, vector: Option<&Value>) -> VectorRecord {
        let props = obj.get("properties").unwrap_or(obj);
        let vector = match vector {
            Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect(),
            _ => Vec::new(),
        };
        let metadata = props
            .get("nx_meta")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        VectorRecord {
            id: props.get("nx_id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| id.as_str().unwrap_or_default().to_string()),
            vector,
            text: props.get("nx_text").and_then(Value::as_str).map(str::to_string),
            metadata,
        }
    }

    async fn translate(&self, class: &str, filter: Option<&Filter>) -> Result<Where> {
        match filter {
            None => Ok(Where::True),
            Some(f) => {
                let known = self.fresh_props(class).await?;
                to_weaviate_where(f, &known)
            }
        }
    }
}

#[async_trait]
impl VectorStore for WeaviateStore {
    fn backend(&self) -> &'static str {
        "weaviate"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        if config.name.is_empty() {
            return Err(NexuraError::validation("collection name must not be empty"));
        }
        if config.dimensions == 0 {
            return Err(NexuraError::validation("collection dimensions must be > 0"));
        }
        let class = class_name(&config.name);
        let existing = match self.schema(&class).await? {
            Some(s) => Some(s),
            None => {
                let body = json!({
                    "class": class,
                    "description": description(config.dimensions),
                    "vectorizer": "none",
                    "vectorIndexConfig": {"distance": distance_name(config.metric)},
                    "invertedIndexConfig": {"indexNullState": true},
                    "properties": [
                        {"name": "nx_id", "dataType": ["text"], "indexFilterable": false, "indexSearchable": false},
                        {"name": "nx_text", "dataType": ["text"], "indexFilterable": false, "indexSearchable": false},
                        {"name": "nx_meta", "dataType": ["text"], "indexFilterable": false, "indexSearchable": false}
                    ]
                });
                let r = self.send(Method::Post, "/v1/schema", Some(&body)).await?;
                match r.status {
                    200..=299 => {
                        let info = CollInfo { dims: Some(config.dimensions), metric: config.metric };
                        self.parse_schema(&class, &r.body).ok();
                        self.props.lock().entry(class.clone()).or_insert_with(|| ["nx_id", "nx_text", "nx_meta"].iter().map(|s| s.to_string()).collect());
                        self.cache.lock().insert(class, info);
                        return Ok(());
                    }
                    422 if Self::message_of(&r.body).to_lowercase().contains("already exists") => self.schema(&class).await?,
                    s => return Err(self.error(s, &r.body)),
                }
            }
        };
        let schema = existing.ok_or_else(|| NexuraError::VectorStore("class reported as existing but cannot be read".into()))?;
        let info = self.parse_schema(&class, &schema)?;
        Self::verify(config, info)?;
        self.cache.lock().insert(class, info);
        Ok(())
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        let class = class_name(name);
        self.cache.lock().remove(&class);
        self.props.lock().remove(&class);
        let r = self.send(Method::Delete, &format!("/v1/schema/{}", Self::enc(&class)), None).await?;
        match r.status {
            200..=299 | 404 => Ok(()),
            s => Err(self.error(s, &r.body)),
        }
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        let class = class_name(name);
        let found = self.schema(&class).await?.is_some();
        if !found {
            self.cache.lock().remove(&class);
            self.props.lock().remove(&class);
        }
        Ok(found)
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let (class, info) = self.info(collection).await?;
        validate_records(&records, info.dims)?;
        let leaves: Vec<Vec<(String, Kind, Value)>> = records.iter().map(|r| flatten_metadata(&r.metadata)).collect();
        let mut needed: Vec<(String, Kind)> = Vec::new();
        for l in &leaves {
            for (path, kind, _) in l {
                let n = (crate::filter::prop_name(path, *kind), *kind);
                if !needed.contains(&n) {
                    needed.push(n);
                }
            }
        }
        self.ensure_properties(&class, &needed).await?;
        for (chunk, chunk_leaves) in records.chunks(self.config.batch_size).zip(leaves.chunks(self.config.batch_size)) {
            let objects: Vec<Value> = chunk
                .iter()
                .zip(chunk_leaves)
                .map(|(r, l)| json!({"class": class, "id": object_id(&r.id), "vector": r.vector, "properties": Self::properties(r, l)}))
                .collect();
            let resp = self.call(Method::Post, "/v1/batch/objects", Some(&json!({"objects": objects}))).await?;
            for item in resp.as_array().into_iter().flatten() {
                if let Some(e) = item.pointer("/result/errors/error/0/message").and_then(Value::as_str).or_else(|| {
                    item.pointer("/result/errors").filter(|e| !e.is_null()).map(|_| "batch object rejected")
                }) {
                    return Err(NexuraError::VectorStore(format!("weaviate batch error: {}", safe_error_snippet(e, &self.secrets()))));
                }
            }
        }
        Ok(records.len())
    }

    async fn search(&self, collection: &str, query: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        let (class, info) = self.info(collection).await?;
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
        let mut args = format!("nearVector:{{vector:{}}},limit:{}", json!(query.vector), query.top_k.min(MAX_LIMIT));
        match self.translate(&class, query.filter.as_ref()).await? {
            Where::False => return Ok(Vec::new()),
            Where::True => {}
            Where::Expr(e) => args.push_str(&format!(",where:{}", render_where(&e))),
        }
        let additional = if query.include_vectors { "id distance vector" } else { "id distance" };
        let data = self.graphql(format!("{{Get{{{class}({args}){{nx_id nx_text nx_meta _additional{{{additional}}}}}}}}}")).await?;
        let objects = data
            .pointer(&format!("/Get/{class}"))
            .and_then(Value::as_array)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "graphql response has no Get results".into() })?;
        let mut out = Vec::with_capacity(objects.len());
        for o in objects {
            let add = o.get("_additional").unwrap_or(&Value::Null);
            let d = add
                .get("distance")
                .and_then(Value::as_f64)
                .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "result without _additional.distance".into() })?;
            let score = to_score(info.metric, d);
            if query.min_score.is_some_and(|m| score < m) {
                continue;
            }
            out.push(VectorSearchResult { record: Self::record(o, add.get("id").unwrap_or(&Value::Null), add.get("vector")), score });
        }
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        Ok(out)
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let class = class_name(collection);
        let paths: Vec<String> = ids.iter().map(|i| format!("/v1/objects/{}/{}?include=vector", Self::enc(&class), object_id(i))).collect();
        let replies: Vec<Result<Reply>> = stream::iter(paths.into_iter().map(|p| async move { self.send(Method::Get, &p, None).await }))
            .buffered(CONCURRENCY)
            .collect()
            .await;
        let mut out = Vec::new();
        for r in replies {
            let r = r?;
            match r.status {
                200..=299 => out.push(Self::record(&r.body, r.body.get("id").unwrap_or(&Value::Null), r.body.get("vector"))),
                404 => {}
                s => return Err(self.error(s, &r.body)),
            }
        }
        Ok(out)
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let class = class_name(collection);
        let paths: Vec<String> = ids.iter().map(|i| format!("/v1/objects/{}/{}", Self::enc(&class), object_id(i))).collect();
        let replies: Vec<Result<Reply>> = stream::iter(paths.into_iter().map(|p| async move { self.send(Method::Delete, &p, None).await }))
            .buffered(CONCURRENCY)
            .collect()
            .await;
        let mut deleted = 0;
        for r in replies {
            let r = r?;
            match r.status {
                200..=299 => deleted += 1,
                404 => {}
                s => return Err(self.error(s, &r.body)),
            }
        }
        Ok(deleted)
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        let class = class_name(collection);
        let args = match self.translate(&class, filter).await? {
            Where::False => return Ok(0),
            Where::True => String::new(),
            Where::Expr(e) => format!("(where:{})", render_where(&e)),
        };
        let data = self.graphql(format!("{{Aggregate{{{class}{args}{{meta{{count}}}}}}}}")).await?;
        data.pointer(&format!("/Aggregate/{class}/0/meta/count"))
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "aggregate response has no meta.count".into() })
    }
}

/// Convenience: box a store as `Arc<dyn VectorStore>`.
impl From<WeaviateStore> for Arc<dyn VectorStore> {
    fn from(s: WeaviateStore) -> Self {
        Arc::new(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::prop_name;
    use nexura_core::http::{MockResponse, MockTransport};

    fn store(key: Option<&str>) -> (WeaviateStore, MockTransport) {
        let mock = MockTransport::new();
        let mut cfg = WeaviateConfig::new("http://w:8080/");
        if let Some(k) = key {
            cfg = cfg.with_api_key(k);
        }
        (WeaviateStore::with_transport(cfg, mock.clone().arc()), mock)
    }

    fn class_def(dims: usize, dist: &str, props: &[&str]) -> MockResponse {
        MockResponse::json(
            200,
            json!({"class": "Docs", "description": format!("nexura dims={dims}"), "vectorIndexConfig": {"distance": dist},
                   "properties": props.iter().map(|p| json!({"name": p})).collect::<Vec<_>>()}),
        )
    }

    #[test]
    fn class_and_object_ids() {
        assert_eq!(class_name("docs"), "Docs");
        assert_eq!(class_name("nxconf_life_ab12"), "Nxconf_life_ab12");
        assert_eq!(class_name("my docs"), "My_x20_docs");
        assert_eq!(class_name("1abc"), "C1abc");
        assert_eq!(class_name("_x"), "C_x");
        assert_eq!(class_name("ü"), "C_xc3__xbc_");
        assert!(class_name("any thing/é").chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        assert_eq!(object_id("doc/1"), "2e44e388-f616-56df-8aa1-e9583dd1f133");
    }

    #[test]
    fn score_conversions_match_reference_metrics() {
        let (q, v) = ([1.0f32, 0.1], [0.8f32, 0.6]);
        let cos = DistanceMetric::Cosine.score(&q, &v);
        assert!((to_score(DistanceMetric::Cosine, 1.0 - cos as f64) - cos).abs() < 1e-6);
        let dot = DistanceMetric::Dot.score(&q, &v);
        assert!((to_score(DistanceMetric::Dot, -dot as f64) - dot).abs() < 1e-6);
        let d2: f64 = q.iter().zip(&v).map(|(a, b)| ((a - b) * (a - b)) as f64).sum();
        assert!((to_score(DistanceMetric::Euclidean, d2) - DistanceMetric::Euclidean.score(&q, &v)).abs() < 1e-5);
    }

    #[tokio::test]
    async fn ensure_collection_creates_class_when_missing() {
        let (s, m) = store(Some("wk-1"));
        m.push(MockResponse::json(404, json!({"error": [{"message": "not found"}]})));
        m.push(MockResponse::json(200, json!({"class": "Docs"})));
        s.ensure_collection(&CollectionConfig { name: "docs".into(), dimensions: 4, metric: DistanceMetric::Euclidean }).await.unwrap();
        let reqs = m.requests();
        assert_eq!((reqs[0].method, reqs[0].url.as_str()), (Method::Get, "http://w:8080/v1/schema/Docs"));
        assert_eq!((reqs[1].method, reqs[1].url.as_str()), (Method::Post, "http://w:8080/v1/schema"));
        let b = reqs[1].json_body().unwrap();
        assert_eq!(b["class"], "Docs");
        assert_eq!(b["vectorizer"], "none");
        assert_eq!(b["vectorIndexConfig"], json!({"distance": "l2-squared"}));
        assert_eq!(b["invertedIndexConfig"], json!({"indexNullState": true}));
        assert_eq!(b["description"], "nexura dims=4");
        assert_eq!(b["properties"].as_array().unwrap().len(), 3);
        for r in &reqs {
            assert_eq!(r.header_value("authorization"), Some("Bearer wk-1"));
        }
    }

    #[tokio::test]
    async fn ensure_collection_existing_checks_config() {
        let (s, m) = store(None);
        m.push(class_def(3, "cosine", &["nx_id"]));
        s.ensure_collection(&CollectionConfig::new("docs", 3)).await.unwrap();
        assert_eq!(m.requests().len(), 1);
        assert!(m.requests()[0].header_value("authorization").is_none());
        m.push(class_def(3, "cosine", &[]));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("docs", 5)).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 3, actual: 5 }));
        m.push(class_def(3, "dot", &[]));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("docs", 3)).await.unwrap_err(), NexuraError::Conflict(_)));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("", 3)).await.unwrap_err(), NexuraError::Validation(_)));
        // a concurrent create (422 already exists) is verified instead
        m.push(MockResponse::json(404, json!({})));
        m.push(MockResponse::json(422, json!({"error": [{"message": "class name \"Other\" already exists"}]})));
        m.push(class_def(2, "cosine", &[]));
        s.ensure_collection(&CollectionConfig::new("other", 2)).await.unwrap();
    }

    #[tokio::test]
    async fn collection_lifecycle_calls() {
        let (s, m) = store(None);
        m.push(class_def(2, "cosine", &[]));
        assert!(s.collection_exists("docs").await.unwrap());
        m.push(MockResponse::json(404, json!({})));
        assert!(!s.collection_exists("docs").await.unwrap());
        m.push(MockResponse::json(200, json!({})));
        s.delete_collection("docs").await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!((r.method, r.url.as_str()), (Method::Delete, "http://w:8080/v1/schema/Docs"));
        m.push(MockResponse::json(404, json!({})));
        s.delete_collection("docs").await.unwrap();
    }

    #[tokio::test]
    async fn upsert_creates_typed_properties_then_batches() {
        let (s, m) = store(None);
        let s = WeaviateStore::with_transport(s.config.clone().with_batch_size(2), m.clone().arc());
        m.push(class_def(2, "cosine", &["nx_id", "nx_text", "nx_meta"]));
        m.push(MockResponse::json(200, json!({}))); // property lang
        m.push(MockResponse::json(422, json!({"error": [{"message": "property \"x\" already exists"}]}))); // tolerated
        m.push(MockResponse::json(200, json!([{"result": {"status": "SUCCESS"}}, {"result": {}}])));
        m.push(MockResponse::json(200, json!([{"result": {}}])));
        let mut meta = serde_json::Map::new();
        meta.insert("lang".into(), json!("en"));
        meta.insert("n".into(), json!(2.5));
        let recs = vec![
            VectorRecord::new("doc/1", vec![1.0, 0.0]).with_text("hello").with_metadata(meta),
            VectorRecord::new("a", vec![0.0, 1.0]),
            VectorRecord::new("ünï", vec![0.5, 0.5]),
        ];
        assert_eq!(s.upsert("docs", recs).await.unwrap(), 3);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 5);
        assert_eq!(reqs[1].url, "http://w:8080/v1/schema/Docs/properties");
        assert_eq!(
            reqs[1].json_body().unwrap(),
            json!({"name": prop_name("lang", Kind::Text), "dataType": ["text"], "indexFilterable": true, "tokenization": "field", "indexSearchable": false})
        );
        assert_eq!(reqs[2].json_body().unwrap()["dataType"], json!(["number"]));
        assert_eq!(reqs[3].url, "http://w:8080/v1/batch/objects");
        let b = reqs[3].json_body().unwrap();
        assert_eq!(
            b["objects"][0],
            json!({"class": "Docs", "id": object_id("doc/1"), "vector": [1.0, 0.0], "properties": {
                "nx_id": "doc/1", "nx_text": "hello", "nx_meta": "{\"lang\":\"en\",\"n\":2.5}",
                prop_name("lang", Kind::Text): "en", prop_name("n", Kind::Number): 2.5}})
        );
        assert_eq!(b["objects"][1]["properties"], json!({"nx_id": "a", "nx_meta": "{}"}));
        assert_eq!(reqs[4].json_body().unwrap()["objects"].as_array().unwrap().len(), 1);
        let n = m.requests().len();
        assert!(matches!(s.upsert("docs", vec![VectorRecord::new("x", vec![1.0])]).await.unwrap_err(), NexuraError::DimensionMismatch { expected: 2, actual: 1 }));
        assert_eq!(s.upsert("docs", vec![]).await.unwrap(), 0);
        assert_eq!(m.requests().len(), n);
    }

    #[tokio::test]
    async fn batch_item_errors_inside_http_200_are_reported() {
        let (s, m) = store(Some("wk"));
        m.push(class_def(1, "cosine", &[]));
        m.push(MockResponse::json(200, json!([{"result": {"errors": {"error": [{"message": "boom wk"}]}}}])));
        let e = s.upsert("docs", vec![VectorRecord::new("a", vec![1.0])]).await.unwrap_err();
        assert!(matches!(e, NexuraError::VectorStore(_)), "{e:?}");
        assert!(e.to_string().contains("boom") && !e.to_string().contains("wk"), "{e}");
    }

    fn obj(id: &str, d: f64, v: Option<Vec<f32>>) -> Value {
        let mut add = json!({"id": object_id(id), "distance": d});
        if let Some(v) = v {
            add["vector"] = json!(v);
        }
        json!({"nx_id": id, "nx_text": format!("t-{id}"), "nx_meta": "{\"k\":1}", "_additional": add})
    }

    #[tokio::test]
    async fn search_graphql_with_filter_and_cosine_scores() {
        let (s, m) = store(None);
        m.push(class_def(2, "cosine", &[]));
        m.push(class_def(2, "cosine", &["nx_id", &prop_name("lang", Kind::Text)]));
        m.push(MockResponse::json(200, json!({"data": {"Get": {"Docs": [obj("a", 0.1, None), obj("b", 0.6, None), obj("c", 0.95, None)]}}})));
        let mut q = VectorSearchQuery::new(vec![1.0, 0.0], 5).with_filter(Filter::eq("lang", "en"));
        q.min_score = Some(0.2);
        let r = s.search("docs", &q).await.unwrap();
        assert_eq!(r.iter().map(|x| x.record.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert!((r[0].score - 0.9).abs() < 1e-6 && (r[1].score - 0.4).abs() < 1e-6);
        assert_eq!(r[0].record.text.as_deref(), Some("t-a"));
        assert_eq!(r[0].record.metadata["k"], 1);
        let req = m.last_request().unwrap();
        assert_eq!(req.url, "http://w:8080/v1/graphql");
        assert_eq!(
            req.json_body().unwrap()["query"],
            format!(
                "{{Get{{Docs(nearVector:{{vector:[1.0,0.0]}},limit:5,where:{{path:[\"{}\"],operator:Equal,valueText:\"en\"}}){{nx_id nx_text nx_meta _additional{{id distance}}}}}}}}",
                prop_name("lang", Kind::Text)
            )
        );
    }

    #[tokio::test]
    async fn dot_l2_vectors_and_guards() {
        let (s, m) = store(None);
        m.push(class_def(2, "dot", &[]));
        m.push(MockResponse::json(200, json!({"data": {"Get": {"Docs": [obj("a", -7.5, Some(vec![1.0, 2.0]))]}}})));
        let mut q = VectorSearchQuery::new(vec![1.0, 1.0], 100_000);
        q.include_vectors = true;
        let r = s.search("docs", &q).await.unwrap();
        assert!((r[0].score - 7.5).abs() < 1e-6);
        assert_eq!(r[0].record.vector, vec![1.0, 2.0]);
        let query = m.last_request().unwrap().json_body().unwrap()["query"].as_str().unwrap().to_string();
        assert!(query.contains("limit:10000") && query.contains("_additional{id distance vector}"), "{query}");
        let (s2, m2) = store(None);
        m2.push(class_def(2, "l2-squared", &[]));
        m2.push(MockResponse::json(200, json!({"data": {"Get": {"Docs": [obj("n", 0.0, None), obj("f", 4.0, None)]}}})));
        let r = s2.search("docs", &VectorSearchQuery::new(vec![0.0, 0.0], 3)).await.unwrap();
        assert!((r[0].score - 1.0).abs() < 1e-6 && (r[1].score - 1.0 / 3.0).abs() < 1e-6);
        let n = m2.requests().len();
        assert!(matches!(s2.search("docs", &VectorSearchQuery::new(vec![1.0], 1)).await.unwrap_err(), NexuraError::DimensionMismatch { .. }));
        assert!(s2.search("docs", &VectorSearchQuery::new(vec![1.0, 1.0], 0)).await.unwrap().is_empty());
        assert_eq!(m2.requests().len(), n);
    }

    #[tokio::test]
    async fn filter_on_unknown_property_short_circuits() {
        let (s, m) = store(None);
        m.push(class_def(2, "cosine", &[]));
        m.push(class_def(2, "cosine", &["nx_id"])); // fresh schema for the filter: no metadata props yet
        let q = VectorSearchQuery::new(vec![1.0, 0.0], 3).with_filter(Filter::eq("lang", "en"));
        assert!(s.search("docs", &q).await.unwrap().is_empty());
        assert_eq!(m.requests().len(), 2); // no graphql request
        m.push(class_def(2, "cosine", &["nx_id"]));
        assert_eq!(s.count("docs", Some(&Filter::eq("lang", "en"))).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn get_delete_count_requests() {
        let (s, m) = store(None);
        m.push(MockResponse::json(200, json!({"id": object_id("a"), "properties": {"nx_id": "a", "nx_text": "x", "nx_meta": "{\"i\":1}"}, "vector": [3.0, 4.0]})));
        m.push(MockResponse::json(404, json!({})));
        m.push(MockResponse::json(200, json!({"id": object_id("b"), "properties": {"nx_id": "b", "nx_meta": "{}"}, "vector": [1.0, 2.0]})));
        let got = s.get("docs", &["a".into(), "zz".into(), "b".into()]).await.unwrap();
        assert_eq!(got.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(got[0].vector, vec![3.0, 4.0]);
        assert_eq!(got[0].metadata["i"], 1);
        assert_eq!(m.requests()[0].url, format!("http://w:8080/v1/objects/Docs/{}?include=vector", object_id("a")));
        assert!(s.get("docs", &[]).await.unwrap().is_empty());

        m.push(MockResponse::text(204, ""));
        m.push(MockResponse::json(404, json!({})));
        assert_eq!(s.delete("docs", &["a".into(), "nope".into()]).await.unwrap(), 1);
        let r = m.requests().into_iter().rev().nth(1).unwrap();
        assert_eq!((r.method, r.url.as_str()), (Method::Delete, format!("http://w:8080/v1/objects/Docs/{}", object_id("a")).as_str()));
        assert_eq!(s.delete("docs", &[]).await.unwrap(), 0);

        m.push(MockResponse::json(200, json!({"data": {"Aggregate": {"Docs": [{"meta": {"count": 7}}]}}})));
        assert_eq!(s.count("docs", None).await.unwrap(), 7);
        assert_eq!(m.last_request().unwrap().json_body().unwrap()["query"], "{Aggregate{Docs{meta{count}}}}");
        m.push(class_def(2, "cosine", &["nx_id", &prop_name("n", Kind::Number)]));
        m.push(MockResponse::json(200, json!({"data": {"Aggregate": {"Docs": [{"meta": {"count": 2}}]}}})));
        s.count("docs", Some(&Filter::Gt { field: "n".into(), value: 1.0 })).await.unwrap();
        assert_eq!(
            m.last_request().unwrap().json_body().unwrap()["query"],
            format!("{{Aggregate{{Docs(where:{{path:[\"{}\"],operator:GreaterThan,valueNumber:1.0}}){{meta{{count}}}}}}}}", prop_name("n", Kind::Number))
        );
    }

    #[tokio::test]
    async fn errors_are_typed_even_graphql_in_http_200_and_never_leak_the_key() {
        let (s, m) = store(Some("super-secret"));
        m.push(MockResponse::json(401, json!({"error": [{"message": "bad key super-secret"}]})));
        let e = s.count("docs", None).await.unwrap_err();
        assert!(matches!(e, NexuraError::ProviderAuth { .. }));
        assert!(!e.to_string().contains("super-secret"), "{e}");
        m.push(MockResponse::json(200, json!({"data": null, "errors": [{"message": "Cannot query field \"x\""}]})));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::VectorStore(_)));
        m.push(MockResponse::json(429, json!({})));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::ProviderRateLimited { .. }));
        m.push(MockResponse::json(500, json!({"error": [{"message": "boom"}]})));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::ProviderServer { status: 500, .. }));
        m.push(MockResponse::json(422, json!({"error": [{"message": "bad"}]})));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::ProviderClient { status: 422, .. }));
    }

    /// Needs a live Weaviate: `WEAVIATE_URL` (+ optional `WEAVIATE_API_KEY`).
    /// Run with `cargo test -p nexura-weaviate -- --ignored`.
    #[tokio::test]
    #[ignore = "requires a live Weaviate server"]
    async fn live_conformance() {
        if std::env::var("WEAVIATE_URL").map(|v| v.trim().is_empty()).unwrap_or(true) {
            eprintln!("WEAVIATE_URL not set; skipping");
            return;
        }
        nexura_vectorstores::conformance::run_conformance(Arc::new(WeaviateStore::from_env())).await.unwrap();
    }
}
