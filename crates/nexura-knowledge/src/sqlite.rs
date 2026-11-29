//! SQLite FTS5 full-text index (schema from the Nexura `hk_fts` table, plus a
//! `generation_id` column so index generations can coexist).

use std::str::FromStr;

use async_trait::async_trait;
use nexura_core::Result;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};

use crate::fulltext::{storage_err, FtsRow, FullTextIndex, IndexScope, KeywordHit};
use crate::search::fts_expression;

/// DDL of the FTS5 table. Unindexed columns carry the scope; `unicode61` tokenizer.
pub const FTS_DDL: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS hk_fts USING fts5(text, chunk_id UNINDEXED, document_id UNINDEXED, \
workspace_id UNINDEXED, collection_id UNINDEXED, generation_id UNINDEXED, tokenize='unicode61')";

/// FTS5 index over a SQLite database (file or in-memory). Ranking uses `bm25(hk_fts)`.
#[derive(Clone)]
pub struct SqliteFtsIndex {
    pool: SqlitePool,
}

impl SqliteFtsIndex {
    /// Open (creating if needed) a database file.
    pub async fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let opts = SqliteConnectOptions::new().filename(path).create_if_missing(true);
        Self::with_options(opts, 4).await
    }

    /// A private in-memory database (single connection, kept alive for the pool's lifetime).
    pub async fn in_memory() -> Result<Self> {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:").map_err(storage_err)?;
        Self::with_options(opts, 1).await
    }

    async fn with_options(opts: SqliteConnectOptions, max_connections: u32) -> Result<Self> {
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(opts)
            .await
            .map_err(storage_err)?;
        sqlx::query(FTS_DDL).execute(&pool).await.map_err(storage_err)?;
        Ok(Self { pool })
    }

    /// Wrap an existing pool (creates the table when missing).
    pub async fn from_pool(pool: SqlitePool) -> Result<Self> {
        sqlx::query(FTS_DDL).execute(&pool).await.map_err(storage_err)?;
        Ok(Self { pool })
    }
}

async fn insert_rows(tx: &mut sqlx::SqliteConnection, scope: &IndexScope, rows: &[FtsRow]) -> Result<()> {
    for r in rows {
        sqlx::query("INSERT INTO hk_fts(text, chunk_id, document_id, workspace_id, collection_id, generation_id) VALUES (?1,?2,?3,?4,?5,?6)")
            .bind(&r.text)
            .bind(&r.chunk_id)
            .bind(&r.document_id)
            .bind(&scope.workspace_id)
            .bind(&scope.collection_id)
            .bind(&scope.generation_id)
            .execute(&mut *tx)
            .await
            .map_err(storage_err)?;
    }
    Ok(())
}

