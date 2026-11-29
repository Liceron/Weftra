//! The Supabase (PostgREST) client.
//!
//! Endpoints (PostgREST, <https://docs.postgrest.org/en/stable/references/api/tables_views.html>,
//! <https://docs.postgrest.org/en/stable/references/api/functions.html>; Supabase keys:
//! <https://supabase.com/docs/guides/api/api-keys>), all under `{url}/rest/v1`:
//!
//! | Operation | Request |
//! |---|---|
//! | upsert | `POST /{table}?on_conflict=id`, `Prefer: resolution=merge-duplicates,return=minimal`, JSON array of rows |
//! | search | `POST /rpc/match_{table}?select=..&limit=k&and=(..)`, body `{"query_embedding":[..]}` |
//! | get | `GET /{table}?select=..&id=in.("a","b")` |
//! | delete | `DELETE /{table}?select=id&id=in.(..)`, `Prefer: return=representation` (counts the deleted rows) |
//! | count | `HEAD /{table}?select=id&and=(..)`, `Prefer: count=exact`, total from `Content-Range` |
//! | exists | `HEAD /{table}?select=id` (404 means missing) |
//! | ensure_collection | verify-only: exists + a zero-vector probe of `match_{table}` (checks dimensions); with `admin_rpc`: `POST /rpc/nexura_ensure_collection` |
//! | delete_collection | only with `admin_rpc`: `POST /rpc/nexura_drop_collection` |
//!
//! Headers: `apikey`; `Authorization: Bearer` (see [`SupabaseConfig::bearer_token`]);
//! `Accept-Profile` / `Content-Profile` when a non-default schema is configured.
//!
//! Scores come from the SQL function (see [`setup_sql`](crate::setup_sql)) and are already
//! "higher is better" for every metric, so the client never needs to know the metric.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::http::{safe_error_snippet, DynTransport, HttpRequest, Method, ReqwestTransport};
use nexura_core::vectorstore::validate_records;
use nexura_core::{
    CollectionConfig, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use parking_lot::Mutex;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Value};

use crate::config::SupabaseConfig;
use crate::filter::to_postgrest_filter;
use crate::sql::{metric_word, validate_collection_name, MAX_DIMENSIONS};

const PROVIDER: &str = "supabase";
const QUERY_ENCODE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
/// Ids per `get` / `delete` request, to keep URLs short.
const ID_CHUNK: usize = 100;

struct Reply {
    status: u16,
    content_range: Option<String>,
    text: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
}

/// A [`VectorStore`] backed by Supabase PostgREST and pgvector.
pub struct SupabaseStore {
    config: SupabaseConfig,
    transport: DynTransport,
    dims: Mutex<HashMap<String, usize>>,
}

impl std::fmt::Debug for SupabaseStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SupabaseStore").field("config", &self.config).finish()
    }
}

fn enc(s: &str) -> String {
    utf8_percent_encode(s, QUERY_ENCODE).to_string()
}

/// PostgREST list value `("a","b")` with each item double-quoted and escaped.
fn in_list(ids: &[String]) -> String {
    let items: Vec<String> = ids.iter().map(|i| format!("\"{}\"", i.replace('\\', "\\\\").replace('"', "\\\""))).collect();
    format!("in.({})", items.join(","))
}

/// Parse "... expected 3 dimensions, not 2" (pgvector).
fn parse_dims(msg: &str) -> Option<(usize, usize)> {
    let first = |s: &str| s.split(|c: char| !c.is_ascii_digit()).find(|p| !p.is_empty()).and_then(|p| p.parse().ok());
    Some((first(msg.split("expected ").nth(1)?)?, first(msg.split(", not ").nth(1)?)?))
}

/// Parse "existing=3 requested=5" (from the admin function).
fn parse_existing_requested(msg: &str) -> Option<(usize, usize)> {
    let num = |key: &str| -> Option<usize> {
        msg.split(key).nth(1)?.split(|c: char| !c.is_ascii_digit()).find(|p| !p.is_empty())?.parse().ok()
    };
    Some((num("existing=")?, num("requested=")?))
}

impl SupabaseStore {
    /// Store using the shared reqwest transport.
    pub fn new(config: SupabaseConfig) -> Self {
        Self::with_transport(config, ReqwestTransport::shared())
    }

