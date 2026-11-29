//! The [`VectorStore`] implementation executing the pure CQL from [`crate::cql`] via `scylla`.
//!
//! Storage layout: one table per collection in a configurable keyspace,
//! `id text PRIMARY KEY, embedding vector<float, N>, text text, metadata_json text,
//! meta map<text, text>`, with a SAI ANN index (similarity function from the metric) and a SAI
//! `ENTRIES(meta)` index. The table comment (`nexura:v1:dims=N:metric=...`) records the shape, so
//! dimension/metric checks work across processes without a registry table.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::TryStreamExt;
use nexura_core::http::safe_error_snippet;
use nexura_core::vectorstore::validate_records;
use nexura_core::{
    CollectionConfig, DistanceMetric, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use scylla::client::session::Session;
use scylla::client::session_builder::SessionBuilder;
use scylla::errors::{DbError, ExecutionError, RequestAttemptError};
use scylla::frame::types::Consistency;
use scylla::response::query_result::QueryResult;
use scylla::serialize::value::SerializeValue;
use scylla::serialize::writers::{CellWriter, WrittenCellProof};
use scylla::serialize::SerializationError;
use scylla::statement::prepared::PreparedStatement;
use scylla::frame::response::result::ColumnType;
use tokio::sync::OnceCell;

use crate::config::{CassandraConfig, ConsistencyLevel};
use crate::cql::{self, CqlParam, CqlQuery, RawRow};
use crate::filter::{plan_filter, FilterPlan};

const PROVIDER: &str = "cassandra";
/// Ids per `IN ?` statement.
const ID_CHUNK: usize = 100;
/// Page size of table scans.
const SCAN_PAGE: i32 = 500;

#[derive(Debug, Clone, Copy)]
struct CollInfo {
    dims: usize,
    metric: DistanceMetric,
}

/// Coarse failure class of a driver error (kept separate from the driver types so the mapping to
/// [`NexuraError`] is unit-testable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrKind {
    Auth,
    Timeout,
    Invalid,
    Other,
}

/// Map a failure class to a [`NexuraError`], never leaking `secrets` (passwords).
pub(crate) fn classify(kind: ErrKind, message: &str, secrets: &[&str]) -> NexuraError {
    let shown = safe_error_snippet(message, secrets);
    match kind {
        ErrKind::Auth => NexuraError::ProviderAuth { provider: PROVIDER.into(), message: shown },
        ErrKind::Timeout => NexuraError::ProviderTimeout { provider: PROVIDER.into(), seconds: 0.0 },
        ErrKind::Invalid => NexuraError::VectorStore(format!("cassandra rejected the request: {shown}")),
        ErrKind::Other => NexuraError::VectorStore(shown),
    }
}

fn kind_of_db(db: &DbError) -> ErrKind {
    match db {
        DbError::AuthenticationError | DbError::Unauthorized => ErrKind::Auth,
        DbError::ReadTimeout { .. } | DbError::WriteTimeout { .. } => ErrKind::Timeout,
        DbError::Invalid | DbError::SyntaxError | DbError::ConfigError => ErrKind::Invalid,
        _ => ErrKind::Other,
    }
}

fn kind_of_exec(e: &ExecutionError) -> ErrKind {
    match e {
        ExecutionError::LastAttemptError(RequestAttemptError::DbError(db, _)) => kind_of_db(db),
        ExecutionError::RequestTimeout(_) => ErrKind::Timeout,
        _ => ErrKind::Other,
    }
}

fn kind_of_text(msg: &str) -> ErrKind {
    let l = msg.to_ascii_lowercase();
    if l.contains("authenticat") || l.contains("bad credentials") || l.contains("unauthorized") {
        ErrKind::Auth
    } else {
        ErrKind::Other
    }
}

