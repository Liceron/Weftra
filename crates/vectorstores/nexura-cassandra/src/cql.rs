//! Pure CQL builders: statement text plus typed bind parameters (no driver involved).
//!
//! Syntax confirmed against the Apache Cassandra 5.0 docs
//! (<https://cassandra.apache.org/doc/latest/cassandra/vector-search/vector-search-working-with.html>,
//! <https://cassandra.apache.org/doc/latest/cassandra/developing/cql/indexing/sai/sai-concepts.html>)
//! and a live Cassandra 5 node:
//!
//! * `vector<float, N>` column; `CREATE CUSTOM INDEX ... USING 'StorageAttachedIndex' WITH OPTIONS =
//!   {'similarity_function': 'COSINE' | 'DOT_PRODUCT' | 'EUCLIDEAN'}`.
//! * `SELECT ..., similarity_cosine(embedding, ?) FROM t ORDER BY embedding ANN OF ? LIMIT k`
//!   with `k <= 1000` (the server rejects larger limits).
//! * Server similarity values (verified live): cosine `(1 + cos) / 2`, dot product `(1 + dot) / 2`,
//!   euclidean `1 / (1 + d^2)`; [`score_from_similarity`] inverts them to the Nexura scores.
//! * Flat metadata filters use a SAI `ENTRIES(map)` index: `meta[?] = ?` combined with `AND`
//!   (SAI in Cassandra 5.0 has no `OR`, `IN` or `!=` on indexed map entries).
//!
//! Every user-controlled value (ids, text, metadata, vectors, filter keys/values) is a bind
//! parameter. The only interpolated pieces are identifiers built from sanitized `[a-z0-9_]`
//! names (always double-quoted) and the integer `LIMIT`.

use std::collections::BTreeMap;

use nexura_core::{DistanceMetric, NexuraError, Result, VectorRecord, VectorSearchQuery};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::config::sanitize_ident;

/// Largest `LIMIT` Cassandra accepts for an `ANN OF` query.
pub const MAX_ANN_LIMIT: usize = 1000;
/// Largest vector dimension accepted by SAI (`vector<float, N>` index limit).
pub const MAX_DIMENSIONS: usize = 8192;
/// Metadata keys/values longer than this many bytes are not put in the SAI map index.
pub const MAX_INDEXED_BYTES: usize = 512;
/// Prefix of the table comment that records dimensions and metric.
const COMMENT_PREFIX: &str = "nexura:v1";

/// A typed bind parameter.
#[derive(Debug, Clone, PartialEq)]
pub enum CqlParam {
    /// `text`.
    Text(String),
    /// `text` or NULL.
    OptText(Option<String>),
    /// `list<text>` (used with `IN ?`).
    TextList(Vec<String>),
    /// `vector<float, N>`.
    Vector(Vec<f32>),
    /// `map<text, text>`.
    TextMap(BTreeMap<String, String>),
}

/// A CQL statement with positional (`?`) parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct CqlQuery {
    /// Statement text.
    pub cql: String,
    /// Bind parameters in marker order.
    pub params: Vec<CqlParam>,
}

/// Raw columns of a stored row.
#[derive(Debug, Clone, PartialEq)]
pub struct RawRow {
    /// Record id.
    pub id: String,
    /// Stored text.
    pub text: Option<String>,
    /// Full metadata as a JSON object string.
    pub metadata_json: Option<String>,
    /// Stored embedding when it was selected.
    pub embedding: Option<Vec<f32>>,
}

/// Quote an identifier: only `[A-Za-z0-9_]` (1..=48 chars) is accepted, otherwise `Validation`.
pub fn quote_ident(s: &str) -> Result<String> {
    if s.is_empty() || s.len() > 48 || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(NexuraError::validation(format!("invalid CQL identifier '{s}': use 1-48 characters of [A-Za-z0-9_]")));
    }
    Ok(format!("\"{s}\""))
}

fn qualified(ks: &str, table: &str) -> Result<String> {
    Ok(format!("{}.{}", quote_ident(ks)?, quote_ident(table)?))
}

/// Table name for a collection: `<prefix><sanitized name, <=14 chars>_<12 hex of sha256(name)>`
/// (at most 34 chars, so the derived index names stay below Cassandra's 48 char limit).
pub fn collection_table_name(prefix: &str, collection: &str) -> String {
    let mut s = sanitize_ident(collection);
    s.truncate(14);
    let h = hex::encode(Sha256::digest(collection.as_bytes()));
    format!("{prefix}{s}_{}", &h[..12])
}

