//! The [`VectorStore`] implementation executing the pure SQL from [`crate::sql`] via `sqlx`.
//!
//! Storage layout (Nexura spec 02 section 10 / 05 section C2, adapted to one table per
//! collection): a registry table (`name`, `table_name`, `dimensions`, `metric`) and, per
//! collection, `id text PRIMARY KEY, embedding vector(dims), text text, metadata jsonb,
//! created_at timestamptz`. Dimension checks use the registry, so they hold across processes.
//! No ANN index is created unless [`IndexKind`](crate::IndexKind) is configured (Nexura's Python
//! adapter creates none: exact sequential scan).

use async_trait::async_trait;
use nexura_core::http::safe_error_snippet;
use nexura_core::vectorstore::validate_records;
use nexura_core::{
    CollectionConfig, DistanceMetric, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use sqlx::postgres::{PgPool, PgPoolOptions, PgRow};
use sqlx::{Executor, Row};
use tokio::sync::OnceCell;

use crate::config::PgVectorConfig;
use crate::sql::{self, RawRow, SqlParam, SqlQuery};

const PROVIDER: &str = "pgvector";
/// Fixed advisory-lock key serialising `ensure_collection` DDL across processes.
const ENSURE_LOCK_KEY: &str = "nexura_pgvector_ensure_collection";

#[derive(Debug, Clone)]
struct CollInfo {
    table: String,
    dims: usize,
    metric: DistanceMetric,
}

/// A [`VectorStore`] backed by PostgreSQL with the pgvector extension.
pub struct PgVectorStore {
    config: PgVectorConfig,
    pool: OnceCell<PgPool>,
}

impl std::fmt::Debug for PgVectorStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgVectorStore").field("config", &self.config).finish()
    }
}

/// Classify a database failure by SQLSTATE (pure, unit-tested).
pub(crate) fn classify(sqlstate: Option<&str>, message: &str, secrets: &[&str]) -> NexuraError {
    let shown = safe_error_snippet(message, secrets);
    match sqlstate {
        Some(c) if c.starts_with("28") => NexuraError::ProviderAuth { provider: PROVIDER.into(), message: shown },
        Some("42P01") => NexuraError::NotFound(shown),
        Some("42501") => NexuraError::ProviderAuth { provider: PROVIDER.into(), message: shown },
        Some("57014") => NexuraError::ProviderTimeout { provider: PROVIDER.into(), seconds: 0.0 },
        Some(c) => NexuraError::VectorStore(format!("postgres error {c}: {shown}")),
        None => NexuraError::VectorStore(shown),
    }
}

fn is_undefined_table(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.code().as_deref() == Some("42P01"))
}

impl PgVectorStore {
    /// Store connecting lazily (on first use) with `config`.
    pub fn new(config: PgVectorConfig) -> Self {
        Self { config, pool: OnceCell::new() }
    }

    /// Store using `PGVECTOR_URL` / `DATABASE_URL`.
    pub fn from_env() -> Self {
        Self::new(PgVectorConfig::from_env())
    }

    /// Store over an existing pool (the configuration's URL is not used).
    pub fn with_pool(config: PgVectorConfig, pool: PgPool) -> Self {
        let cell = OnceCell::new();
        let _ = cell.set(pool);
        Self { config, pool: cell }
    }

    /// The configuration in use.
    pub fn config(&self) -> &PgVectorConfig {
        &self.config
    }

    fn err(&self, e: sqlx::Error) -> NexuraError {
        let secrets = [self.config.url.as_str()];
        match &e {
            sqlx::Error::Database(d) => classify(d.code().as_deref(), d.message(), &secrets),
            other => NexuraError::VectorStore(safe_error_snippet(&other.to_string(), &secrets)),
        }
    }

    async fn pool(&self) -> Result<&PgPool> {
        self.pool
            .get_or_try_init(|| async {
                PgPoolOptions::new().max_connections(self.config.max_connections).connect(&self.config.url).await.map_err(|e| self.err(e))
            })
            .await
    }

    fn bind<'q>(q: &'q SqlQuery) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
        let mut query = sqlx::query(&q.sql).persistent(false);
        for p in &q.params {
            query = match p {
                SqlParam::Text(s) => query.bind(s.as_str()),
                SqlParam::TextArray(a) => query.bind(a.as_slice()),
                SqlParam::Int(i) => query.bind(*i),
            };
        }
        query
    }

    async fn fetch(&self, q: &SqlQuery) -> Result<Vec<PgRow>> {
        let pool = self.pool().await?;
        Self::bind(q).fetch_all(pool).await.map_err(|e| self.err(e))
    }

    /// Look the collection up in the registry (`None` when unknown or no registry yet).
    async fn lookup_opt(&self, collection: &str) -> Result<Option<CollInfo>> {
        let q = sql::registry_select(&self.config.registry_table, collection)?;
        let pool = self.pool().await?;
        let row = match Self::bind(&q).fetch_optional(pool).await {
            Ok(r) => r,
            Err(e) if is_undefined_table(&e) => return Ok(None),
            Err(e) => return Err(self.err(e)),
        };
        row.map(|r| info_from_row(&r)).transpose()
    }

    async fn lookup(&self, collection: &str) -> Result<CollInfo> {
        self.lookup_opt(collection).await?.ok_or_else(|| NexuraError::NotFound(format!("collection '{collection}' does not exist")))
    }
}