impl SerializeValue for CqlParam {
    fn serialize<'b>(&self, typ: &ColumnType, writer: CellWriter<'b>) -> std::result::Result<WrittenCellProof<'b>, SerializationError> {
        match self {
            CqlParam::Text(s) => s.serialize(typ, writer),
            CqlParam::OptText(s) => s.serialize(typ, writer),
            CqlParam::TextList(l) => l.serialize(typ, writer),
            CqlParam::Vector(v) => v.serialize(typ, writer),
            CqlParam::TextMap(m) => m.serialize(typ, writer),
        }
    }
}

/// Dispatch of the three row shapes read from the server.
type ScanRow = (String, Option<String>, Option<String>);
type FullRow = (String, Option<Vec<f32>>, Option<String>, Option<String>);
type AnnRow = (String, Option<String>, Option<String>, f32);
type AnnVecRow = (String, Option<String>, Option<String>, f32, Option<Vec<f32>>);

/// A [`VectorStore`] backed by Apache Cassandra 5 vector search (SAI).
pub struct CassandraStore {
    config: CassandraConfig,
    session: OnceCell<Session>,
    prepared: Mutex<HashMap<String, PreparedStatement>>,
}

impl std::fmt::Debug for CassandraStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CassandraStore").field("config", &self.config).finish()
    }
}

fn consistency(c: ConsistencyLevel) -> Consistency {
    match c {
        ConsistencyLevel::One => Consistency::One,
        ConsistencyLevel::LocalOne => Consistency::LocalOne,
        ConsistencyLevel::Quorum => Consistency::Quorum,
        ConsistencyLevel::LocalQuorum => Consistency::LocalQuorum,
        ConsistencyLevel::All => Consistency::All,
    }
}

impl CassandraStore {
    /// Store connecting lazily (on first use) with `config`.
    pub fn new(config: CassandraConfig) -> Self {
        Self { config, session: OnceCell::new(), prepared: Mutex::new(HashMap::new()) }
    }

    /// Store using `CASSANDRA_*` environment variables.
    pub fn from_env() -> Self {
        Self::new(CassandraConfig::from_env())
    }

    /// The configuration in use.
    pub fn config(&self) -> &CassandraConfig {
        &self.config
    }

    fn exec_err(&self, e: &ExecutionError) -> NexuraError {
        classify(kind_of_exec(e), &e.to_string(), &self.config.secrets())
    }

    fn other_err(&self, e: &dyn std::fmt::Display) -> NexuraError {
        classify(ErrKind::Other, &e.to_string(), &self.config.secrets())
    }

    async fn session(&self) -> Result<&Session> {
        self.session
            .get_or_try_init(|| async {
                let mut b = SessionBuilder::new().known_nodes(&self.config.contact_points).connection_timeout(self.config.connect_timeout);
                if let (Some(u), Some(p)) = (&self.config.username, &self.config.password) {
                    b = b.user(u, p);
                }
                b.build().await.map_err(|e| {
                    let msg = e.to_string();
                    classify(kind_of_text(&msg), &msg, &self.config.secrets())
                })
            })
            .await
    }

    async fn prepare(&self, cql: &str, ann: bool) -> Result<PreparedStatement> {
        let cached = self.prepared.lock().unwrap_or_else(|p| p.into_inner()).get(cql).cloned();
        let mut stmt = match cached {
            Some(s) => s,
            None => {
                let s = self.session().await?.prepare(cql.to_string()).await.map_err(|e| self.other_err(&e))?;
                self.prepared.lock().unwrap_or_else(|p| p.into_inner()).insert(cql.to_string(), s.clone());
                s
            }
        };
        // ANN queries only accept ONE / LOCAL_ONE (Cassandra 5 SAI limitation).
        stmt.set_consistency(if ann { Consistency::LocalOne } else { consistency(self.config.consistency) });
        stmt.set_request_timeout(Some(self.config.request_timeout));
        Ok(stmt)
    }

    async fn run(&self, q: &CqlQuery, ann: bool) -> Result<QueryResult> {
        let stmt = self.prepare(&q.cql, ann).await?;
        self.session().await?.execute_unpaged(&stmt, &q.params).await.map_err(|e| self.exec_err(&e))
    }