    /// Store using `SUPABASE_URL` / `SUPABASE_SERVICE_ROLE_KEY`.
    pub fn from_env() -> Self {
        Self::new(SupabaseConfig::from_env())
    }

    /// Store with an injected transport (tests use `MockTransport`).
    pub fn with_transport(config: SupabaseConfig, transport: DynTransport) -> Self {
        Self { config, transport, dims: Mutex::new(HashMap::new()) }
    }

    /// The configuration in use.
    pub fn config(&self) -> &SupabaseConfig {
        &self.config
    }

    fn secrets(&self) -> Vec<&str> {
        let mut v = vec![self.config.api_key.as_str()];
        v.extend(self.config.bearer_token.as_deref());
        v.retain(|s| !s.is_empty());
        v
    }

    fn url(&self, path: &str, query: &[(String, String)]) -> String {
        let mut url = format!("{}/rest/v1/{path}", self.config.url);
        if !query.is_empty() {
            let q: Vec<String> = query.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect();
            url.push('?');
            url.push_str(&q.join("&"));
        }
        url
    }

    async fn send(&self, method: Method, path: &str, query: &[(String, String)], body: Option<&Value>, prefer: Option<&str>) -> Result<Reply> {
        let mut req = HttpRequest::new(method, self.url(path, query))
            .timeout(self.config.timeout)
            .header("apikey", self.config.api_key.clone())
            .header("accept", "application/json");
        match (&self.config.bearer_token, self.config.api_key.starts_with("eyJ")) {
            (Some(t), _) => req = req.bearer(t),
            (None, true) => req = req.bearer(&self.config.api_key),
            (None, false) => {}
        }
        if let Some(schema) = &self.config.schema {
            let header = if matches!(method, Method::Get | Method::Head) { "accept-profile" } else { "content-profile" };
            req = req.header(header, schema.clone());
        }
        if let Some(p) = prefer {
            req = req.header("prefer", p);
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = self.transport.send(req).await?;
        let status = resp.status;
        let content_range = resp.header("content-range").map(str::to_string);
        let text = resp.text().await?;
        Ok(Reply { status, content_range, text })
    }

    fn error(&self, status: u16, text: &str) -> NexuraError {
        let parsed: Option<Value> = serde_json::from_str(text).ok();
        let msg = parsed.as_ref().and_then(|v| v.get("message")).and_then(Value::as_str).unwrap_or(text);
        let code = parsed.as_ref().and_then(|v| v.get("code")).and_then(Value::as_str).map(str::to_string);
        let message = format!("HTTP {status}: {}", safe_error_snippet(msg, &self.secrets()));
        let provider = PROVIDER.to_string();
        if let Some((expected, actual)) = parse_dims(msg) {
            if msg.contains("dimensions") {
                return NexuraError::DimensionMismatch { expected, actual };
            }
        }
        if msg.contains("nexura: dimension mismatch") {
            if let Some((expected, actual)) = parse_existing_requested(msg) {
                return NexuraError::DimensionMismatch { expected, actual };
            }
        }
        if msg.contains("nexura: metric conflict") {
            return NexuraError::Conflict(message);
        }
        match status {
            401 | 403 => NexuraError::ProviderAuth { provider, message },
            404 => NexuraError::NotFound(message),
            409 => NexuraError::Conflict(message),
            429 => NexuraError::ProviderRateLimited { provider, message, retry_after: None, quota_exceeded: false },
            400..=499 => NexuraError::ProviderClient { provider, status, message, code },
            _ => NexuraError::ProviderServer { provider, status, message },
        }
    }

    async fn call(&self, method: Method, path: &str, query: &[(String, String)], body: Option<&Value>, prefer: Option<&str>) -> Result<Reply> {
        let r = self.send(method, path, query, body, prefer).await?;
        if (200..300).contains(&r.status) {
            Ok(r)
        } else {
            Err(self.error(r.status, &r.text))
        }
    }

    fn filter_param(filter: Option<&Filter>) -> Result<Vec<(String, String)>> {
        Ok(match filter {
            Some(f) => vec![to_postgrest_filter(f)?],
            None => vec![],
        })
    }

    fn record_from_row(row: &Value) -> Result<VectorRecord> {
        let id = row
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "row without id".into() })?
            .to_string();
        let embedding = match row.get("embedding") {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
            Some(v) => v.clone(),
            None => Value::Null,
        };
        let vector = embedding.as_array().map(|a| a.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect()).unwrap_or_default();
        Ok(VectorRecord {
            id,
            vector,
            text: row.get("text").and_then(Value::as_str).map(str::to_string),
            metadata: row.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default(),
        })
    }

    fn rows(reply: &Reply) -> Result<Vec<Value>> {
        match reply.json() {
            Value::Array(a) => Ok(a),
            _ => Err(NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "expected a JSON array of rows".into() }),
        }
    }

    fn known_dims(&self, collection: &str) -> Option<usize> {
        self.dims.lock().get(collection).copied()
    }
}