/// Name of the ANN (vector) index of `table`.
pub fn ann_index_name(table: &str) -> String {
    format!("{table}_ann")
}

/// Name of the metadata `ENTRIES(map)` index of `table`.
pub fn meta_index_name(table: &str) -> String {
    format!("{table}_meta")
}

fn similarity_function(metric: DistanceMetric) -> &'static str {
    match metric {
        DistanceMetric::Cosine => "COSINE",
        DistanceMetric::Dot => "DOT_PRODUCT",
        DistanceMetric::Euclidean => "EUCLIDEAN",
    }
}

fn similarity_fn_name(metric: DistanceMetric) -> &'static str {
    match metric {
        DistanceMetric::Cosine => "similarity_cosine",
        DistanceMetric::Dot => "similarity_dot_product",
        DistanceMetric::Euclidean => "similarity_euclidean",
    }
}

fn metric_tag(metric: DistanceMetric) -> &'static str {
    match metric {
        DistanceMetric::Cosine => "cosine",
        DistanceMetric::Dot => "dot",
        DistanceMetric::Euclidean => "euclidean",
    }
}

/// Table comment recording the collection shape (`nexura:v1:dims=3:metric=cosine`).
pub fn encode_comment(dims: usize, metric: DistanceMetric) -> String {
    format!("{COMMENT_PREFIX}:dims={dims}:metric={}", metric_tag(metric))
}

/// Parse [`encode_comment`] output.
pub fn parse_comment(comment: &str) -> Result<(usize, DistanceMetric)> {
    let bad = || NexuraError::VectorStore(format!("table is not a Nexura collection (comment '{comment}')"));
    let rest = comment.strip_prefix(COMMENT_PREFIX).and_then(|r| r.strip_prefix(':')).ok_or_else(bad)?;
    let (dims, metric) = rest.split_once(':').ok_or_else(bad)?;
    let dims = dims.strip_prefix("dims=").and_then(|d| d.parse::<usize>().ok()).ok_or_else(bad)?;
    let metric = match metric.strip_prefix("metric=").ok_or_else(bad)? {
        "cosine" => DistanceMetric::Cosine,
        "dot" => DistanceMetric::Dot,
        "euclidean" => DistanceMetric::Euclidean,
        _ => return Err(bad()),
    };
    Ok((dims, metric))
}

/// `CREATE KEYSPACE IF NOT EXISTS` with `SimpleStrategy`.
pub fn create_keyspace(ks: &str, replication_factor: u32) -> Result<String> {
    Ok(format!(
        "CREATE KEYSPACE IF NOT EXISTS {} WITH replication = {{'class': 'SimpleStrategy', 'replication_factor': {}}}",
        quote_ident(ks)?,
        replication_factor.max(1)
    ))
}

/// `CREATE TABLE IF NOT EXISTS` with a `vector<float, N>` column and the shape comment.
pub fn create_table(ks: &str, table: &str, dims: usize, metric: DistanceMetric) -> Result<String> {
    check_dims(dims)?;
    Ok(format!(
        "CREATE TABLE IF NOT EXISTS {} (id text PRIMARY KEY, embedding vector<float, {dims}>, text text, metadata_json text, meta map<text, text>) \
         WITH comment = '{}'",
        qualified(ks, table)?,
        encode_comment(dims, metric)
    ))
}

/// Dimensions must be 1..=[`MAX_DIMENSIONS`].
pub fn check_dims(dims: usize) -> Result<()> {
    if dims == 0 || dims > MAX_DIMENSIONS {
        return Err(NexuraError::validation(format!("dimensions must be between 1 and {MAX_DIMENSIONS}, got {dims}")));
    }
    Ok(())
}

/// SAI ANN index with the metric's `similarity_function`.
pub fn create_ann_index(ks: &str, table: &str, metric: DistanceMetric) -> Result<String> {
    Ok(format!(
        "CREATE CUSTOM INDEX IF NOT EXISTS {} ON {} (embedding) USING 'StorageAttachedIndex' WITH OPTIONS = {{'similarity_function': '{}'}}",
        quote_ident(&ann_index_name(table))?,
        qualified(ks, table)?,
        similarity_function(metric)
    ))
}