    async fn ddl(&self, cql: &str) -> Result<()> {
        let session = self.session().await?;
        session.query_unpaged(cql.to_string(), ()).await.map(|_| ()).map_err(|e| self.exec_err(&e))
    }

    /// Stream a table scan, failing once more than `limit` rows are produced.
    async fn scan<T>(&self, q: &CqlQuery, limit: usize) -> Result<Vec<T>>
    where
        T: for<'f, 'm> scylla::deserialize::row::DeserializeRow<'f, 'm> + Send + 'static,
    {
        let mut stmt = self.prepare(&q.cql, false).await?;
        stmt.set_page_size(SCAN_PAGE);
        let pager = self.session().await?.execute_iter(stmt, &q.params).await.map_err(|e| self.other_err(&e))?;
        let mut rows = pager.rows_stream::<T>().map_err(|e| self.other_err(&e))?;
        let mut out = Vec::new();
        while let Some(row) = rows.try_next().await.map_err(|e| self.other_err(&e))? {
            if out.len() >= limit {
                return Err(NexuraError::validation(format!(
                    "filter is not expressible in Cassandra SAI and the collection has more than {limit} rows (client_side_scan_limit)"
                )));
            }
            out.push(row);
        }
        Ok(out)
    }

    async fn lookup_opt(&self, collection: &str) -> Result<Option<(String, CollInfo)>> {
        let table = cql::collection_table_name(&self.config.table_prefix, collection);
        let res = self.run(&cql::select_comment(&self.config.keyspace, &table), false).await?;
        let rows = res.into_rows_result().map_err(|e| self.other_err(&e))?;
        let first = rows.maybe_first_row::<(Option<String>,)>().map_err(|e| self.other_err(&e))?;
        let Some((comment,)) = first else { return Ok(None) };
        let (dims, metric) = cql::parse_comment(&comment.unwrap_or_default())?;
        Ok(Some((table, CollInfo { dims, metric })))
    }

    async fn lookup(&self, collection: &str) -> Result<(String, CollInfo)> {
        self.lookup_opt(collection).await?.ok_or_else(|| NexuraError::NotFound(format!("collection '{collection}' does not exist")))
    }

    /// Plan for an optional filter: `Ok(Ok(conds))` is SAI pushdown, `Ok(Err(f))` needs the
    /// client-side fallback for filter `f` (already checked to be enabled).
    fn plan<'f>(&self, filter: Option<&'f Filter>) -> Result<std::result::Result<Vec<(String, String)>, &'f Filter>> {
        let Some(f) = filter else { return Ok(Ok(vec![])) };
        match plan_filter(f)? {
            FilterPlan::Pushdown(c) => Ok(Ok(c)),
            FilterPlan::Unsupported(reason) if self.config.client_side_scan_limit == 0 => Err(NexuraError::validation(format!(
                "cassandra filter not supported: {reason}. Supported: eq on top-level string/number/bool metadata keys combined with and; \
                 enable CassandraConfig::with_client_side_scan_limit for exact (bounded-scan) evaluation of other filters"
            ))),
            FilterPlan::Unsupported(_) => Ok(Err(f)),
        }
    }
}

fn check_query_vector(v: &[f32]) -> Result<()> {
    if v.is_empty() || v.iter().any(|x| !x.is_finite()) {
        return Err(NexuraError::validation("query vector must be non-empty and finite"));
    }
    Ok(())
}

fn matches_filter(f: &Filter, metadata_json: &Option<String>, id: &str) -> Result<bool> {
    let row = RawRow { id: id.to_string(), text: None, metadata_json: metadata_json.clone(), embedding: None };
    Ok(f.matches(&cql::record_from_row(&row)?.metadata))
}

