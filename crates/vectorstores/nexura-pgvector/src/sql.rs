//! Pure SQL construction and result parsing for pgvector.
//!
//! Nothing here touches a database: functions return [`SqlQuery`] values (SQL text plus ordered
//! bind parameters) that the store executes. All user-controlled data travels as bind
//! parameters; the only interpolated identifiers are generated table names made of `[a-z0-9_]`
//! and always double-quoted.
//!
//! Reference: pgvector README <https://github.com/pgvector/pgvector> (operators `<->` L2,
//! `<#>` negative inner product, `<=>` cosine distance; `vector_{l2,ip,cosine}_ops`; HNSW and
//! IVFFlat `CREATE INDEX`), and Nexura's Python adapter `nexura_postgres/pgvector.py`
//! (`1.0 - (v <=> q)`, `-(v <#> q)`, `1.0/(1.0+(v <-> q))`).

use nexura_core::{DistanceMetric, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::config::{sanitize_ident, IndexKind};
use crate::filter::to_sql_filter;

/// Largest dimensionality a pgvector `vector` column supports.
pub const MAX_DIMENSIONS: usize = 16_000;
/// Largest dimensionality pgvector can index with HNSW / IVFFlat.
pub const MAX_INDEXED_DIMENSIONS: usize = 2_000;

/// A bind parameter. Text parameters are cast in SQL (`$n::vector`, `$n::jsonb`, ...).
#[derive(Debug, Clone, PartialEq)]
pub enum SqlParam {
    /// `text`.
    Text(String),
    /// `text[]`.
    TextArray(Vec<String>),
    /// `int8`.
    Int(i64),
}

/// SQL text with `$n` placeholders and its ordered parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlQuery {
    /// Statement text.
    pub sql: String,
    /// Parameters in placeholder order.
    pub params: Vec<SqlParam>,
}

impl SqlQuery {
    fn new(sql: impl Into<String>, params: Vec<SqlParam>) -> Self {
        Self { sql: sql.into(), params }
    }
}

/// Double-quote a Postgres identifier (embedded quotes doubled; NUL rejected).
pub fn quote_ident(ident: &str) -> Result<String> {
    if ident.is_empty() || ident.contains('\0') {
        return Err(NexuraError::validation("invalid SQL identifier"));
    }
    Ok(format!("\"{}\"", ident.replace('"', "\"\"")))
}

/// Deterministic, injection-proof table name for a collection: `<prefix><sanitized name up to 40
/// chars>_<first 8 hex chars of sha256(name)>`. The hash keeps names that sanitize identically
/// (`a-b` / `a_b`) apart. Always `<= 63` bytes for prefixes up to 14 chars.
pub fn collection_table_name(prefix: &str, collection: &str) -> String {
    let digest = Sha256::digest(collection.as_bytes());
    let hash = hex::encode(&digest[..4]);
    let base: String = sanitize_ident(collection).chars().take(40).collect();
    let mut name = format!("{prefix}{base}_{hash}");
    name.truncate(58);
    name
}

fn ann_index_name(table: &str) -> String {
    format!("{table}_ann")
}

/// Text form of a vector: `[1,2.5,3]`.
pub fn vector_literal(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 8 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&x.to_string());
    }
    s.push(']');
    s
}

/// Parse pgvector's text output (`[1,2,3]`).
pub fn parse_vector_literal(s: &str) -> Result<Vec<f32>> {
    let inner = s.trim().strip_prefix('[').and_then(|r| r.strip_suffix(']')).ok_or_else(|| NexuraError::VectorStore(format!("unexpected vector text '{}'", s.chars().take(40).collect::<String>())))?;
    if inner.trim().is_empty() {
        return Ok(vec![]);
    }
    inner.split(',').map(|p| p.trim().parse::<f32>().map_err(|e| NexuraError::VectorStore(format!("bad vector component '{p}': {e}")))).collect()
}

/// Operator for ORDER BY / distance for a metric.
fn operator(metric: DistanceMetric) -> &'static str {
    match metric {
        DistanceMetric::Cosine => "<=>",
        DistanceMetric::Dot => "<#>",
        DistanceMetric::Euclidean => "<->",
    }
}