#[async_trait]
impl VectorStore for SupabaseStore {
    fn backend(&self) -> &'static str {
        "supabase"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        validate_collection_name(&config.name)?;
        if config.dimensions == 0 || config.dimensions > MAX_DIMENSIONS {
            return Err(NexuraError::validation(format!("Supabase dimensions must be between 1 and {MAX_DIMENSIONS}")));
        }
        if self.config.admin_rpc {
            let body = json!({"p_name": config.name, "p_dims": config.dimensions, "p_metric": metric_word(config.metric)});
            self.call(Method::Post, "rpc/nexura_ensure_collection", &[], Some(&body), None).await?;
        } else {
            let hint = |what: &str| {
                format!(
                    "{what} for collection '{}' does not exist; run nexura_supabase::setup_sql(\"{}\", {}, ..) in the SQL editor first",
                    config.name, config.name, config.dimensions
                )
            };
            let q = vec![("select".to_string(), "id".to_string())];
            let r = self.send(Method::Head, &config.name, &q, None, None).await?;
            match r.status {
                200..=299 => {}
                404 => return Err(NexuraError::NotFound(hint("table"))),
                s => return Err(self.error(s, &r.text)),
            }
            // Probe the match function with a zero vector: pgvector rejects a wrong dimension.
            let probe_q = vec![("select".to_string(), "id".to_string()), ("limit".to_string(), "0".to_string())];
            let body = json!({"query_embedding": vec![0.0f32; config.dimensions]});
            let r = self.send(Method::Post, &format!("rpc/match_{}", config.name), &probe_q, Some(&body), None).await?;
            match r.status {
                200..=299 => {}
                404 => return Err(NexuraError::NotFound(hint("function match_*"))),
                s => return Err(self.error(s, &r.text)),
            }
        }
        self.dims.lock().insert(config.name.clone(), config.dimensions);
        Ok(())
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        validate_collection_name(name)?;
        if !self.config.admin_rpc {
            return Err(NexuraError::Capability {
                provider: PROVIDER.into(),
                capability: "delete_collection without admin_rpc (PostgREST cannot drop tables; run the DROP in SQL or enable admin_rpc)".into(),
            });
        }
        self.dims.lock().remove(name);
        self.call(Method::Post, "rpc/nexura_drop_collection", &[], Some(&json!({"p_name": name})), None).await?;
        Ok(())
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        validate_collection_name(name)?;
        let q = vec![("select".to_string(), "id".to_string())];
        let r = self.send(Method::Head, name, &q, None, None).await?;
        match r.status {
            200..=299 => Ok(true),
            404 => {
                self.dims.lock().remove(name);
                Ok(false)
            }
            s => Err(self.error(s, &r.text)),
        }
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        validate_collection_name(collection)?;
        if records.is_empty() {
            return Ok(0);
        }
        validate_records(&records, self.known_dims(collection))?;
        let q = vec![("on_conflict".to_string(), "id".to_string())];
        for chunk in records.chunks(self.config.batch_size) {
            let rows: Vec<Value> = chunk
                .iter()
                .map(|r| json!({"id": r.id, "embedding": r.vector, "text": r.text, "metadata": r.metadata}))
                .collect();
            self.call(Method::Post, collection, &q, Some(&Value::Array(rows)), Some("resolution=merge-duplicates,return=minimal")).await?;
        }
        Ok(records.len())
    }

    async fn search(&self, collection: &str, query: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        validate_collection_name(collection)?;
        if let Some(d) = self.known_dims(collection) {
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
        let select = if query.include_vectors { "id,text,metadata,score,embedding" } else { "id,text,metadata,score" };
        let mut q = vec![("select".to_string(), select.to_string()), ("limit".to_string(), query.top_k.to_string())];
        q.extend(Self::filter_param(query.filter.as_ref())?);
        let body = json!({"query_embedding": query.vector});
        let reply = self.call(Method::Post, &format!("rpc/match_{collection}"), &q, Some(&body), None).await?;
        let mut out = Vec::new();
        for row in Self::rows(&reply)? {
            let score = row
                .get("score")
                .and_then(Value::as_f64)
                .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "row without score".into() })?
                as f32;
            if query.min_score.is_some_and(|m| score < m) {
                continue;
            }
            out.push(VectorSearchResult { record: Self::record_from_row(&row)?, score });
        }
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        out.truncate(query.top_k);
        Ok(out)
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        validate_collection_name(collection)?;
        let mut by_id: HashMap<String, VectorRecord> = HashMap::new();
        for chunk in ids.chunks(ID_CHUNK) {
            let q = vec![
                ("select".to_string(), "id,text,metadata,embedding".to_string()),
                ("id".to_string(), in_list(chunk)),
            ];
            let reply = self.call(Method::Get, collection, &q, None, None).await?;
            for row in Self::rows(&reply)? {
                let r = Self::record_from_row(&row)?;
                by_id.insert(r.id.clone(), r);
            }
        }
        Ok(ids.iter().filter_map(|i| by_id.get(i).cloned()).collect())
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        validate_collection_name(collection)?;
        let mut deleted = 0;
        for chunk in ids.chunks(ID_CHUNK) {
            let q = vec![("select".to_string(), "id".to_string()), ("id".to_string(), in_list(chunk))];
            let reply = self.call(Method::Delete, collection, &q, None, Some("return=representation")).await?;
            deleted += Self::rows(&reply)?.len();
        }
        Ok(deleted)
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        validate_collection_name(collection)?;
        let mut q = vec![("select".to_string(), "id".to_string())];
        q.extend(Self::filter_param(filter)?);
        let reply = self.call(Method::Head, collection, &q, None, Some("count=exact")).await?;
        // "0-24/3573" or "*/0"
        reply
            .content_range
            .as_deref()
            .and_then(|r| r.rsplit('/').next())
            .and_then(|n| n.trim().parse::<usize>().ok())
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "count response has no usable Content-Range total".into() })
    }
}