#[async_trait]
impl VectorStore for CassandraStore {
    fn backend(&self) -> &'static str {
        "cassandra"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        if config.name.is_empty() {
            return Err(NexuraError::validation("collection name must not be empty"));
        }
        let table = cql::collection_table_name(&self.config.table_prefix, &config.name);
        let ks = &self.config.keyspace;
        // Build and validate every statement before touching the network.
        let keyspace_ddl = cql::create_keyspace(ks, self.config.replication_factor)?;
        let table_ddl = cql::create_table(ks, &table, config.dimensions, config.metric)?;
        let ann_ddl = cql::create_ann_index(ks, &table, config.metric)?;
        let meta_ddl = cql::create_meta_index(ks, &table)?;

        if let Some((_, info)) = self.lookup_opt(&config.name).await? {
            if info.dims != config.dimensions {
                return Err(NexuraError::DimensionMismatch { expected: info.dims, actual: config.dimensions });
            }
            if info.metric != config.metric {
                return Err(NexuraError::validation(format!("collection '{}' exists with metric {:?}, requested {:?}", config.name, info.metric, config.metric)));
            }
            return Ok(());
        }
        if self.config.create_keyspace {
            self.ddl(&keyspace_ddl).await?;
        }
        self.ddl(&table_ddl).await?;
        self.ddl(&ann_ddl).await?;
        self.ddl(&meta_ddl).await
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        let Some((table, _)) = self.lookup_opt(name).await? else { return Ok(()) };
        self.ddl(&cql::drop_table(&self.config.keyspace, &table)?).await
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        Ok(self.lookup_opt(name).await?.is_some())
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        validate_records(&records, None)?;
        if records.is_empty() {
            return Ok(0);
        }
        let (table, info) = self.lookup(collection).await?;
        validate_records(&records, Some(info.dims))?;
        for r in &records {
            cql::check_vector(info.metric, &r.vector)?;
        }
        let records = cql::dedup_last_wins(records);
        let queries = records.iter().map(|r| cql::insert_record(&self.config.keyspace, &table, r)).collect::<Result<Vec<_>>>()?;
        for batch in queries.chunks(self.config.write_concurrency) {
            futures::future::try_join_all(batch.iter().map(|q| self.run(q, false))).await?;
        }
        Ok(records.len())
    }

    async fn search(&self, collection: &str, query: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        check_query_vector(&query.vector)?;
        let (table, info) = self.lookup(collection).await?;
        if query.vector.len() != info.dims {
            return Err(NexuraError::DimensionMismatch { expected: info.dims, actual: query.vector.len() });
        }
        cql::check_vector(info.metric, &query.vector)?;
        let plan = self.plan(query.filter.as_ref())?;
        if query.top_k == 0 {
            return Ok(vec![]);
        }
        let mut out = match plan {
            Ok(conds) => self.ann_search(&table, info.metric, query, &conds).await?,
            Err(filter) => self.scan_search(&table, info.metric, query, filter).await?,
        };
        out.retain(|r| query.min_score.is_none_or(|m| r.score >= m));
        Ok(out)
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let (table, _) = self.lookup(collection).await?;
        let mut records = Vec::new();
        for chunk in ids.chunks(ID_CHUNK) {
            let res = self.run(&cql::get_query(&self.config.keyspace, &table, chunk)?, false).await?;
            let rows = res.into_rows_result().map_err(|e| self.other_err(&e))?;
            for row in rows.rows::<FullRow>().map_err(|e| self.other_err(&e))? {
                let (id, embedding, text, metadata_json) = row.map_err(|e| self.other_err(&e))?;
                records.push(cql::record_from_row(&RawRow { id, text, metadata_json, embedding })?);
            }
        }
        Ok(cql::order_records_by_ids(ids, records))
    }

    /// Cassandra does not report whether a row existed, so this returns `ids.len()`.
    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let (table, _) = self.lookup(collection).await?;
        for chunk in ids.chunks(ID_CHUNK) {
            self.run(&cql::delete_query(&self.config.keyspace, &table, chunk)?, false).await?;
        }
        Ok(ids.len())
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        let plan = self.plan(filter)?;
        let (table, _) = self.lookup(collection).await?;
        match plan {
            Ok(conds) => {
                let res = self.run(&cql::count_query(&self.config.keyspace, &table, &conds)?, false).await?;
                let rows = res.into_rows_result().map_err(|e| self.other_err(&e))?;
                let (n,) = rows.first_row::<(i64,)>().map_err(|e| self.other_err(&e))?;
                Ok(usize::try_from(n).unwrap_or(0))
            }
            Err(f) => {
                let q = cql::scan_query(&self.config.keyspace, &table, false)?;
                let rows = self.scan::<ScanRow>(&q, self.config.client_side_scan_limit).await?;
                let mut n = 0;
                for (id, _, md) in &rows {
                    if matches_filter(f, md, id)? {
                        n += 1;
                    }
                }
                Ok(n)
            }
        }
    }
}