fn info_from_row(r: &PgRow) -> Result<CollInfo> {
    let table: String = r.try_get("table_name").map_err(|e| NexuraError::VectorStore(e.to_string()))?;
    let dims: i32 = r.try_get("dimensions").map_err(|e| NexuraError::VectorStore(e.to_string()))?;
    let metric: String = r.try_get("metric").map_err(|e| NexuraError::VectorStore(e.to_string()))?;
    Ok(CollInfo { table, dims: usize::try_from(dims).unwrap_or(0), metric: sql::parse_metric(&metric)? })
}

fn raw_row(r: &PgRow, with_embedding: bool) -> Result<RawRow> {
    let e = |e: sqlx::Error| NexuraError::VectorStore(e.to_string());
    Ok(RawRow {
        id: r.try_get("id").map_err(e)?,
        text: r.try_get("text").map_err(e)?,
        metadata: r.try_get("metadata").map_err(e)?,
        embedding: if with_embedding { Some(r.try_get("embedding").map_err(e)?) } else { None },
    })
}

fn check_query_vector(v: &[f32]) -> Result<()> {
    if v.is_empty() || v.iter().any(|x| !x.is_finite()) {
        return Err(NexuraError::validation("query vector must be non-empty and finite"));
    }
    Ok(())
}

#[async_trait]
impl VectorStore for PgVectorStore {
    fn backend(&self) -> &'static str {
        "pgvector"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        if config.name.is_empty() {
            return Err(NexuraError::validation("collection name must not be empty"));
        }
        let table = sql::collection_table_name(&self.config.table_prefix, &config.name);
        // Validate everything pure before touching the database.
        let table_ddl = sql::create_table(&table, config.dimensions)?;
        let index_ddl = sql::create_index(&table, config.dimensions, config.metric, self.config.index)?;
        let registry_ddl = sql::create_registry(&self.config.registry_table)?;
        let select = sql::registry_select(&self.config.registry_table, &config.name)?;
        let insert = sql::registry_insert(&self.config.registry_table, &config.name, &table, config.dimensions, config.metric)?;