fn opclass(metric: DistanceMetric) -> &'static str {
    match metric {
        DistanceMetric::Cosine => "vector_cosine_ops",
        DistanceMetric::Dot => "vector_ip_ops",
        DistanceMetric::Euclidean => "vector_l2_ops",
    }
}

/// Name stored in the registry.
pub(crate) fn metric_name(m: DistanceMetric) -> &'static str {
    match m {
        DistanceMetric::Cosine => "cosine",
        DistanceMetric::Dot => "dot",
        DistanceMetric::Euclidean => "euclidean",
    }
}

pub(crate) fn parse_metric(s: &str) -> Result<DistanceMetric> {
    match s {
        "cosine" => Ok(DistanceMetric::Cosine),
        "dot" => Ok(DistanceMetric::Dot),
        "euclidean" => Ok(DistanceMetric::Euclidean),
        other => Err(NexuraError::VectorStore(format!("registry holds unknown metric '{other}'"))),
    }
}

/// Convert pgvector's distance (the value of `<=>`, `<#>` or `<->`) to a higher-is-better score
/// matching [`DistanceMetric::score`]: cosine `1 - d`, dot `-d` (pgvector returns the *negative*
/// inner product), euclidean `1 / (1 + d)`. NaN (cosine of a zero vector) scores `0`.
pub fn score_from_distance(metric: DistanceMetric, d: f64) -> f32 {
    if d.is_nan() {
        return 0.0;
    }
    match metric {
        DistanceMetric::Cosine => (1.0 - d) as f32,
        DistanceMetric::Dot => (-d) as f32,
        DistanceMetric::Euclidean => (1.0 / (1.0 + d)) as f32,
    }
}

// ---------------------------------------------------------------------------------------------
// DDL
// ---------------------------------------------------------------------------------------------

/// `CREATE EXTENSION IF NOT EXISTS vector`.
pub fn create_extension() -> &'static str {
    "CREATE EXTENSION IF NOT EXISTS vector"
}

/// Registry table DDL: one row per collection storing table name, dimensions and metric.
pub fn create_registry(registry: &str) -> Result<String> {
    Ok(format!(
        "CREATE TABLE IF NOT EXISTS {} (name text PRIMARY KEY, table_name text NOT NULL, dimensions integer NOT NULL, \
         metric text NOT NULL, created_at timestamptz NOT NULL DEFAULT now())",
        quote_ident(registry)?
    ))
}

/// Serialise concurrent `ensure_collection` calls for the same collection (transaction scoped).
pub fn advisory_lock(collection: &str) -> SqlQuery {
    SqlQuery::new("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))", vec![SqlParam::Text(collection.into())])
}

/// Look a collection up in the registry.
pub fn registry_select(registry: &str, collection: &str) -> Result<SqlQuery> {
    Ok(SqlQuery::new(
        format!("SELECT table_name, dimensions, metric FROM {} WHERE name = $1", quote_ident(registry)?),
        vec![SqlParam::Text(collection.into())],
    ))
}

/// Register a collection.
pub fn registry_insert(registry: &str, collection: &str, table: &str, dims: usize, metric: DistanceMetric) -> Result<SqlQuery> {
    Ok(SqlQuery::new(
        format!("INSERT INTO {} (name, table_name, dimensions, metric) VALUES ($1, $2, $3::int4, $4)", quote_ident(registry)?),
        vec![
            SqlParam::Text(collection.into()),
            SqlParam::Text(table.into()),
            SqlParam::Text(dims.to_string()),
            SqlParam::Text(metric_name(metric).into()),
        ],
    ))
}

/// Remove a collection from the registry.
pub fn registry_delete(registry: &str, collection: &str) -> Result<SqlQuery> {
    Ok(SqlQuery::new(format!("DELETE FROM {} WHERE name = $1", quote_ident(registry)?), vec![SqlParam::Text(collection.into())]))
}