impl CassandraStore {
    /// Server-side ANN (optionally restricted by SAI equality conditions).
    async fn ann_search(&self, table: &str, metric: DistanceMetric, query: &VectorSearchQuery, conds: &[(String, String)]) -> Result<Vec<VectorSearchResult>> {
        let q = cql::ann_query(&self.config.keyspace, table, metric, query, conds)?;
        let res = self.run(&q, true).await?;
        let rows = res.into_rows_result().map_err(|e| self.other_err(&e))?;
        let mut out = Vec::new();
        if query.include_vectors {
            for row in rows.rows::<AnnVecRow>().map_err(|e| self.other_err(&e))? {
                let (id, text, metadata_json, sim, embedding) = row.map_err(|e| self.other_err(&e))?;
                let record = cql::record_from_row(&RawRow { id, text, metadata_json, embedding })?;
                out.push(VectorSearchResult { record, score: cql::score_from_similarity(metric, sim) });
            }
        } else {
            for row in rows.rows::<AnnRow>().map_err(|e| self.other_err(&e))? {
                let (id, text, metadata_json, sim) = row.map_err(|e| self.other_err(&e))?;
                let record = cql::record_from_row(&RawRow { id, text, metadata_json, embedding: None })?;
                out.push(VectorSearchResult { record, score: cql::score_from_similarity(metric, sim) });
            }
        }
        // The server orders by approximate similarity; present exact descending scores.
        out.sort_by(|a, b| b.score.total_cmp(&a.score));
        Ok(out)
    }