/// SAI index over the entries of the flat metadata map.
pub fn create_meta_index(ks: &str, table: &str) -> Result<String> {
    Ok(format!(
        "CREATE CUSTOM INDEX IF NOT EXISTS {} ON {} (ENTRIES(meta)) USING 'StorageAttachedIndex'",
        quote_ident(&meta_index_name(table))?,
        qualified(ks, table)?
    ))
}

/// `DROP TABLE IF EXISTS` (also drops the table's indexes).
pub fn drop_table(ks: &str, table: &str) -> Result<String> {
    Ok(format!("DROP TABLE IF EXISTS {}", qualified(ks, table)?))
}

/// Read the comment of a table from `system_schema.tables` (no row when the table is missing).
pub fn select_comment(ks: &str, table: &str) -> CqlQuery {
    CqlQuery {
        cql: "SELECT comment FROM system_schema.tables WHERE keyspace_name = ? AND table_name = ?".into(),
        params: vec![CqlParam::Text(ks.into()), CqlParam::Text(table.into())],
    }
}

/// Canonical typed encoding of a flat scalar metadata value for the SAI map:
/// strings `s:<v>`, numbers `n:<f64>` (so `2021` and `2021.0` agree), booleans `b:true|false`.
/// Arrays, objects and null are not indexed (`None`). The type tag keeps `"2021"` and `2021` apart.
pub fn encode_scalar(v: &Value) -> Option<String> {
    let s = match v {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => {
            let f = n.as_f64()?;
            format!("n:{}", if f == 0.0 { 0.0 } else { f })
        }
        Value::Bool(b) => format!("b:{b}"),
        _ => return None,
    };
    (s.len() <= MAX_INDEXED_BYTES).then_some(s)
}

/// SAI-indexed flat entries of a metadata object (top-level scalars only).
pub fn meta_entries(metadata: &Map<String, Value>) -> BTreeMap<String, String> {
    metadata.iter().filter(|(k, _)| !k.is_empty() && k.len() <= MAX_INDEXED_BYTES).filter_map(|(k, v)| encode_scalar(v).map(|e| (k.clone(), e))).collect()
}

/// `INSERT` (an upsert in CQL) of one record; replaces every column, so stale metadata disappears.
pub fn insert_record(ks: &str, table: &str, r: &VectorRecord) -> Result<CqlQuery> {
    let json = serde_json::to_string(&r.metadata).map_err(|e| NexuraError::VectorStore(format!("metadata serialization: {e}")))?;
    Ok(CqlQuery {
        cql: format!("INSERT INTO {} (id, embedding, text, metadata_json, meta) VALUES (?, ?, ?, ?, ?)", qualified(ks, table)?),
        params: vec![
            CqlParam::Text(r.id.clone()),
            CqlParam::Vector(r.vector.clone()),
            CqlParam::OptText(r.text.clone()),
            CqlParam::Text(json),
            CqlParam::TextMap(meta_entries(&r.metadata)),
        ],
    })
}

/// Keep the last record for each id, preserving first-seen order.
pub fn dedup_last_wins(records: Vec<VectorRecord>) -> Vec<VectorRecord> {
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut out: Vec<VectorRecord> = Vec::with_capacity(records.len());
    for r in records {
        match index.get(&r.id) {
            Some(&i) => out[i] = r,
            None => {
                index.insert(r.id.clone(), out.len());
                out.push(r);
            }
        }
    }
    out
}

/// `SELECT` full rows by primary key (`id IN ?`).
pub fn get_query(ks: &str, table: &str, ids: &[String]) -> Result<CqlQuery> {
    Ok(CqlQuery {
        cql: format!("SELECT id, embedding, text, metadata_json FROM {} WHERE id IN ?", qualified(ks, table)?),
        params: vec![CqlParam::TextList(ids.to_vec())],
    })
}

/// `DELETE` by primary key (`id IN ?`).
pub fn delete_query(ks: &str, table: &str, ids: &[String]) -> Result<CqlQuery> {
    Ok(CqlQuery { cql: format!("DELETE FROM {} WHERE id IN ?", qualified(ks, table)?), params: vec![CqlParam::TextList(ids.to_vec())] })
}

/// `WHERE` clause (with leading space) and params for SAI-pushed-down metadata equalities.
fn where_clause(conds: &[(String, String)]) -> (String, Vec<CqlParam>) {
    if conds.is_empty() {
        return (String::new(), vec![]);
    }
    let text = conds.iter().map(|_| "meta[?] = ?").collect::<Vec<_>>().join(" AND ");
    let params = conds.iter().flat_map(|(k, v)| [CqlParam::Text(k.clone()), CqlParam::Text(v.clone())]).collect();
    (format!(" WHERE {text}"), params)
}