/// Collection table DDL: `id text PK, embedding vector(dims), text, metadata jsonb, created_at`.
pub fn create_table(table: &str, dims: usize) -> Result<String> {
    if dims == 0 || dims > MAX_DIMENSIONS {
        return Err(NexuraError::validation(format!("pgvector supports 1..={MAX_DIMENSIONS} dimensions, got {dims}")));
    }
    Ok(format!(
        "CREATE TABLE IF NOT EXISTS {} (id text PRIMARY KEY, embedding vector({dims}) NOT NULL, text text, \
         metadata jsonb NOT NULL DEFAULT '{{}}'::jsonb, created_at timestamptz NOT NULL DEFAULT now())",
        quote_ident(table)?
    ))
}

/// Optional ANN index DDL (`None` for [`IndexKind::None`]). HNSW / IVFFlat are limited to
/// [`MAX_INDEXED_DIMENSIONS`] dimensions by pgvector, reported here as a validation error.
pub fn create_index(table: &str, dims: usize, metric: DistanceMetric, kind: IndexKind) -> Result<Option<String>> {
    let with = match kind {
        IndexKind::None => return Ok(None),
        IndexKind::Hnsw { m, ef_construction } => {
            if !(2..=100).contains(&m) || !(4..=1000).contains(&ef_construction) || ef_construction < 2 * m {
                return Err(NexuraError::validation("HNSW needs 2 <= m <= 100, 4 <= ef_construction <= 1000 and ef_construction >= 2*m"));
            }
            format!("hnsw (embedding {}) WITH (m = {m}, ef_construction = {ef_construction})", opclass(metric))
        }
        IndexKind::IvfFlat { lists } => {
            if !(1..=32_768).contains(&lists) {
                return Err(NexuraError::validation("IVFFlat needs 1 <= lists <= 32768"));
            }
            format!("ivfflat (embedding {}) WITH (lists = {lists})", opclass(metric))
        }
    };
    if dims > MAX_INDEXED_DIMENSIONS {
        return Err(NexuraError::validation(format!("pgvector can index at most {MAX_INDEXED_DIMENSIONS} dimensions, got {dims}")));
    }
    Ok(Some(format!("CREATE INDEX IF NOT EXISTS {} ON {} USING {with}", quote_ident(&ann_index_name(table))?, quote_ident(table)?)))
}

/// `DROP TABLE IF EXISTS`.
pub fn drop_table(table: &str) -> Result<String> {
    Ok(format!("DROP TABLE IF EXISTS {}", quote_ident(table)?))
}

// ---------------------------------------------------------------------------------------------
// DML
// ---------------------------------------------------------------------------------------------

/// Drop duplicate ids (the last occurrence wins) keeping first-seen order.
pub fn dedup_last_wins(records: Vec<VectorRecord>) -> Vec<VectorRecord> {
    let mut idx: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut out: Vec<VectorRecord> = Vec::with_capacity(records.len());
    for r in records {
        match idx.get(&r.id) {
            Some(&i) => out[i] = r,
            None => {
                idx.insert(r.id.clone(), out.len());
                out.push(r);
            }
        }
    }
    out
}

/// Multi-row `INSERT ... ON CONFLICT (id) DO UPDATE` for already de-duplicated `records`
/// (`ON CONFLICT` cannot touch the same row twice in one statement). `created_at` is preserved
/// on update.
pub fn upsert_batch(table: &str, records: &[VectorRecord]) -> Result<SqlQuery> {
    if records.is_empty() {
        return Err(NexuraError::validation("upsert batch must not be empty"));
    }
    let mut params = Vec::with_capacity(records.len() * 4);
    let mut rows = Vec::with_capacity(records.len());
    for r in records {
        params.push(SqlParam::Text(r.id.clone()));
        let id = params.len();
        params.push(SqlParam::Text(vector_literal(&r.vector)));
        let v = params.len();
        // Records without text store SQL NULL (no parameter bound).
        let text = match &r.text {
            Some(t) => {
                params.push(SqlParam::Text(t.clone()));
                format!("${}::text", params.len())
            }
            None => "NULL::text".to_string(),
        };
        params.push(SqlParam::Text(Value::Object(r.metadata.clone()).to_string()));
        let m = params.len();
        rows.push(format!("(${id}, ${v}::vector, {text}, ${m}::jsonb)"));
    }
    Ok(SqlQuery::new(
        format!(
            "INSERT INTO {} (id, embedding, text, metadata) VALUES {} ON CONFLICT (id) DO UPDATE SET \
             embedding = EXCLUDED.embedding, text = EXCLUDED.text, metadata = EXCLUDED.metadata",
            quote_ident(table)?,
            rows.join(", ")
        ),
        params,
    ))
}