    /// Exact client-side evaluation over a bounded scan (opt-in fallback).
    async fn scan_search(&self, table: &str, metric: DistanceMetric, query: &VectorSearchQuery, filter: &Filter) -> Result<Vec<VectorSearchResult>> {
        let q = cql::scan_query(&self.config.keyspace, table, true)?;
        let rows = self.scan::<FullRow>(&q, self.config.client_side_scan_limit).await?;
        let mut out = Vec::new();
        for (id, embedding, text, metadata_json) in rows {
            if !matches_filter(filter, &metadata_json, &id)? {
                continue;
            }
            let embedding = embedding.unwrap_or_default();
            let score = metric.score(&query.vector, &embedding);
            let mut record = cql::record_from_row(&RawRow { id, text, metadata_json, embedding: Some(embedding) })?;
            if !query.include_vectors {
                record.vector = Vec::new();
            }
            out.push(VectorSearchResult { record, score });
        }
        out.sort_by(|a, b| b.score.total_cmp(&a.score));
        out.truncate(query.top_k);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexura_vectorstores::conformance::{run_conformance_with, ConformanceOptions};
    use std::sync::Arc;

    #[test]
    fn error_classification() {
        assert!(matches!(classify(ErrKind::Auth, "Authentication failed", &[]), NexuraError::ProviderAuth { .. }));
        assert!(matches!(classify(ErrKind::Timeout, "t", &[]), NexuraError::ProviderTimeout { .. }));
        assert!(matches!(classify(ErrKind::Invalid, "bad", &[]), NexuraError::VectorStore(m) if m.contains("rejected")));
        let e = classify(ErrKind::Other, "boom password=hunter2", &["hunter2"]);
        assert!(!e.to_string().contains("hunter2"), "{e}");
        assert_eq!(kind_of_db(&DbError::Unauthorized), ErrKind::Auth);
        assert_eq!(kind_of_db(&DbError::AuthenticationError), ErrKind::Auth);
        assert_eq!(kind_of_db(&DbError::SyntaxError), ErrKind::Invalid);
        assert_eq!(kind_of_db(&DbError::Overloaded), ErrKind::Other);
        assert_eq!(kind_of_text("Authentication error: bad credentials"), ErrKind::Auth);
        assert_eq!(kind_of_text("connection refused"), ErrKind::Other);
    }

    #[test]
    fn debug_masks_password() {
        let s = CassandraStore::new(CassandraConfig::default().with_credentials("u", "hunter2"));
        assert!(!format!("{s:?}").contains("hunter2"));
        assert_eq!(s.backend(), "cassandra");
    }

    // Validation happens before any connection attempt, so these run without a server.
    fn offline() -> CassandraStore {
        CassandraStore::new(CassandraConfig::new(["127.0.0.1:1"]))
    }

    #[test]
    fn plan_is_strict_by_default_and_fallback_is_opt_in() {
        let strict = offline();
        let f = Filter::Ne { field: "a".into(), value: serde_json::json!(1) };
        assert!(matches!(strict.plan(Some(&f)), Err(NexuraError::Validation(m)) if m.contains("ne is not supported")));
        assert!(matches!(strict.plan(Some(&Filter::eq("a", 1))), Ok(Ok(c)) if c == vec![("a".to_string(), "n:1".to_string())]));
        assert!(matches!(strict.plan(None), Ok(Ok(c)) if c.is_empty()));
        assert!(matches!(strict.plan(Some(&Filter::eq("", 1))), Err(NexuraError::Validation(_))));
        let lax = CassandraStore::new(CassandraConfig::default().with_client_side_scan_limit(10));
        assert!(matches!(lax.plan(Some(&f)), Ok(Err(_))));
    }

    #[tokio::test]
    async fn ensure_collection_validates_offline() {
        let s = offline();
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("", 3)).await, Err(NexuraError::Validation(_))));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("c", 0)).await, Err(NexuraError::Validation(_))));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("c", 100_000)).await, Err(NexuraError::Validation(_))));
    }

    #[tokio::test]
    async fn upsert_and_search_validate_offline() {
        let s = offline();
        assert_eq!(s.upsert("c", vec![]).await.unwrap(), 0);
        assert!(matches!(s.upsert("c", vec![VectorRecord::new("", vec![1.0])]).await, Err(NexuraError::Validation(_))));
        assert!(matches!(s.upsert("c", vec![VectorRecord::new("a", vec![f32::NAN])]).await, Err(NexuraError::Validation(_))));
        assert!(matches!(s.search("c", &VectorSearchQuery::new(vec![], 3)).await, Err(NexuraError::Validation(_))));
        assert_eq!(s.get("c", &[]).await.unwrap(), vec![]);
        assert_eq!(s.delete("c", &[]).await.unwrap(), 0);
        // an unsupported filter fails before any network access in strict mode
        let q = VectorSearchQuery::new(vec![1.0], 3).with_filter(Filter::Exists { field: "a".into() });
        // lookup comes first, so an unreachable server is a VectorStore error, not Validation:
        assert!(s.search("c", &q).await.is_err());
        assert!(matches!(s.count("c", Some(&Filter::Exists { field: "a".into() })).await, Err(NexuraError::Validation(_))));
    }

    fn live_config() -> Option<CassandraConfig> {
        let points = std::env::var("NEXURA_TEST_CASSANDRA").ok().filter(|v| !v.trim().is_empty());
        let Some(points) = points else {
            eprintln!("NEXURA_TEST_CASSANDRA not set (e.g. 127.0.0.1:59042); skipping");
            return None;
        };
        let ks = format!("nx_test_{}", uuid_suffix());
        Some(CassandraConfig::new(points.split(',')).with_keyspace(ks))
    }

    fn uuid_suffix() -> String {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        format!("{:x}", n & 0xffff_ffff_ffff)
    }

    /// Strict mode: pushdown-able filters only. The conformance cases that need other filter
    /// operators are covered by `live_conformance_client_side_filters`.
    #[tokio::test]
    #[ignore = "requires a live Cassandra 5 (NEXURA_TEST_CASSANDRA=127.0.0.1:59042)"]
    async fn live_strict_filters() {
        let Some(cfg) = live_config() else { return };
        let s = CassandraStore::new(cfg);
        let name = format!("strict_{}", uuid_suffix());
        s.ensure_collection(&CollectionConfig::new(&name, 2)).await.unwrap();
        let res = async {
            let m = |v: serde_json::Value| v.as_object().unwrap().clone();
            s.upsert(
                &name,
                vec![
                    VectorRecord::new("r1", vec![1.0, 0.0]).with_metadata(m(serde_json::json!({"lang": "en", "year": 2020, "yr": "2020"}))),
                    VectorRecord::new("r2", vec![0.9, 0.1]).with_metadata(m(serde_json::json!({"lang": "fr", "year": 2021}))),
                    VectorRecord::new("r3", vec![0.5, 0.5]).with_metadata(m(serde_json::json!({"lang": "en", "year": 2021}))),
                ],
            )
            .await?;
            let ids = |r: Vec<VectorSearchResult>| r.into_iter().map(|x| x.record.id).collect::<Vec<_>>();
            let q = |f: Filter| VectorSearchQuery::new(vec![1.0, 0.1], 10).with_filter(f);
            assert_eq!(ids(s.search(&name, &q(Filter::eq("lang", "en"))).await?), ["r1", "r3"]);
            assert_eq!(ids(s.search(&name, &q(Filter::and(vec![Filter::eq("lang", "en"), Filter::eq("year", 2021)]))).await?), ["r3"]);
            // type tags: the string "2020" is not the number 2020
            assert_eq!(ids(s.search(&name, &q(Filter::eq("yr", 2020))).await?), Vec::<String>::new());
            assert_eq!(ids(s.search(&name, &q(Filter::eq("yr", "2020"))).await?), ["r1"]);
            assert_eq!(s.count(&name, Some(&Filter::eq("year", 2021))).await?, 2);
            for bad in [Filter::Ne { field: "lang".into(), value: serde_json::json!("en") }, Filter::or(vec![Filter::eq("lang", "en")]), Filter::eq("a.b", 1)] {
                assert!(matches!(s.search(&name, &q(bad.clone())).await, Err(NexuraError::Validation(_))), "{bad:?}");
                assert!(matches!(s.count(&name, Some(&bad)).await, Err(NexuraError::Validation(_))), "{bad:?}");
            }
            Ok::<(), NexuraError>(())
        }
        .await;
        let _ = s.delete_collection(&name).await;
        res.unwrap();
    }

    /// Full conformance with the exact client-side fallback enabled. Nested paths, `exists`,
    /// metadata `contains` and null values are exercised too (the fallback evaluates them
    /// exactly), so every capability flag stays at its default of `true`.
    #[tokio::test]
    #[ignore = "requires a live Cassandra 5 (NEXURA_TEST_CASSANDRA=127.0.0.1:59042)"]
    async fn live_conformance_client_side_filters() {
        let Some(cfg) = live_config() else { return };
        let store = Arc::new(CassandraStore::new(cfg.with_client_side_scan_limit(10_000)));
        let r = run_conformance_with(store.clone(), ConformanceOptions::default()).await;
        let _ = store.ddl(&format!("DROP KEYSPACE IF EXISTS \"{}\"", store.config().keyspace)).await;
        r.unwrap();
    }
}