#[async_trait]
impl FullTextIndex for SqliteFtsIndex {
    fn backend(&self) -> &'static str {
        "sqlite-fts5"
    }

    async fn replace_document(&self, scope: &IndexScope, document_id: &str, rows: Vec<FtsRow>) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(storage_err)?;
        sqlx::query("DELETE FROM hk_fts WHERE workspace_id = ?1 AND collection_id = ?2 AND generation_id = ?3 AND document_id = ?4")
            .bind(&scope.workspace_id)
            .bind(&scope.collection_id)
            .bind(&scope.generation_id)
            .bind(document_id)
            .execute(&mut *tx)
            .await
            .map_err(storage_err)?;
        insert_rows(&mut tx, scope, &rows).await?;
        tx.commit().await.map_err(storage_err)
    }

    async fn delete_document(&self, scope: &IndexScope, document_id: &str) -> Result<usize> {
        let r = sqlx::query("DELETE FROM hk_fts WHERE workspace_id = ?1 AND collection_id = ?2 AND generation_id = ?3 AND document_id = ?4")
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
        let r = sqlx::query("DELETE FROM hk_fts WHERE workspace_id = ?1 AND collection_id = ?2 AND generation_id = ?3")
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
        let rows = sqlx::query(
            "SELECT chunk_id, bm25(hk_fts) AS score FROM hk_fts WHERE hk_fts MATCH ?1 AND workspace_id = ?2 AND collection_id = ?3 \
             AND generation_id = ?4 ORDER BY bm25(hk_fts), rowid LIMIT ?5",
        )
        .bind(fts_expression(terms))
        .bind(&scope.workspace_id)
        .bind(&scope.collection_id)
        .bind(&scope.generation_id)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(storage_err)?;
        rows.iter()
            .map(|r| {
                Ok(KeywordHit {
                    chunk_id: r.try_get::<String, _>("chunk_id").map_err(storage_err)?,
                    // FTS5 bm25() is negative and lower is better.
                    score: -r.try_get::<f64, _>("score").map_err(storage_err)?,
                })
            })
            .collect()
    }

    async fn count(&self, scope: &IndexScope) -> Result<usize> {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM hk_fts WHERE workspace_id = ?1 AND collection_id = ?2 AND generation_id = ?3")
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

    fn row(id: &str, doc: &str, text: &str) -> FtsRow {
        FtsRow { chunk_id: id.into(), document_id: doc.into(), text: text.into() }
    }

    fn t(s: &str) -> Vec<String> {
        crate::extract_query_terms(s)
    }

    #[tokio::test]
    async fn bm25_ranking_on_in_memory_database() {
        let idx = SqliteFtsIndex::in_memory().await.unwrap();
        let s = IndexScope::new("w", "c", "g1");
        idx.replace_document(
            &s,
            "d1",
            vec![
                row("short", "d1", "tokio runtime"),
                row("long", "d1", "tokio is an asynchronous runtime with many other words padding the passage out to a much longer length overall"),
                row("none", "d1", "completely unrelated sentence about cooking"),
                row("dense", "d1", "tokio tokio tokio runtime runtime"),
            ],
        )
        .await
        .unwrap();
        let hits = idx.search(&s, &t("tokio runtime"), 10).await.unwrap();
        let order: Vec<_> = hits.iter().map(|h| h.chunk_id.as_str()).collect();
        assert_eq!(order.len(), 3);
        assert!(!order.contains(&"none"));
        // the long passage is penalised by length normalisation
        assert_eq!(order[2], "long");
        assert!(hits[0].score >= hits[1].score && hits[1].score >= hits[2].score);
        assert!(hits.iter().all(|h| h.score > 0.0));
        assert_eq!(idx.search(&s, &t("tokio"), 1).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn rare_terms_outrank_common_terms() {
        let idx = SqliteFtsIndex::in_memory().await.unwrap();
        let s = IndexScope::new("w", "c", "g");
        let mut rows = vec![row("rare", "d", "the zygote divides")];
        for i in 0..6 {
            rows.push(row(&format!("c{i}"), "d", "the cat and the dog and the bird"));
        }
        idx.replace_document(&s, "d", rows).await.unwrap();
        let hits = idx.search(&s, &t("the zygote"), 10).await.unwrap();
        assert_eq!(hits[0].chunk_id, "rare");
    }

    #[tokio::test]
    async fn query_syntax_cannot_escape_and_scopes_isolate() {
        let idx = SqliteFtsIndex::in_memory().await.unwrap();
        let s1 = IndexScope::new("w", "c", "g1");
        let s2 = IndexScope::new("w", "c", "g2");
        let s3 = IndexScope::new("w", "other", "g1");
        idx.replace_document(&s1, "d", vec![row("a", "d", "alpha beta")]).await.unwrap();
        idx.replace_document(&s2, "d", vec![row("b", "d", "alpha gamma")]).await.unwrap();
        idx.replace_document(&s3, "d", vec![row("c", "d", "alpha delta")]).await.unwrap();
        // FTS operators / quotes in the user query are neutralised by term extraction + quoting.
        let nasty = t("alpha\" OR NOT * ) (");
        assert!(idx.search(&s1, &nasty, 10).await.is_ok());
        assert_eq!(idx.search(&s1, &t("alpha"), 10).await.unwrap().len(), 1);
        assert_eq!(idx.search(&s1, &t("gamma"), 10).await.unwrap().len(), 0);
        assert_eq!(idx.search(&s2, &t("gamma"), 10).await.unwrap()[0].chunk_id, "b");
        assert_eq!(idx.search(&s3, &t("delta"), 10).await.unwrap()[0].chunk_id, "c");
        // a term that is itself a quote-laden string is quoted safely
        let raw = vec!["a\"b".to_string()];
        assert!(idx.search(&s1, &raw, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn replace_delete_and_count() {
        let idx = SqliteFtsIndex::in_memory().await.unwrap();
        let s = IndexScope::new("w", "c", "g");
        idx.replace_document(&s, "d1", vec![row("a", "d1", "one"), row("b", "d1", "two")]).await.unwrap();
        idx.replace_document(&s, "d2", vec![row("c", "d2", "three")]).await.unwrap();
        assert_eq!(idx.count(&s).await.unwrap(), 3);
        idx.replace_document(&s, "d1", vec![row("a2", "d1", "uno")]).await.unwrap();
        assert_eq!(idx.count(&s).await.unwrap(), 2);
        assert!(idx.search(&s, &t("one"), 5).await.unwrap().is_empty());
        assert_eq!(idx.search(&s, &t("uno"), 5).await.unwrap()[0].chunk_id, "a2");
        assert_eq!(idx.delete_document(&s, "d2").await.unwrap(), 1);
        assert_eq!(idx.delete_scope(&s).await.unwrap(), 1);
        assert_eq!(idx.count(&s).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn unicode_text_is_searchable_and_file_database_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fts.db");
        let s = IndexScope::new("w", "c", "g");
        {
            let idx = SqliteFtsIndex::open(&path).await.unwrap();
            idx.replace_document(&s, "d", vec![row("u", "d", "Café Müller visits München")]).await.unwrap();
        }
        let idx = SqliteFtsIndex::open(&path).await.unwrap();
        // unicode61 folds case and diacritics
        assert_eq!(idx.search(&s, &t("MUNCHEN cafe"), 5).await.unwrap()[0].chunk_id, "u");
    }
}