const SELECT_COLS: &str = "id, text, metadata::text AS metadata";

/// Top-k similarity search, ordered by the metric's distance operator (index friendly).
pub fn search_query(table: &str, metric: DistanceMetric, query: &VectorSearchQuery) -> Result<SqlQuery> {
    let mut params = vec![SqlParam::Text(vector_literal(&query.vector))];
    let filter_sql = match &query.filter {
        Some(f) => Some(to_sql_filter(f, &mut params)?),
        None => None,
    };
    let limit = i64::try_from(query.top_k).map_err(|_| NexuraError::validation("top_k too large"))?;
    params.push(SqlParam::Int(limit));
    let limit_ph = params.len();
    let op = operator(metric);
    let emb = if query.include_vectors { ", embedding::text AS embedding" } else { "" };
    let where_sql = filter_sql.map(|f| format!(" WHERE {f}")).unwrap_or_default();
    Ok(SqlQuery::new(
        format!(
            "SELECT {SELECT_COLS}{emb}, (embedding {op} $1::vector)::float8 AS distance FROM {}{where_sql} \
             ORDER BY embedding {op} $1::vector LIMIT ${limit_ph}",
            quote_ident(table)?
        ),
        params,
    ))
}

/// Fetch records by id (any order; see [`order_records_by_ids`]).
pub fn get_query(table: &str, ids: &[String]) -> Result<SqlQuery> {
    Ok(SqlQuery::new(
        format!("SELECT {SELECT_COLS}, embedding::text AS embedding FROM {} WHERE id = ANY($1::text[])", quote_ident(table)?),
        vec![SqlParam::TextArray(ids.to_vec())],
    ))
}

/// Delete by id.
pub fn delete_query(table: &str, ids: &[String]) -> Result<SqlQuery> {
    Ok(SqlQuery::new(format!("DELETE FROM {} WHERE id = ANY($1::text[])", quote_ident(table)?), vec![SqlParam::TextArray(ids.to_vec())]))
}

/// `SELECT count(*)` with an optional metadata filter.
pub fn count_query(table: &str, filter: Option<&Filter>) -> Result<SqlQuery> {
    let mut params = Vec::new();
    let where_sql = match filter {
        Some(f) => format!(" WHERE {}", to_sql_filter(f, &mut params)?),
        None => String::new(),
    };
    Ok(SqlQuery::new(format!("SELECT count(*)::int8 FROM {}{where_sql}", quote_ident(table)?), params))
}

// ---------------------------------------------------------------------------------------------
// Row parsing
// ---------------------------------------------------------------------------------------------

/// A result row as plain data.
#[derive(Debug, Clone, PartialEq)]
pub struct RawRow {
    /// `id` column.
    pub id: String,
    /// `text` column (`None` = SQL NULL).
    pub text: Option<String>,
    /// `metadata::text`.
    pub metadata: String,
    /// `embedding::text` when selected.
    pub embedding: Option<String>,
}

/// Build a [`VectorRecord`] from a row. A row without an embedding yields an empty vector.
pub fn record_from_row(row: &RawRow) -> Result<VectorRecord> {
    let metadata: Map<String, Value> = match serde_json::from_str::<Value>(&row.metadata) {
        Ok(Value::Object(m)) => m,
        Ok(Value::Null) => Map::new(),
        Ok(_) => return Err(NexuraError::VectorStore(format!("metadata of '{}' is not a JSON object", row.id))),
        Err(e) => return Err(NexuraError::VectorStore(format!("metadata of '{}' is not valid JSON: {e}", row.id))),
    };
    let vector = match &row.embedding {
        Some(e) => parse_vector_literal(e)?,
        None => Vec::new(),
    };
    Ok(VectorRecord { id: row.id.clone(), vector, text: row.text.clone(), metadata })
}

