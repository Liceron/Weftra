//! Postgres `tsvector` full-text index: pure SQL builders plus a `sqlx` implementation.
//!
//! Ranking follows the Nexura Postgres hybrid index: every query term becomes
//! `phraseto_tsquery('simple', term)`; a chunk scores the sum over the terms it matches of
//! `ln(1 + (N - df + 0.5) / (df + 0.5)) * ts_rank_cd(fts, term_query, 1)` where `N` is the chunk
//! count of the scope and `df` the term's document frequency; ties break on insertion order.
//!
//! Not exercised against a live server in the default test run: see the `#[ignore]`d test that
//! reads `NEXURA_TEST_POSTGRES_URL`.

use async_trait::async_trait;
use nexura_core::Result;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

use crate::fulltext::{storage_err, FtsRow, FullTextIndex, IndexScope, KeywordHit};

/// Table holding indexed chunks.
pub const TABLE: &str = "hk_fts_chunks";
/// `ts_rank_cd` normalisation option (1 = divide by `1 + log(document length)`).
pub const RANK_NORMALIZATION: i32 = 1;
/// Most distinct terms a query may use.
pub const MAX_KEYWORD_TERMS: usize = 32;

/// DDL statements, to run in order (all idempotent).
pub fn schema_statements() -> Vec<&'static str> {
    vec![
        "CREATE TABLE IF NOT EXISTS hk_fts_chunks (\
            seq BIGINT GENERATED ALWAYS AS IDENTITY, \
            workspace_id TEXT NOT NULL, \
            collection_id TEXT NOT NULL, \
            generation_id TEXT NOT NULL, \
            chunk_id TEXT NOT NULL, \
            document_id TEXT NOT NULL, \
            text TEXT NOT NULL, \
            fts tsvector NOT NULL, \
            PRIMARY KEY (workspace_id, collection_id, generation_id, chunk_id))",
        "CREATE INDEX IF NOT EXISTS hk_fts_chunks_gin ON hk_fts_chunks USING gin (fts)",
        "CREATE INDEX IF NOT EXISTS hk_fts_chunks_doc ON hk_fts_chunks (workspace_id, collection_id, generation_id, document_id)",
    ]
}

/// Upsert one chunk. `$1` workspace, `$2` collection, `$3` generation, `$4` chunk id,
/// `$5` document id, `$6` text.
pub fn upsert_chunk_sql() -> &'static str {
    "INSERT INTO hk_fts_chunks (workspace_id, collection_id, generation_id, chunk_id, document_id, text, fts) \
     VALUES ($1, $2, $3, $4, $5, $6::text, to_tsvector('simple', $6::text)) \
     ON CONFLICT (workspace_id, collection_id, generation_id, chunk_id) \
     DO UPDATE SET document_id = EXCLUDED.document_id, text = EXCLUDED.text, fts = EXCLUDED.fts"
}

/// Delete one document. `$1..$3` scope, `$4` document id.
pub fn delete_document_sql() -> &'static str {
    "DELETE FROM hk_fts_chunks WHERE workspace_id = $1 AND collection_id = $2 AND generation_id = $3 AND document_id = $4"
}

/// Delete a scope. `$1..$3` scope.
pub fn delete_scope_sql() -> &'static str {
    "DELETE FROM hk_fts_chunks WHERE workspace_id = $1 AND collection_id = $2 AND generation_id = $3"
}

/// Count a scope. `$1..$3` scope.
pub fn count_sql() -> &'static str {
    "SELECT count(*) FROM hk_fts_chunks WHERE workspace_id = $1 AND collection_id = $2 AND generation_id = $3"
}