        let pool = self.pool().await?;
        let mut tx = pool.begin().await.map_err(|e| self.err(e))?;
        let run = |e| self.err(e);
        Self::bind(&sql::advisory_lock(ENSURE_LOCK_KEY)).execute(&mut *tx).await.map_err(run)?;
        tx.execute(sql::create_extension()).await.map_err(run)?;
        tx.execute(registry_ddl.as_str()).await.map_err(run)?;
        if let Some(row) = Self::bind(&select).fetch_optional(&mut *tx).await.map_err(run)? {
            let info = info_from_row(&row)?;
            if info.dims != config.dimensions {
                return Err(NexuraError::DimensionMismatch { expected: info.dims, actual: config.dimensions });
            }
            if info.metric != config.metric {
                return Err(NexuraError::validation(format!(
                    "collection '{}' exists with metric {:?}, requested {:?}",
                    config.name, info.metric, config.metric
                )));
            }
            return tx.commit().await.map_err(run);
        }
        tx.execute(table_ddl.as_str()).await.map_err(run)?;
        if let Some(ddl) = index_ddl {
            tx.execute(ddl.as_str()).await.map_err(run)?;
        }
        Self::bind(&insert).execute(&mut *tx).await.map_err(run)?;
        tx.commit().await.map_err(run)
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        let Some(info) = self.lookup_opt(name).await? else { return Ok(()) };
        let drop = sql::drop_table(&info.table)?;
        let del = sql::registry_delete(&self.config.registry_table, name)?;
        let pool = self.pool().await?;
        let mut tx = pool.begin().await.map_err(|e| self.err(e))?;
        tx.execute(drop.as_str()).await.map_err(|e| self.err(e))?;
        Self::bind(&del).execute(&mut *tx).await.map_err(|e| self.err(e))?;
        tx.commit().await.map_err(|e| self.err(e))
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        Ok(self.lookup_opt(name).await?.is_some())
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        validate_records(&records, None)?;
        if records.is_empty() {
            return Ok(0);
        }
        let info = self.lookup(collection).await?;
        validate_records(&records, Some(info.dims))?;
        let records = sql::dedup_last_wins(records);
        let queries = records.chunks(self.config.batch_size).map(|c| sql::upsert_batch(&info.table, c)).collect::<Result<Vec<_>>>()?;
        let pool = self.pool().await?;
        let mut tx = pool.begin().await.map_err(|e| self.err(e))?;
        for q in &queries {
            Self::bind(q).execute(&mut *tx).await.map_err(|e| self.err(e))?;
        }
        tx.commit().await.map_err(|e| self.err(e))?;
        Ok(records.len())
    }

    async fn search(&self, collection: &str, query: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        check_query_vector(&query.vector)?;
        let info = self.lookup(collection).await?;
        if query.vector.len() != info.dims {
            return Err(NexuraError::DimensionMismatch { expected: info.dims, actual: query.vector.len() });
        }
        let q = sql::search_query(&info.table, info.metric, query)?;
        if query.top_k == 0 {
            return Ok(vec![]);
        }
        let rows = self.fetch(&q).await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            let distance: f64 = r.try_get("distance").map_err(|e| NexuraError::VectorStore(e.to_string()))?;
            let score = sql::score_from_distance(info.metric, distance);
            if query.min_score.is_some_and(|m| score < m) {
                continue;
            }
            let record = sql::record_from_row(&raw_row(r, query.include_vectors)?)?;
            out.push(VectorSearchResult { record, score });
        }
        Ok(out)
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let info = self.lookup(collection).await?;
        let rows = self.fetch(&sql::get_query(&info.table, ids)?).await?;
        let records = rows.iter().map(|r| sql::record_from_row(&raw_row(r, true)?)).collect::<Result<Vec<_>>>()?;
        Ok(sql::order_records_by_ids(ids, records))
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let info = self.lookup(collection).await?;
        let q = sql::delete_query(&info.table, ids)?;
        let pool = self.pool().await?;
        let res = Self::bind(&q).execute(pool).await.map_err(|e| self.err(e))?;
        Ok(usize::try_from(res.rows_affected()).unwrap_or(usize::MAX))
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        let info = self.lookup(collection).await?;
        let q = sql::count_query(&info.table, filter)?;
        let rows = self.fetch(&q).await?;
        let n: i64 = rows.first().ok_or_else(|| NexuraError::VectorStore("count returned no row".into()))?.try_get(0).map_err(|e| NexuraError::VectorStore(e.to_string()))?;
        Ok(usize::try_from(n).unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn error_classification() {
        assert!(matches!(classify(Some("28P01"), "password authentication failed", &[]), NexuraError::ProviderAuth { .. }));
        assert!(matches!(classify(Some("42501"), "permission denied", &[]), NexuraError::ProviderAuth { .. }));
        assert!(matches!(classify(Some("42P01"), "relation does not exist", &[]), NexuraError::NotFound(_)));
        assert!(matches!(classify(Some("57014"), "canceled", &[]), NexuraError::ProviderTimeout { .. }));
        let e = classify(Some("XX000"), "boom postgres://u:pw@h/db", &["postgres://u:pw@h/db"]);
        assert!(!e.to_string().contains("pw@h"), "{e}");
        assert!(e.to_string().contains("XX000"));
        assert!(matches!(classify(None, "x", &[]), NexuraError::VectorStore(_)));
    }

    #[test]
    fn debug_masks_password() {
        let s = PgVectorStore::new(PgVectorConfig::new("postgres://u:hunter2@h/db"));
        assert!(!format!("{s:?}").contains("hunter2"));
        assert_eq!(s.backend(), "pgvector");
    }

    // Validation happens before any connection attempt, so these run without a server
    // (the URL points at a closed port; reaching the network would fail differently).
    fn offline() -> PgVectorStore {
        PgVectorStore::new(PgVectorConfig::new("postgres://u:p@127.0.0.1:1/none"))
    }

    #[tokio::test]
    async fn ensure_collection_validates_offline() {
        let s = offline();
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("", 3)).await, Err(NexuraError::Validation(_))));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("c", 0)).await, Err(NexuraError::Validation(_))));
        let hnsw = PgVectorStore::new(PgVectorConfig::new("postgres://u:p@127.0.0.1:1/none").with_index(crate::IndexKind::hnsw()));
        assert!(matches!(hnsw.ensure_collection(&CollectionConfig::new("c", 5000)).await, Err(NexuraError::Validation(_))));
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
    }

    /// Needs a live PostgreSQL with the pgvector extension available:
    /// `NEXURA_TEST_POSTGRES_URL=postgres://user:pass@host/db cargo test -p nexura-pgvector -- --ignored`.
    #[tokio::test]
    #[ignore = "requires a live PostgreSQL with pgvector"]
    async fn live_conformance() {
        let Some(url) = std::env::var("NEXURA_TEST_POSTGRES_URL").ok().filter(|v| !v.trim().is_empty()) else {
            eprintln!("NEXURA_TEST_POSTGRES_URL not set; skipping");
            return;
        };
        nexura_vectorstores::conformance::run_conformance(Arc::new(PgVectorStore::new(PgVectorConfig::new(url)))).await.unwrap();
    }

    /// Same suite with an HNSW index on every collection.
    #[tokio::test]
    #[ignore = "requires a live PostgreSQL with pgvector"]
    async fn live_conformance_hnsw() {
        let Some(url) = std::env::var("NEXURA_TEST_POSTGRES_URL").ok().filter(|v| !v.trim().is_empty()) else {
            eprintln!("NEXURA_TEST_POSTGRES_URL not set; skipping");
            return;
        };
        let cfg = PgVectorConfig::new(url).with_index(crate::IndexKind::hnsw());
        nexura_vectorstores::conformance::run_conformance(Arc::new(PgVectorStore::new(cfg))).await.unwrap();
    }
}