/// Order records to follow the requested ids (first occurrence), skipping ids not found.
pub fn order_records_by_ids(ids: &[String], mut records: Vec<VectorRecord>) -> Vec<VectorRecord> {
    let mut out = Vec::with_capacity(records.len());
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if !seen.insert(id.as_str()) {
            continue;
        }
        if let Some(pos) = records.iter().position(|r| &r.id == id) {
            out.push(records.swap_remove(pos));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(s: &str) -> SqlParam {
        SqlParam::Text(s.into())
    }

    #[test]
    fn table_names_are_safe_and_distinct() {
        let a = collection_table_name("nx_vec_", "a-b");
        let b = collection_table_name("nx_vec_", "a_b");
        assert_ne!(a, b);
        assert!(a.starts_with("nx_vec_a_b_"));
        let evil = collection_table_name("nx_vec_", "x\"; DROP TABLE users; --");
        assert!(evil.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'), "{evil}");
        assert_eq!(collection_table_name("nx_vec_", "same"), collection_table_name("nx_vec_", "same"));
        let long = collection_table_name("nx_vec_", &"z".repeat(500));
        assert!(long.len() <= 58);
        assert_eq!(collection_table_name("nx_vec_", "ünï").len(), collection_table_name("nx_vec_", "ünï").len());
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_ident("a\"b").unwrap(), "\"a\"\"b\"");
        assert!(quote_ident("").is_err());
        assert!(quote_ident("a\0b").is_err());
    }

    #[test]
    fn vector_text_roundtrip() {
        assert_eq!(vector_literal(&[1.0, 2.5, -3.0]), "[1,2.5,-3]");
        assert_eq!(parse_vector_literal("[1,2.5,-3]").unwrap(), vec![1.0, 2.5, -3.0]);
        assert_eq!(parse_vector_literal(" [ 1 , 2 ] ").unwrap(), vec![1.0, 2.0]);
        assert!(parse_vector_literal("1,2").is_err());
        assert!(parse_vector_literal("[a]").is_err());
        assert_eq!(vector_literal(&[0.1]), "[0.1]");
        assert_eq!(parse_vector_literal(&vector_literal(&[0.123_456_79, 1e-8])).unwrap(), vec![0.123_456_79, 1e-8]);
    }

    #[test]
    fn score_conversion() {
        assert!((score_from_distance(DistanceMetric::Cosine, 0.25) - 0.75).abs() < 1e-6);
        assert!((score_from_distance(DistanceMetric::Cosine, 2.0) + 1.0).abs() < 1e-6);
        assert_eq!(score_from_distance(DistanceMetric::Dot, -2.0), 2.0);
        assert_eq!(score_from_distance(DistanceMetric::Dot, 1.5), -1.5);
        assert_eq!(score_from_distance(DistanceMetric::Euclidean, 0.0), 1.0);
        assert!((score_from_distance(DistanceMetric::Euclidean, 3.0) - 0.25).abs() < 1e-6);
        assert_eq!(score_from_distance(DistanceMetric::Cosine, f64::NAN), 0.0);
        // agrees with the reference metric
        let (a, b) = ([1.0f32, 0.1], [0.8f32, 0.6]);
        let dot = (a[0] * b[0] + a[1] * b[1]) as f64;
        assert!((score_from_distance(DistanceMetric::Dot, -dot) - DistanceMetric::Dot.score(&a, &b)).abs() < 1e-6);
    }

    #[test]
    fn ddl() {
        assert_eq!(
            create_table("nx_vec_docs_1234abcd", 3).unwrap(),
            "CREATE TABLE IF NOT EXISTS \"nx_vec_docs_1234abcd\" (id text PRIMARY KEY, embedding vector(3) NOT NULL, text text, \
             metadata jsonb NOT NULL DEFAULT '{}'::jsonb, created_at timestamptz NOT NULL DEFAULT now())"
        );
        assert!(create_table("t", 0).is_err());
        assert!(create_table("t", MAX_DIMENSIONS + 1).is_err());
        assert!(create_registry("reg").unwrap().contains("name text PRIMARY KEY"));
        assert_eq!(create_extension(), "CREATE EXTENSION IF NOT EXISTS vector");
        assert_eq!(drop_table("t").unwrap(), "DROP TABLE IF EXISTS \"t\"");
    }

    #[test]
    fn index_ddl() {
        assert_eq!(create_index("t", 3, DistanceMetric::Cosine, IndexKind::None).unwrap(), None);
        assert_eq!(
            create_index("t", 3, DistanceMetric::Cosine, IndexKind::hnsw()).unwrap().unwrap(),
            "CREATE INDEX IF NOT EXISTS \"t_ann\" ON \"t\" USING hnsw (embedding vector_cosine_ops) WITH (m = 16, ef_construction = 64)"
        );
        assert!(create_index("t", 3, DistanceMetric::Dot, IndexKind::Hnsw { m: 8, ef_construction: 100 }).unwrap().unwrap().contains("vector_ip_ops"));
        assert_eq!(
            create_index("t", 3, DistanceMetric::Euclidean, IndexKind::IvfFlat { lists: 50 }).unwrap().unwrap(),
            "CREATE INDEX IF NOT EXISTS \"t_ann\" ON \"t\" USING ivfflat (embedding vector_l2_ops) WITH (lists = 50)"
        );
        assert!(create_index("t", 3000, DistanceMetric::Cosine, IndexKind::hnsw()).is_err());
        assert!(create_index("t", 3000, DistanceMetric::Cosine, IndexKind::None).unwrap().is_none());
        assert!(create_index("t", 3, DistanceMetric::Cosine, IndexKind::Hnsw { m: 1, ef_construction: 64 }).is_err());
        assert!(create_index("t", 3, DistanceMetric::Cosine, IndexKind::Hnsw { m: 16, ef_construction: 20 }).is_err());
        assert!(create_index("t", 3, DistanceMetric::Cosine, IndexKind::IvfFlat { lists: 0 }).is_err());
    }

    #[test]
    fn registry_queries() {
        let q = registry_insert("reg", "docs", "nx_vec_docs_x", 3, DistanceMetric::Dot).unwrap();
        assert_eq!(q.sql, "INSERT INTO \"reg\" (name, table_name, dimensions, metric) VALUES ($1, $2, $3::int4, $4)");
        assert_eq!(q.params, vec![text("docs"), text("nx_vec_docs_x"), text("3"), text("dot")]);
        assert_eq!(registry_select("reg", "docs").unwrap().sql, "SELECT table_name, dimensions, metric FROM \"reg\" WHERE name = $1");
        assert_eq!(registry_delete("reg", "docs").unwrap().params, vec![text("docs")]);
        assert_eq!(parse_metric("dot").unwrap(), DistanceMetric::Dot);
        assert!(parse_metric("hamming").is_err());
        for m in [DistanceMetric::Cosine, DistanceMetric::Dot, DistanceMetric::Euclidean] {
            assert_eq!(parse_metric(metric_name(m)).unwrap(), m);
        }
        assert!(advisory_lock("x").sql.contains("pg_advisory_xact_lock"));
    }

    #[test]
    fn upsert_sql_and_params() {
        let mut m = Map::new();
        m.insert("k".into(), json!(1));
        let recs = vec![VectorRecord::new("a", vec![1.0, 2.0]).with_text("hi").with_metadata(m), VectorRecord::new("b", vec![3.0, 4.0])];
        let q = upsert_batch("t", &recs).unwrap();
        assert_eq!(
            q.sql,
            "INSERT INTO \"t\" (id, embedding, text, metadata) VALUES ($1, $2::vector, $3::text, $4::jsonb), \
             ($5, $6::vector, NULL::text, $7::jsonb) ON CONFLICT (id) DO UPDATE SET \
             embedding = EXCLUDED.embedding, text = EXCLUDED.text, metadata = EXCLUDED.metadata"
        );
        assert_eq!(q.params, vec![text("a"), text("[1,2]"), text("hi"), text("{\"k\":1}"), text("b"), text("[3,4]"), text("{}")]);
        assert!(upsert_batch("t", &[]).is_err());
    }

    #[test]
    fn dedup_keeps_last_in_first_position() {
        let r = |id: &str, x: f32| VectorRecord::new(id, vec![x]);
        let out = dedup_last_wins(vec![r("a", 1.0), r("b", 2.0), r("a", 3.0)]);
        assert_eq!(out.iter().map(|r| (r.id.as_str(), r.vector[0])).collect::<Vec<_>>(), vec![("a", 3.0), ("b", 2.0)]);
    }

    #[test]
    fn search_sql_per_metric() {
        let q = VectorSearchQuery::new(vec![1.0, 0.5], 7);
        let s = search_query("t", DistanceMetric::Cosine, &q).unwrap();
        assert_eq!(
            s.sql,
            "SELECT id, text, metadata::text AS metadata, (embedding <=> $1::vector)::float8 AS distance FROM \"t\" \
             ORDER BY embedding <=> $1::vector LIMIT $2"
        );
        assert_eq!(s.params, vec![text("[1,0.5]"), SqlParam::Int(7)]);
        assert!(search_query("t", DistanceMetric::Dot, &q).unwrap().sql.contains("embedding <#> $1::vector"));
        assert!(search_query("t", DistanceMetric::Euclidean, &q).unwrap().sql.contains("embedding <-> $1::vector"));
    }

    #[test]
    fn search_with_filter_and_vectors() {
        let mut q = VectorSearchQuery::new(vec![1.0], 3).with_filter(Filter::eq("lang", "en"));
        q.include_vectors = true;
        let s = search_query("t", DistanceMetric::Cosine, &q).unwrap();
        assert!(s.sql.contains(", embedding::text AS embedding,"), "{}", s.sql);
        assert!(s.sql.contains("WHERE COALESCE((metadata -> $2) = $3::jsonb, false) ORDER BY"), "{}", s.sql);
        assert!(s.sql.ends_with("LIMIT $4"));
        assert_eq!(s.params, vec![text("[1]"), text("lang"), text("\"en\""), SqlParam::Int(3)]);
        let bad = VectorSearchQuery::new(vec![1.0], 3).with_filter(Filter::eq("", 1));
        assert!(matches!(search_query("t", DistanceMetric::Cosine, &bad), Err(NexuraError::Validation(_))));
    }

    #[test]
    fn get_delete_count() {
        let ids = vec!["a/1".to_string(), "ü".to_string()];
        let g = get_query("t", &ids).unwrap();
        assert_eq!(g.sql, "SELECT id, text, metadata::text AS metadata, embedding::text AS embedding FROM \"t\" WHERE id = ANY($1::text[])");
        assert_eq!(g.params, vec![SqlParam::TextArray(ids.clone())]);
        assert_eq!(delete_query("t", &ids).unwrap().sql, "DELETE FROM \"t\" WHERE id = ANY($1::text[])");
        assert_eq!(count_query("t", None).unwrap().sql, "SELECT count(*)::int8 FROM \"t\"");
        let c = count_query("t", Some(&Filter::Gt { field: "n".into(), value: 1.0 })).unwrap();
        assert!(c.sql.starts_with("SELECT count(*)::int8 FROM \"t\" WHERE (CASE WHEN"), "{}", c.sql);
        assert_eq!(c.params.len(), 2);
    }

    #[test]
    fn row_parsing_and_ordering() {
        let row = RawRow { id: "a".into(), text: Some("t".into()), metadata: "{\"k\": [1, 2]}".into(), embedding: Some("[1,2]".into()) };
        let r = record_from_row(&row).unwrap();
        assert_eq!((r.vector.clone(), r.text.clone()), (vec![1.0, 2.0], Some("t".into())));
        assert_eq!(r.metadata.get("k"), Some(&json!([1, 2])));
        let none = record_from_row(&RawRow { id: "b".into(), text: None, metadata: "{}".into(), embedding: None }).unwrap();
        assert!(none.vector.is_empty() && none.text.is_none());
        assert!(record_from_row(&RawRow { id: "c".into(), text: None, metadata: "[1]".into(), embedding: None }).is_err());
        assert!(record_from_row(&RawRow { id: "c".into(), text: None, metadata: "{".into(), embedding: None }).is_err());
        let recs = vec![VectorRecord::new("x", vec![]), VectorRecord::new("y", vec![]), VectorRecord::new("z", vec![])];
        let ids = ["z".to_string(), "nope".to_string(), "x".to_string(), "z".to_string()];
        let ordered = order_records_by_ids(&ids, recs);
        assert_eq!(ordered.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["z", "x"]);
    }
}