/// `SELECT count(*)`, optionally restricted by SAI-pushed-down equalities.
pub fn count_query(ks: &str, table: &str, conds: &[(String, String)]) -> Result<CqlQuery> {
    let (w, params) = where_clause(conds);
    Ok(CqlQuery { cql: format!("SELECT count(*) FROM {}{w}", qualified(ks, table)?), params })
}

/// Full-table scan feeding the client-side filter fallback. `with_vectors` also selects the embedding.
pub fn scan_query(ks: &str, table: &str, with_vectors: bool) -> Result<CqlQuery> {
    let cols = if with_vectors { "id, embedding, text, metadata_json" } else { "id, text, metadata_json" };
    Ok(CqlQuery { cql: format!("SELECT {cols} FROM {}", qualified(ks, table)?), params: vec![] })
}

/// ANN query. Result columns: `id, text, metadata_json, similarity [, embedding]`.
///
/// `top_k` must be `1..=`[`MAX_ANN_LIMIT`]; a non-pushable filter is rejected by the caller.
pub fn ann_query(ks: &str, table: &str, metric: DistanceMetric, q: &VectorSearchQuery, conds: &[(String, String)]) -> Result<CqlQuery> {
    if q.top_k == 0 || q.top_k > MAX_ANN_LIMIT {
        return Err(NexuraError::validation(format!("top_k must be between 1 and {MAX_ANN_LIMIT} for Cassandra ANN queries, got {}", q.top_k)));
    }
    let (w, where_params) = where_clause(conds);
    let emb = if q.include_vectors { ", embedding" } else { "" };
    let mut params = vec![CqlParam::Vector(q.vector.clone())];
    params.extend(where_params);
    params.push(CqlParam::Vector(q.vector.clone()));
    Ok(CqlQuery {
        cql: format!(
            "SELECT id, text, metadata_json, {}(embedding, ?){emb} FROM {}{w} ORDER BY embedding ANN OF ? LIMIT {}",
            similarity_fn_name(metric),
            qualified(ks, table)?,
            q.top_k
        ),
        params,
    })
}

/// Invert Cassandra's similarity value to the Nexura score (higher is better): cosine and dot
/// product use `(1 + x) / 2`, so `x = 2s - 1`; euclidean uses `s = 1 / (1 + d^2)`, giving
/// `1 / (1 + d)` with `d = sqrt(1/s - 1)`.
pub fn score_from_similarity(metric: DistanceMetric, similarity: f32) -> f32 {
    match metric {
        DistanceMetric::Cosine | DistanceMetric::Dot => 2.0 * similarity - 1.0,
        DistanceMetric::Euclidean => {
            let s = f64::from(similarity).clamp(f64::MIN_POSITIVE, 1.0);
            (1.0 / (1.0 + (1.0 / s - 1.0).max(0.0).sqrt())) as f32
        }
    }
}

/// Reject vectors the server cannot index: empty, non-finite, or (cosine) all-zero.
pub fn check_vector(metric: DistanceMetric, v: &[f32]) -> Result<()> {
    if v.is_empty() || v.iter().any(|x| !x.is_finite()) {
        return Err(NexuraError::validation("vector must be non-empty and finite"));
    }
    if metric == DistanceMetric::Cosine && v.iter().all(|x| *x == 0.0) {
        return Err(NexuraError::validation("cosine similarity is undefined for an all-zero vector"));
    }
    Ok(())
}

/// Build a [`VectorRecord`] from stored columns.
pub fn record_from_row(row: &RawRow) -> Result<VectorRecord> {
    let metadata = match row.metadata_json.as_deref() {
        None | Some("") => Map::new(),
        Some(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(m)) => m,
            _ => return Err(NexuraError::VectorStore(format!("stored metadata of '{}' is not a JSON object", row.id))),
        },
    };
    Ok(VectorRecord { id: row.id.clone(), vector: row.embedding.clone().unwrap_or_default(), text: row.text.clone(), metadata })
}