/// Keyword ranking. `$1..$3` scope, `$4` `text[]` of terms, `$5` limit. Returns
/// `(chunk_id text, score float8)` best first; terms never enter the SQL text.
pub fn keyword_sql() -> String {
    format!(
        "WITH q AS (\
            SELECT phraseto_tsquery('simple', u.t) AS tq \
            FROM unnest($4::text[]) WITH ORDINALITY AS u(t, i) WHERE u.i <= {MAX_KEYWORD_TERMS}), \
         terms AS (SELECT tq FROM q WHERE numnode(tq) > 0), \
         scope AS (\
            SELECT count(*)::float8 AS n FROM hk_fts_chunks \
            WHERE workspace_id = $1 AND collection_id = $2 AND generation_id = $3), \
         weighted AS (\
            SELECT t.tq, ln(1 + (s.n - d.df + 0.5) / (d.df + 0.5)) AS idf \
            FROM terms t CROSS JOIN scope s \
            CROSS JOIN LATERAL (\
                SELECT count(*)::float8 AS df FROM hk_fts_chunks c \
                WHERE c.workspace_id = $1 AND c.collection_id = $2 AND c.generation_id = $3 AND c.fts @@ t.tq) d \
            WHERE d.df > 0) \
         SELECT c.chunk_id, \
                (SELECT sum(w.idf * ts_rank_cd(c.fts, w.tq, {RANK_NORMALIZATION})) FROM weighted w WHERE c.fts @@ w.tq)::float8 AS score \
         FROM hk_fts_chunks c \
         WHERE c.workspace_id = $1 AND c.collection_id = $2 AND c.generation_id = $3 \
           AND EXISTS (SELECT 1 FROM weighted w WHERE c.fts @@ w.tq) \
         ORDER BY score DESC, c.seq LIMIT $5"
    )
}

/// Postgres full-text index.
#[derive(Clone)]
pub struct PgFullTextIndex {
    pool: PgPool,
}

impl PgFullTextIndex {
    /// Connect to `url` and create the schema.
    pub async fn connect(url: &str) -> Result<Self> {
        let pool = PgPoolOptions::new().max_connections(4).connect(url).await.map_err(storage_err)?;
        Self::from_pool(pool).await
    }

    /// Wrap an existing pool and create the schema.
    pub async fn from_pool(pool: PgPool) -> Result<Self> {
        for stmt in schema_statements() {
            sqlx::query(stmt).execute(&pool).await.map_err(storage_err)?;
        }
        Ok(Self { pool })
    }
}