/// Convenience: box a store as `Arc<dyn VectorStore>`.
impl From<SupabaseStore> for Arc<dyn VectorStore> {
    fn from(s: SupabaseStore) -> Self {
        Arc::new(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexura_core::http::{MockResponse, MockTransport};
    use nexura_core::DistanceMetric;
    use percent_encoding::percent_decode_str;

    const URL: &str = "https://abc.supabase.co";

    fn store(cfg: SupabaseConfig) -> (SupabaseStore, MockTransport) {
        let mock = MockTransport::new();
        (SupabaseStore::with_transport(cfg, mock.clone().arc()), mock)
    }

    fn secret() -> SupabaseConfig {
        SupabaseConfig::new(format!("{URL}/"), "sb_secret_abc")
    }

    fn jwt() -> SupabaseConfig {
        SupabaseConfig::new(URL, "eyJ.service.role")
    }

    fn empty() -> MockResponse {
        MockResponse::text(200, "")
    }

    /// Decoded `(path, query pairs)` of a request URL.
    fn parts(r: &HttpRequest) -> (String, Vec<(String, String)>) {
        let rest = r.url.strip_prefix(&format!("{URL}/rest/v1/")).expect("rest/v1 url");
        let (path, q) = rest.split_once('?').unwrap_or((rest, ""));
        let pairs = q
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap();
                (percent_decode_str(k).decode_utf8().unwrap().to_string(), percent_decode_str(v).decode_utf8().unwrap().to_string())
            })
            .collect();
        (path.to_string(), pairs)
    }

    fn pair(k: &str, v: &str) -> (String, String) {
        (k.to_string(), v.to_string())
    }