/// Reorder `records` to follow `ids` (unknown ids skipped, duplicates kept once per request).
pub fn order_records_by_ids(ids: &[String], records: Vec<VectorRecord>) -> Vec<VectorRecord> {
    let mut by_id: std::collections::HashMap<String, VectorRecord> = records.into_iter().map(|r| (r.id.clone(), r)).collect();
    let mut out = Vec::new();
    for id in ids {
        if let Some(r) = by_id.remove(id) {
            out.push(r);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn identifiers_are_validated_and_quoted() {
        assert_eq!(quote_ident("nx_abc_1").unwrap(), "\"nx_abc_1\"");
        for bad in ["", "a b", "a\"b", "a;drop", "é", &"x".repeat(49)] {
            assert!(matches!(quote_ident(bad), Err(NexuraError::Validation(_))), "{bad}");
        }
    }

    #[test]
    fn table_names_are_bounded_unique_and_safe() {
        let t = collection_table_name("nx_", "My Docs/2024 with a very long name");
        assert!(t.starts_with("nx_my_docs_2024_"), "{t}");
        assert!(t.len() <= 34, "{t}");
        assert!(quote_ident(&ann_index_name(&t)).is_ok() && quote_ident(&meta_index_name(&t)).is_ok());
        assert_ne!(collection_table_name("nx_", "a b"), collection_table_name("nx_", "a_b"));
        assert_eq!(collection_table_name("nx_", "x"), collection_table_name("nx_", "x"));
        assert!(quote_ident(&collection_table_name("nx_", "ünï; DROP")).is_ok());
    }

    #[test]
    fn ddl_text() {
        assert_eq!(
            create_keyspace("ks", 3).unwrap(),
            "CREATE KEYSPACE IF NOT EXISTS \"ks\" WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 3}"
        );
        assert_eq!(
            create_table("ks", "t", 3, DistanceMetric::Cosine).unwrap(),
            "CREATE TABLE IF NOT EXISTS \"ks\".\"t\" (id text PRIMARY KEY, embedding vector<float, 3>, text text, metadata_json text, meta map<text, text>) \
             WITH comment = 'nexura:v1:dims=3:metric=cosine'"
        );
        assert_eq!(
            create_ann_index("ks", "t", DistanceMetric::Dot).unwrap(),
            "CREATE CUSTOM INDEX IF NOT EXISTS \"t_ann\" ON \"ks\".\"t\" (embedding) USING 'StorageAttachedIndex' WITH OPTIONS = {'similarity_function': 'DOT_PRODUCT'}"
        );
        assert!(create_ann_index("ks", "t", DistanceMetric::Euclidean).unwrap().contains("'EUCLIDEAN'"));
        assert!(create_ann_index("ks", "t", DistanceMetric::Cosine).unwrap().contains("'COSINE'"));
        assert_eq!(
            create_meta_index("ks", "t").unwrap(),
            "CREATE CUSTOM INDEX IF NOT EXISTS \"t_meta\" ON \"ks\".\"t\" (ENTRIES(meta)) USING 'StorageAttachedIndex'"
        );
        assert_eq!(drop_table("ks", "t").unwrap(), "DROP TABLE IF EXISTS \"ks\".\"t\"");
        assert!(create_table("ks", "t", 0, DistanceMetric::Cosine).is_err());
        assert!(create_table("ks", "t", 9000, DistanceMetric::Cosine).is_err());
        assert!(create_table("k;s", "t", 3, DistanceMetric::Cosine).is_err());
    }

    #[test]
    fn comment_roundtrip() {
        for m in [DistanceMetric::Cosine, DistanceMetric::Dot, DistanceMetric::Euclidean] {
            assert_eq!(parse_comment(&encode_comment(768, m)).unwrap(), (768, m));
        }
        for bad in ["", "hello", "nexura:v1", "nexura:v1:dims=x:metric=cosine", "nexura:v1:dims=3:metric=l1"] {
            assert!(parse_comment(bad).is_err(), "{bad}");
        }
        let q = select_comment("ks", "t");
        assert_eq!(q.params, vec![CqlParam::Text("ks".into()), CqlParam::Text("t".into())]);
        assert!(q.cql.contains("system_schema.tables"));
    }

    #[test]
    fn scalar_encoding_is_typed() {
        assert_eq!(encode_scalar(&json!("en")).as_deref(), Some("s:en"));
        assert_eq!(encode_scalar(&json!(2021)).as_deref(), Some("n:2021"));
        assert_eq!(encode_scalar(&json!(2021.0)).as_deref(), Some("n:2021"));
        assert_eq!(encode_scalar(&json!(2019.5)).as_deref(), Some("n:2019.5"));
        assert_eq!(encode_scalar(&json!(-0.0)).as_deref(), Some("n:0"));
        assert_eq!(encode_scalar(&json!(true)).as_deref(), Some("b:true"));
        assert_ne!(encode_scalar(&json!("2021")), encode_scalar(&json!(2021)));
        assert_eq!(encode_scalar(&json!(null)), None);
        assert_eq!(encode_scalar(&json!([1])), None);
        assert_eq!(encode_scalar(&json!({"a": 1})), None);
        assert_eq!(encode_scalar(&json!("x".repeat(MAX_INDEXED_BYTES + 1))), None);
    }

    #[test]
    fn meta_entries_flat_scalars_only() {
        let m = meta(json!({"lang": "en", "year": 2020, "flag": false, "tags": ["a"], "meta": {"score": 5}, "note": null}));
        let e = meta_entries(&m);
        assert_eq!(e.len(), 3);
        assert_eq!(e["lang"], "s:en");
        assert_eq!(e["year"], "n:2020");
        assert_eq!(e["flag"], "b:false");
    }

    #[test]
    fn insert_binds_everything() {
        let r = VectorRecord::new("id'; DROP TABLE t; --", vec![1.0, 2.0]).with_text("hi").with_metadata(meta(json!({"lang": "en", "t": [1]})));
        let q = insert_record("ks", "t", &r).unwrap();
        assert_eq!(q.cql, "INSERT INTO \"ks\".\"t\" (id, embedding, text, metadata_json, meta) VALUES (?, ?, ?, ?, ?)");
        assert!(!q.cql.contains("DROP"));
        assert_eq!(q.params.len(), 5);
        assert_eq!(q.params[0], CqlParam::Text("id'; DROP TABLE t; --".into()));
        assert_eq!(q.params[1], CqlParam::Vector(vec![1.0, 2.0]));
        assert_eq!(q.params[2], CqlParam::OptText(Some("hi".into())));
        assert_eq!(q.params[3], CqlParam::Text("{\"lang\":\"en\",\"t\":[1]}".into()));
        assert_eq!(q.params[4], CqlParam::TextMap([("lang".to_string(), "s:en".to_string())].into()));
        let none = insert_record("ks", "t", &VectorRecord::new("a", vec![1.0])).unwrap();
        assert_eq!(none.params[2], CqlParam::OptText(None));
    }

    #[test]
    fn dedup_keeps_last_in_first_position() {
        let recs = vec![VectorRecord::new("a", vec![1.0]), VectorRecord::new("b", vec![2.0]), VectorRecord::new("a", vec![3.0])];
        let d = dedup_last_wins(recs);
        assert_eq!(d.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(d[0].vector, vec![3.0]);
    }

    #[test]
    fn by_id_statements() {
        let ids = vec!["a".to_string(), "b".to_string()];
        let g = get_query("ks", "t", &ids).unwrap();
        assert_eq!(g.cql, "SELECT id, embedding, text, metadata_json FROM \"ks\".\"t\" WHERE id IN ?");
        assert_eq!(g.params, vec![CqlParam::TextList(ids.clone())]);
        let d = delete_query("ks", "t", &ids).unwrap();
        assert_eq!(d.cql, "DELETE FROM \"ks\".\"t\" WHERE id IN ?");
    }

    #[test]
    fn count_and_scan() {
        assert_eq!(count_query("ks", "t", &[]).unwrap().cql, "SELECT count(*) FROM \"ks\".\"t\"");
        let q = count_query("ks", "t", &[("lang".into(), "s:en".into()), ("year".into(), "n:1".into())]).unwrap();
        assert_eq!(q.cql, "SELECT count(*) FROM \"ks\".\"t\" WHERE meta[?] = ? AND meta[?] = ?");
        assert_eq!(q.params.len(), 4);
        assert_eq!(q.params[0], CqlParam::Text("lang".into()));
        assert_eq!(scan_query("ks", "t", true).unwrap().cql, "SELECT id, embedding, text, metadata_json FROM \"ks\".\"t\"");
        assert_eq!(scan_query("ks", "t", false).unwrap().cql, "SELECT id, text, metadata_json FROM \"ks\".\"t\"");
    }

    #[test]
    fn ann_statement() {
        let q = VectorSearchQuery::new(vec![1.0, 0.0], 5);
        let s = ann_query("ks", "t", DistanceMetric::Cosine, &q, &[]).unwrap();
        assert_eq!(s.cql, "SELECT id, text, metadata_json, similarity_cosine(embedding, ?) FROM \"ks\".\"t\" ORDER BY embedding ANN OF ? LIMIT 5");
        assert_eq!(s.params, vec![CqlParam::Vector(vec![1.0, 0.0]), CqlParam::Vector(vec![1.0, 0.0])]);

        let mut q = VectorSearchQuery::new(vec![1.0, 0.0], 1000);
        q.include_vectors = true;
        let s = ann_query("ks", "t", DistanceMetric::Dot, &q, &[("lang".into(), "s:en".into())]).unwrap();
        assert_eq!(
            s.cql,
            "SELECT id, text, metadata_json, similarity_dot_product(embedding, ?), embedding FROM \"ks\".\"t\" WHERE meta[?] = ? ORDER BY embedding ANN OF ? LIMIT 1000"
        );
        assert_eq!(s.params.len(), 4);
        assert_eq!(s.params[1], CqlParam::Text("lang".into()));
        assert_eq!(s.params[2], CqlParam::Text("s:en".into()));
        assert!(ann_query("ks", "t", DistanceMetric::Euclidean, &VectorSearchQuery::new(vec![1.0], 1), &[]).unwrap().cql.contains("similarity_euclidean"));
        for k in [0, 1001] {
            assert!(matches!(ann_query("ks", "t", DistanceMetric::Cosine, &VectorSearchQuery::new(vec![1.0], k), &[]), Err(NexuraError::Validation(_))));
        }
    }

    #[test]
    fn similarity_conversion_matches_live_values() {
        // Observed on Cassandra 5: dot [2,0].[1,0] -> 1.5, [1,.5] -> 1.0, [-1,0] -> 0.0
        assert!((score_from_similarity(DistanceMetric::Dot, 1.5) - 2.0).abs() < 1e-6);
        assert!((score_from_similarity(DistanceMetric::Dot, 0.0) + 1.0).abs() < 1e-6);
        assert!((score_from_similarity(DistanceMetric::Cosine, 1.0) - 1.0).abs() < 1e-6);
        assert!(score_from_similarity(DistanceMetric::Cosine, 0.5).abs() < 1e-6);
        // euclidean d = 0.1 -> s = 0.990099 -> 1/(1+0.1)
        assert!((score_from_similarity(DistanceMetric::Euclidean, 0.990099) - 1.0 / 1.1).abs() < 1e-4);
        assert!((score_from_similarity(DistanceMetric::Euclidean, 1.0) - 1.0).abs() < 1e-6);
        assert!(score_from_similarity(DistanceMetric::Euclidean, 0.0) >= 0.0);
    }

    #[test]
    fn vector_checks() {
        assert!(check_vector(DistanceMetric::Cosine, &[1.0, 0.0]).is_ok());
        assert!(check_vector(DistanceMetric::Dot, &[0.0, 0.0]).is_ok());
        assert!(check_vector(DistanceMetric::Cosine, &[0.0, 0.0]).is_err());
        assert!(check_vector(DistanceMetric::Cosine, &[]).is_err());
        assert!(check_vector(DistanceMetric::Euclidean, &[f32::NAN]).is_err());
    }

    #[test]
    fn rows_to_records() {
        let r = record_from_row(&RawRow { id: "a".into(), text: Some("t".into()), metadata_json: Some("{\"k\":1}".into()), embedding: Some(vec![1.0]) }).unwrap();
        assert_eq!((r.id.as_str(), r.text.as_deref(), r.vector.clone()), ("a", Some("t"), vec![1.0]));
        assert_eq!(r.metadata["k"], json!(1));
        let r = record_from_row(&RawRow { id: "a".into(), text: None, metadata_json: None, embedding: None }).unwrap();
        assert!(r.metadata.is_empty() && r.vector.is_empty());
        assert!(record_from_row(&RawRow { id: "a".into(), text: None, metadata_json: Some("[1]".into()), embedding: None }).is_err());
    }

    #[test]
    fn ordering_by_ids() {
        let recs = vec![VectorRecord::new("a", vec![]), VectorRecord::new("b", vec![]), VectorRecord::new("c", vec![])];
        let out = order_records_by_ids(&["c".into(), "zz".into(), "a".into()], recs);
        assert_eq!(out.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["c", "a"]);
    }
}