#[async_trait]
impl FullTextIndex for PgFullTextIndex {
    fn backend(&self) -> &'static str {
        "postgres-tsvector"
    }

    async fn replace_document(&self, scope: &IndexScope, document_id: &str, rows: Vec<FtsRow>) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(storage_err)?;
        sqlx::query(delete_document_sql())
            .bind(&scope.workspace_id)
            .bind(&scope.collection_id)
            .bind(&scope.generation_id)
            .bind(document_id)
            .execute(&mut *tx)
            .await
            .map_err(storage_err)?;
        for r in &rows {
            sqlx::query(upsert_chunk_sql())
                .bind(&scope.workspace_id)
                .bind(&scope.collection_id)
                .bind(&scope.generation_id)
                .bind(&r.chunk_id)
                .bind(&r.document_id)
                .bind(&r.text)
                .execute(&mut *tx)
                .await
                .map_err(storage_err)?;
        }
        tx.commit().await.map_err(storage_err)
    }

    async fn delete_document(&self, scope: &IndexScope, document_id: &str) -> Result<usize> {
        let r = sqlx::query(delete_document_sql())
            .bind(&scope.workspace_id)
            .bind(&scope.collection_id)
            .bind(&scope.generation_id)
            .bind(document_id)
            .execute(&self.pool)
            .await
            .map_err(storage_err)?;
        Ok(r.rows_affected() as usize)
    }

    async fn delete_scope(&self, scope: &IndexScope) -> Result<usize> {
        let r = sqlx::query(delete_scope_sql())
            .bind(&scope.workspace_id)
            .bind(&scope.collection_id)
            .bind(&scope.generation_id)
            .execute(&self.pool)
            .await
            .map_err(storage_err)?;
        Ok(r.rows_affected() as usize)
    }

    async fn search(&self, scope: &IndexScope, terms: &[String], limit: usize) -> Result<Vec<KeywordHit>> {
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let rows: Vec<(String, Option<f64>)> = sqlx::query_as(&keyword_sql())
            .bind(&scope.workspace_id)
            .bind(&scope.collection_id)
            .bind(&scope.generation_id)
            .bind(terms.to_vec())
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(storage_err)?;
        Ok(rows.into_iter().map(|(chunk_id, s)| KeywordHit { chunk_id, score: s.unwrap_or(0.0) }).collect())
    }

    async fn count(&self, scope: &IndexScope) -> Result<usize> {
        let n: i64 = sqlx::query_scalar(count_sql())
            .bind(&scope.workspace_id)
            .bind(&scope.collection_id)
            .bind(&scope.generation_id)
            .fetch_one(&self.pool)
            .await
            .map_err(storage_err)?;
        Ok(n as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn max_placeholder(sql: &str) -> usize {
        (1..=9).rev().find(|n| sql.contains(&format!("${n}"))).unwrap_or(0)
    }

    #[test]
    fn schema_has_gin_index_and_scope_key() {
        let ddl = schema_statements().join("\n");
        assert!(ddl.contains("fts tsvector NOT NULL"));
        assert!(ddl.contains("USING gin (fts)"));
        assert!(ddl.contains("PRIMARY KEY (workspace_id, collection_id, generation_id, chunk_id)"));
        assert!(ddl.contains("GENERATED ALWAYS AS IDENTITY"));
        assert!(schema_statements().iter().all(|s| s.contains("IF NOT EXISTS")));
    }

    #[test]
    fn dml_statements_use_bind_parameters_only() {
        assert_eq!(max_placeholder(upsert_chunk_sql()), 6);
        assert!(upsert_chunk_sql().contains("to_tsvector('simple', $6::text)"));
        assert!(upsert_chunk_sql().contains("ON CONFLICT (workspace_id, collection_id, generation_id, chunk_id) DO UPDATE"));
        assert_eq!(max_placeholder(delete_document_sql()), 4);
        assert_eq!(max_placeholder(delete_scope_sql()), 3);
        assert_eq!(max_placeholder(count_sql()), 3);
    }

    #[test]
    fn keyword_sql_formula_and_params() {
        let sql = keyword_sql();
        assert_eq!(max_placeholder(&sql), 5);
        assert!(sql.contains("phraseto_tsquery('simple', u.t)"));
        assert!(sql.contains("ln(1 + (s.n - d.df + 0.5) / (d.df + 0.5))"));
        assert!(sql.contains("ts_rank_cd(c.fts, w.tq, 1)"));
        assert!(sql.contains("ORDER BY score DESC, c.seq LIMIT $5"));
        assert!(sql.contains("unnest($4::text[])"));
        assert!(sql.contains(&format!("u.i <= {MAX_KEYWORD_TERMS}")));
        // every statement scopes by workspace, collection and generation
        assert!(sql.matches("generation_id = $3").count() >= 3);
    }

    /// Live round-trip. Run with
    /// `NEXURA_TEST_POSTGRES_URL=postgres://... cargo test -p nexura-knowledge -- --ignored postgres`.
    #[tokio::test]
    #[ignore = "requires NEXURA_TEST_POSTGRES_URL"]
    async fn live_postgres_round_trip() {
        let url = std::env::var("NEXURA_TEST_POSTGRES_URL").expect("NEXURA_TEST_POSTGRES_URL");
        let idx = PgFullTextIndex::connect(&url).await.unwrap();
        let scope = IndexScope::new("w-live", "c-live", format!("g-{}", uuid::Uuid::new_v4()));
        let rows = vec![
            FtsRow { chunk_id: "a".into(), document_id: "d".into(), text: "the zygote divides".into() },
            FtsRow { chunk_id: "b".into(), document_id: "d".into(), text: "the cat and the dog".into() },
            FtsRow { chunk_id: "c".into(), document_id: "d".into(), text: "the bird and the cat".into() },
        ];
        idx.replace_document(&scope, "d", rows).await.unwrap();
        assert_eq!(idx.count(&scope).await.unwrap(), 3);
        let hits = idx.search(&scope, &["the".to_string(), "zygote".to_string()], 10).await.unwrap();
        assert_eq!(hits[0].chunk_id, "a");
        assert_eq!(idx.delete_scope(&scope).await.unwrap(), 3);
    }
}