    #[tokio::test]
    async fn headers_follow_the_key_kind() {
        let (s, m) = store(secret());
        m.push(empty());
        s.collection_exists("docs").await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!(r.header_value("apikey"), Some("sb_secret_abc"));
        assert!(r.header_value("authorization").is_none(), "sb_ keys are not JWTs");
        assert_eq!(r.header_value("accept"), Some("application/json"));

        let (s, m) = store(jwt());
        m.push(empty());
        s.collection_exists("docs").await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!(r.header_value("apikey"), Some("eyJ.service.role"));
        assert_eq!(r.header_value("authorization"), Some("Bearer eyJ.service.role"));

        let (s, m) = store(secret().with_bearer_token("user-jwt").with_schema("rag"));
        m.push(empty());
        s.collection_exists("docs").await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!(r.header_value("authorization"), Some("Bearer user-jwt"));
        assert_eq!(r.header_value("accept-profile"), Some("rag"));
        assert!(r.header_value("content-profile").is_none());
    }

    #[tokio::test]
    async fn collection_exists_uses_head() {
        let (s, m) = store(secret());
        m.push(empty());
        assert!(s.collection_exists("docs").await.unwrap());
        let r = m.last_request().unwrap();
        assert_eq!(r.method, Method::Head);
        assert_eq!(r.url, format!("{URL}/rest/v1/docs?select=id"));
        m.push(MockResponse::json(404, json!({"code": "PGRST205", "message": "Could not find the table 'public.docs'"})));
        assert!(!s.collection_exists("docs").await.unwrap());
        m.push(MockResponse::text(401, ""));
        assert!(matches!(s.collection_exists("docs").await.unwrap_err(), NexuraError::ProviderAuth { .. }));
        for bad in ["", "Docs", "a;b", "a/b", "../x"] {
            assert!(matches!(s.collection_exists(bad).await.unwrap_err(), NexuraError::Validation(_)), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn ensure_collection_verifies_table_and_probes_dimensions() {
        let (s, m) = store(secret().with_schema("rag"));
        m.push(empty()).push(MockResponse::json(200, json!([])));
        s.ensure_collection(&CollectionConfig { name: "docs".into(), dimensions: 3, metric: DistanceMetric::Cosine }).await.unwrap();
        let reqs = m.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!((reqs[0].method, reqs[0].url.as_str()), (Method::Head, "https://abc.supabase.co/rest/v1/docs?select=id"));
        let (path, q) = parts(&reqs[1]);
        assert_eq!(reqs[1].method, Method::Post);
        assert_eq!(path, "rpc/match_docs");
        assert_eq!(q, vec![pair("select", "id"), pair("limit", "0")]);
        assert_eq!(reqs[1].json_body().unwrap(), json!({"query_embedding": [0.0, 0.0, 0.0]}));
        assert_eq!(reqs[1].header_value("content-profile"), Some("rag"));

        // wrong dimension reported by pgvector
        m.push(empty());
        m.push(MockResponse::json(400, json!({"code": "22000", "message": "expected 3 dimensions, not 5"})));
        let e = s.ensure_collection(&CollectionConfig::new("docs", 5)).await.unwrap_err();
        assert!(matches!(e, NexuraError::DimensionMismatch { expected: 3, actual: 5 }), "{e:?}");

        // missing table / missing function point at setup_sql
        m.push(MockResponse::json(404, json!({"code": "PGRST205", "message": "nope"})));
        let e = s.ensure_collection(&CollectionConfig::new("docs", 3)).await.unwrap_err();
        assert!(matches!(&e, NexuraError::NotFound(m) if m.contains("setup_sql")), "{e:?}");
        m.push(empty());
        m.push(MockResponse::json(404, json!({"code": "PGRST202", "message": "no function"})));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("docs", 3)).await.unwrap_err(), NexuraError::NotFound(_)));

        for bad in [CollectionConfig::new("Bad Name", 3), CollectionConfig::new("ok", 0), CollectionConfig::new("ok", 2001)] {
            assert!(matches!(s.ensure_collection(&bad).await.unwrap_err(), NexuraError::Validation(_)));
        }
    }

    #[tokio::test]
    async fn admin_rpc_creates_and_drops() {
        let (s, m) = store(jwt().with_admin_rpc(true));
        m.push(empty());
        s.ensure_collection(&CollectionConfig { name: "docs".into(), dimensions: 4, metric: DistanceMetric::Euclidean }).await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!(r.method, Method::Post);
        assert_eq!(r.url, format!("{URL}/rest/v1/rpc/nexura_ensure_collection"));
        assert_eq!(r.json_body().unwrap(), json!({"p_name": "docs", "p_dims": 4, "p_metric": "euclidean"}));
        assert_eq!(m.requests().len(), 1);

        m.push(MockResponse::json(400, json!({"code": "P0001", "message": "nexura: dimension mismatch: existing=3 requested=4"})));
        let e = s.ensure_collection(&CollectionConfig::new("docs", 4)).await.unwrap_err();
        assert!(matches!(e, NexuraError::DimensionMismatch { expected: 3, actual: 4 }), "{e:?}");
        m.push(MockResponse::json(400, json!({"code": "P0001", "message": "nexura: metric conflict: existing=dot requested=cosine"})));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("docs", 4)).await.unwrap_err(), NexuraError::Conflict(_)));

        m.push(empty());
        s.delete_collection("docs").await.unwrap();
        let r = m.last_request().unwrap();
        assert_eq!(r.url, format!("{URL}/rest/v1/rpc/nexura_drop_collection"));
        assert_eq!(r.json_body().unwrap(), json!({"p_name": "docs"}));
    }

    #[tokio::test]
    async fn delete_collection_needs_admin_rpc() {
        let (s, m) = store(secret());
        let e = s.delete_collection("docs").await.unwrap_err();
        assert!(matches!(e, NexuraError::Capability { .. }), "{e:?}");
        assert!(m.requests().is_empty());
    }

    #[tokio::test]
    async fn upsert_merges_duplicates_in_batches() {
        let (s, m) = store(secret().with_batch_size(2));
        let mut meta = serde_json::Map::new();
        meta.insert("lang".into(), json!("en"));
        let recs = vec![
            VectorRecord::new("doc/1", vec![1.0, 0.0]).with_text("hello").with_metadata(meta),
            VectorRecord::new("ünï 2", vec![0.0, 1.0]),
            VectorRecord::new("c", vec![0.5, 0.5]),
        ];
        m.push(MockResponse::text(201, "")).push(MockResponse::text(201, ""));
        assert_eq!(s.upsert("docs", recs).await.unwrap(), 3);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, Method::Post);
        assert_eq!(reqs[0].url, format!("{URL}/rest/v1/docs?on_conflict=id"));
        assert_eq!(reqs[0].header_value("prefer"), Some("resolution=merge-duplicates,return=minimal"));
        assert_eq!(reqs[0].header_value("content-type"), Some("application/json"));
        assert_eq!(
            reqs[0].json_body().unwrap(),
            json!([
                {"id": "doc/1", "embedding": [1.0, 0.0], "text": "hello", "metadata": {"lang": "en"}},
                {"id": "ünï 2", "embedding": [0.0, 1.0], "text": null, "metadata": {}}
            ])
        );
        assert_eq!(reqs[1].json_body().unwrap().as_array().unwrap().len(), 1);
        assert_eq!(s.upsert("docs", vec![]).await.unwrap(), 0);
        assert_eq!(m.requests().len(), 2);
    }

    #[tokio::test]
    async fn upsert_and_search_check_known_dimensions_locally() {
        let (s, m) = store(secret());
        m.push(empty()).push(MockResponse::json(200, json!([])));
        s.ensure_collection(&CollectionConfig::new("docs", 2)).await.unwrap();
        let n = m.requests().len();
        let e = s.upsert("docs", vec![VectorRecord::new("x", vec![1.0, 2.0, 3.0])]).await.unwrap_err();
        assert!(matches!(e, NexuraError::DimensionMismatch { expected: 2, actual: 3 }), "{e:?}");
        assert!(matches!(s.upsert("docs", vec![VectorRecord::new("", vec![1.0, 2.0])]).await.unwrap_err(), NexuraError::Validation(_)));
        assert!(matches!(s.search("docs", &VectorSearchQuery::new(vec![1.0], 3)).await.unwrap_err(), NexuraError::DimensionMismatch { .. }));
        assert!(matches!(s.search("docs", &VectorSearchQuery::new(vec![f32::NAN, 1.0], 3)).await.unwrap_err(), NexuraError::Validation(_)));
        assert!(s.search("docs", &VectorSearchQuery::new(vec![1.0, 1.0], 0)).await.unwrap().is_empty());
        let bad = VectorSearchQuery::new(vec![1.0, 1.0], 3).with_filter(Filter::eq("a b", 1));
        assert!(matches!(s.search("docs", &bad).await.unwrap_err(), NexuraError::Validation(_)));
        assert_eq!(m.requests().len(), n, "validation happens before any request");
    }

    #[tokio::test]
    async fn search_calls_the_match_function_with_filter_and_limit() {
        let (s, m) = store(secret());
        m.push(MockResponse::json(
            200,
            json!([
                {"id": "b", "text": null, "metadata": {"lang": "en"}, "score": 0.5},
                {"id": "a", "text": "hello", "metadata": {}, "score": 0.9},
                {"id": "c", "text": "x", "metadata": {}, "score": 0.1}
            ]),
        ));
        let mut q = VectorSearchQuery::new(vec![1.0, 0.5], 3).with_filter(Filter::eq("lang", "en"));
        q.min_score = Some(0.3);
        let hits = s.search("docs", &q).await.unwrap();
        assert_eq!(hits.iter().map(|h| h.record.id.as_str()).collect::<Vec<_>>(), ["a", "b"], "sorted, min_score applied");
        assert_eq!(hits[0].record.text.as_deref(), Some("hello"));
        assert!((hits[0].score - 0.9).abs() < 1e-6);
        let r = m.last_request().unwrap();
        assert_eq!(r.method, Method::Post);
        let (path, query) = parts(&r);
        assert_eq!(path, "rpc/match_docs");
        assert_eq!(
            query,
            vec![pair("select", "id,text,metadata,score"), pair("limit", "3"), pair("and", "(metadata->>lang.eq.\"en\")")]
        );
        assert_eq!(r.json_body().unwrap(), json!({"query_embedding": [1.0, 0.5]}));
        assert!(!r.url.contains('"') && !r.url.contains('>'), "query values are percent-encoded: {}", r.url);
    }

    #[tokio::test]
    async fn search_include_vectors_parses_pgvector_text() {
        let (s, m) = store(secret());
        m.push(MockResponse::json(200, json!([{"id": "a", "text": null, "metadata": {}, "score": 1.0, "embedding": "[0.5,0.25]"}])));
        let mut q = VectorSearchQuery::new(vec![1.0, 0.0], 5);
        q.include_vectors = true;
        let hits = s.search("docs", &q).await.unwrap();
        assert_eq!(hits[0].record.vector, vec![0.5, 0.25]);
        assert_eq!(parts(&m.last_request().unwrap()).1[0], pair("select", "id,text,metadata,score,embedding"));
    }

    #[tokio::test]
    async fn get_orders_by_request_and_quotes_ids() {
        let (s, m) = store(secret());
        m.push(MockResponse::json(
            200,
            json!([
                {"id": "b\"q", "text": "tb", "metadata": {"x": 1}, "embedding": "[0,1]"},
                {"id": "a", "text": null, "metadata": null, "embedding": [1, 0]}
            ]),
        ));
        let ids = vec!["a".to_string(), "missing".to_string(), "b\"q".to_string()];
        let got = s.get("docs", &ids).await.unwrap();
        assert_eq!(got.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["a", "b\"q"]);
        assert_eq!(got[0].vector, vec![1.0, 0.0]);
        assert!(got[0].metadata.is_empty());
        let r = m.last_request().unwrap();
        assert_eq!(r.method, Method::Get);
        let (path, q) = parts(&r);
        assert_eq!(path, "docs");
        assert_eq!(q, vec![pair("select", "id,text,metadata,embedding"), pair("id", "in.(\"a\",\"missing\",\"b\\\"q\")")]);
        assert!(s.get("docs", &[]).await.unwrap().is_empty());
        assert_eq!(m.requests().len(), 1);
    }

    #[tokio::test]
    async fn get_and_delete_chunk_long_id_lists() {
        let (s, m) = store(secret());
        let ids: Vec<String> = (0..250).map(|i| format!("id{i}")).collect();
        m.push(MockResponse::json(200, json!([]))).push(MockResponse::json(200, json!([]))).push(MockResponse::json(200, json!([])));
        assert!(s.get("docs", &ids).await.unwrap().is_empty());
        assert_eq!(m.requests().len(), 3);
        for _ in 0..3 {
            m.push(MockResponse::json(200, json!([{"id": "x"}])));
        }
        assert_eq!(s.delete("docs", &ids).await.unwrap(), 3);
    }

    #[tokio::test]
    async fn delete_counts_returned_rows() {
        let (s, m) = store(secret());
        m.push(MockResponse::json(200, json!([{"id": "a"}])));
        assert_eq!(s.delete("docs", &["a".to_string(), "never".to_string()]).await.unwrap(), 1);
        let r = m.last_request().unwrap();
        assert_eq!(r.method, Method::Delete);
        assert_eq!(r.header_value("prefer"), Some("return=representation"));
        assert_eq!(r.header_value("content-profile"), None);
        let (path, q) = parts(&r);
        assert_eq!(path, "docs");
        assert_eq!(q, vec![pair("select", "id"), pair("id", "in.(\"a\",\"never\")")]);
        assert_eq!(s.delete("docs", &[]).await.unwrap(), 0);
        assert_eq!(m.requests().len(), 1);
    }

    #[tokio::test]
    async fn count_reads_content_range() {
        let (s, m) = store(secret());
        m.push(MockResponse::text(206, "").with_header("content-range", "0-24/3573"));
        assert_eq!(s.count("docs", None).await.unwrap(), 3573);
        let r = m.last_request().unwrap();
        assert_eq!(r.method, Method::Head);
        assert_eq!(r.header_value("prefer"), Some("count=exact"));
        assert_eq!(r.url, format!("{URL}/rest/v1/docs?select=id"));
        m.push(MockResponse::text(200, "").with_header("Content-Range", "*/0"));
        let f = Filter::Gt { field: "year".into(), value: 2020.0 };
        assert_eq!(s.count("docs", Some(&f)).await.unwrap(), 0);
        let (_, q) = parts(&m.last_request().unwrap());
        assert_eq!(q, vec![pair("select", "id"), pair("and", "(metadata->year.gt.2020.0,metadata->year.lt.false)")]);
        m.push(MockResponse::text(200, ""));
        assert!(matches!(s.count("docs", None).await.unwrap_err(), NexuraError::ProviderResponse { .. }));
    }

    async fn run(s: &SupabaseStore) -> Result<Vec<VectorRecord>> {
        s.get("docs", &["a".to_string()]).await
    }

    #[tokio::test]
    async fn error_mapping_and_secret_redaction() {
        let (s, m) = store(secret());
        m.push(MockResponse::json(401, json!({"message": "Invalid API key sb_secret_abc"})));
        let e = run(&s).await.unwrap_err();
        assert!(matches!(e, NexuraError::ProviderAuth { .. }) && !e.to_string().contains("sb_secret_abc"), "{e}");
        m.push(MockResponse::json(404, json!({"code": "PGRST205", "message": "missing"})));
        assert!(matches!(run(&s).await.unwrap_err(), NexuraError::NotFound(_)));
        m.push(MockResponse::json(409, json!({"code": "23505", "message": "dup"})));
        assert!(matches!(run(&s).await.unwrap_err(), NexuraError::Conflict(_)));
        m.push(MockResponse::json(429, json!({"message": "slow"})));
        assert!(matches!(run(&s).await.unwrap_err(), NexuraError::ProviderRateLimited { .. }));
        m.push(MockResponse::json(400, json!({"code": "22P02", "message": "bad input"})));
        assert!(matches!(run(&s).await.unwrap_err(), NexuraError::ProviderClient { status: 400, code: Some(c), .. } if c == "22P02"));
        m.push(MockResponse::json(500, json!({"message": "boom"})));
        assert!(matches!(run(&s).await.unwrap_err(), NexuraError::ProviderServer { status: 500, .. }));
        m.push(MockResponse::json(200, json!({"not": "an array"})));
        assert!(matches!(run(&s).await.unwrap_err(), NexuraError::ProviderResponse { .. }));
    }

    #[tokio::test]
    async fn dimension_errors_from_upsert_are_mapped() {
        let (s, m) = store(secret());
        m.push(MockResponse::json(400, json!({"code": "22000", "message": "expected 3 dimensions, not 2"})));
        let e = s.upsert("docs", vec![VectorRecord::new("a", vec![1.0, 2.0])]).await.unwrap_err();
        assert!(matches!(e, NexuraError::DimensionMismatch { expected: 3, actual: 2 }), "{e:?}");
    }
}
