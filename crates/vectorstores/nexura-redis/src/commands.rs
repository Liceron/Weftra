//! Pure command construction and reply parsing for RediSearch vector storage.
//!
//! Sources (read while writing; vector page <https://redis.io/docs/latest/develop/ai/search-and-query/vectors/>):
//! * `FT.CREATE idx ON HASH PREFIX 1 p SCHEMA vector VECTOR FLAT|HNSW <n> TYPE FLOAT32 DIM d DISTANCE_METRIC L2|IP|COSINE ..`
//!   where `<n>` counts attribute *tokens* (name + value);
//! * `FT.SEARCH idx "<prefilter>=>[KNN k @vector $BLOB AS dist]" PARAMS 2 BLOB <bytes> SORTBY dist LIMIT 0 k DIALECT 2`;
//! * distances: `COSINE` = `1 - cos`, `IP` = `1 - u.v`, `L2` (see [`score_from_distance`]);
//! * `HSET key field value ..` stores the vector as raw little-endian FLOAT32 bytes.
//!
//! Storage per record (one HASH, key `<prefix><id>`): `id`, `text` (only when present),
//! `metadata` (JSON string, the source of truth when reading back), `vector` (bytes) and derived
//! indexed fields for metadata (see [`FieldKind`]). Nested objects are flattened to dotted paths.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use nexura_core::{DistanceMetric, NexuraError, Result, VectorRecord};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::config::VectorAlgorithm;

/// Separator used for multi-value TAG fields (ASCII unit separator; metadata strings containing
/// it are rejected so values can never be split).
pub const TAG_SEPARATOR: char = '\u{1f}';
/// Name of the vector attribute.
pub const VECTOR_FIELD: &str = "vector";
/// Alias of the KNN distance in replies.
pub const DIST_FIELD: &str = "__nx_dist";
/// Largest `LIMIT` RediSearch serves by default (`MAXSEARCHRESULTS`).
pub const MAX_RESULTS: usize = 10_000;

/// A raw command: the argument vector including the command name.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Cmd(pub Vec<Vec<u8>>);

impl Cmd {
    /// Start a command, e.g. `Cmd::new("FT.SEARCH")`.
    pub fn new(name: &str) -> Self {
        Cmd(vec![name.as_bytes().to_vec()])
    }

    /// Append an argument.
    pub fn arg(mut self, a: impl AsRef<[u8]>) -> Self {
        self.0.push(a.as_ref().to_vec());
        self
    }

    /// Arguments rendered lossily as strings (tests, logging; binary args show replacement chars).
    pub fn strings(&self) -> Vec<String> {
        self.0.iter().map(|a| String::from_utf8_lossy(a).into_owned()).collect()
    }
}

/// Plain-data view of a Redis reply, decoupled from the driver for testing.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// Nil.
    Nil,
    /// Integer.
    Int(i64),
    /// Bulk / simple string bytes.
    Bytes(Vec<u8>),
    /// Array (or map flattened to key, value, key, value ..).
    Array(Vec<Reply>),
}

impl Reply {
    fn text(&self) -> Option<String> {
        match self {
            Reply::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
            Reply::Int(i) => Some(i.to_string()),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------------------------

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect()
}

fn hash8(s: &str) -> String {
    hex::encode(&Sha256::digest(s.as_bytes())[..4])
}

/// Stable collection tag: `<sanitized name (<=40)>_<sha256 prefix>`; distinct names never collide.
pub fn collection_tag(name: &str) -> String {
    format!("{}_{}", sanitize(name).chars().take(40).collect::<String>(), hash8(name))
}

/// RediSearch index name of a collection.
pub fn index_name(tag: &str) -> String {
    format!("nxidx:{tag}")
}

/// Key prefix of a collection's documents.
pub fn key_prefix(tag: &str) -> String {
    format!("nxdoc:{tag}:")
}

/// Key of the collection's metadata hash (dimensions, metric, indexed fields). Deliberately
/// outside the document prefix so it is never indexed or counted.
pub fn meta_key(tag: &str) -> String {
    format!("nxmeta:{tag}")
}

/// Kind of derived metadata field; each metadata path gets one RediSearch attribute per kind seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FieldKind {
    /// TAG holding a string value.
    Str,
    /// TAG holding `true` / `false`.
    Bool,
    /// NUMERIC holding a number.
    Num,
    /// TAG holding the type-prefixed scalar elements of an array (`s:abc`, `n:5`, `b:true`).
    Array,
    /// TAG holding `1` when the path holds any non-null value (scalar, array or object).
    Exists,
}

impl FieldKind {
    fn suffix(self) -> &'static str {
        match self {
            FieldKind::Str => "s",
            FieldKind::Bool => "b",
            FieldKind::Num => "n",
            FieldKind::Array => "a",
            FieldKind::Exists => "e",
        }
    }

    /// Schema type keyword.
    pub fn is_numeric(self) -> bool {
        self == FieldKind::Num
    }
}

/// Hash-field / attribute name for `path` and `kind`: `m_<sanitized path>_<hash>_<kind>`.
pub fn field_name(path: &str, kind: FieldKind) -> String {
    format!("m_{}_{}_{}", sanitize(path).chars().take(32).collect::<String>(), hash8(path), kind.suffix())
}

/// Escape a TAG value for use inside `@field:{...}` (every char except alphanumerics and `_`).
pub fn escape_tag(v: &str) -> String {
    let mut s = String::with_capacity(v.len() + 4);
    for c in v.chars() {
        if !(c.is_alphanumeric() || c == '_') {
            s.push('\\');
        }
        s.push(c);
    }
    s
}

/// Little-endian FLOAT32 bytes of a vector.
pub fn vector_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Inverse of [`vector_bytes`].
pub fn bytes_to_vector(b: &[u8]) -> Result<Vec<f32>> {
    if b.len() % 4 != 0 {
        return Err(NexuraError::VectorStore(format!("stored vector has {} bytes, not a multiple of 4", b.len())));
    }
    Ok(b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
}

fn metric_arg(m: DistanceMetric) -> &'static str {
    match m {
        DistanceMetric::Cosine => "COSINE",
        DistanceMetric::Dot => "IP",
        DistanceMetric::Euclidean => "L2",
    }
}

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
        other => Err(NexuraError::VectorStore(format!("collection metadata holds unknown metric '{other}'"))),
    }
}

/// Convert a RediSearch distance into a higher-is-better score equal to
/// [`DistanceMetric::score`]: cosine `1 - d`; IP `dot = 1 - d`; L2 `1 / (1 + sqrt(d))` when the
/// server reports the squared distance (`l2_is_squared`), else `1 / (1 + d)`.
pub fn score_from_distance(metric: DistanceMetric, d: f64, l2_is_squared: bool) -> f32 {
    if d.is_nan() {
        return 0.0;
    }
    match metric {
        DistanceMetric::Cosine | DistanceMetric::Dot => (1.0 - d) as f32,
        DistanceMetric::Euclidean => {
            let dist = if l2_is_squared { d.max(0.0).sqrt() } else { d };
            (1.0 / (1.0 + dist)) as f32
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Index commands
// ---------------------------------------------------------------------------------------------

/// Largest vector dimensionality accepted.
pub const MAX_DIMENSIONS: usize = 32_768;

/// `FT.CREATE` for a collection with a single vector attribute.
pub fn create_index(index: &str, prefix: &str, dims: usize, metric: DistanceMetric, algo: VectorAlgorithm) -> Result<Cmd> {
    if dims == 0 || dims > MAX_DIMENSIONS {
        return Err(NexuraError::validation(format!("Redis vector fields support 1..={MAX_DIMENSIONS} dimensions, got {dims}")));
    }
    let mut c = Cmd::new("FT.CREATE").arg(index).arg("ON").arg("HASH").arg("PREFIX").arg("1").arg(prefix).arg("SCHEMA").arg(VECTOR_FIELD).arg("VECTOR");
    c = match algo {
        VectorAlgorithm::Flat => c.arg("FLAT").arg("6"),
        VectorAlgorithm::Hnsw { m, ef_construction, ef_runtime } => {
            if m < 2 || ef_construction < 1 || ef_runtime < 1 {
                return Err(NexuraError::validation("HNSW needs m >= 2, ef_construction >= 1 and ef_runtime >= 1"));
            }
            c.arg("HNSW").arg("12").arg("M").arg(m.to_string()).arg("EF_CONSTRUCTION").arg(ef_construction.to_string()).arg("EF_RUNTIME").arg(ef_runtime.to_string())
        }
    };
    Ok(c.arg("TYPE").arg("FLOAT32").arg("DIM").arg(dims.to_string()).arg("DISTANCE_METRIC").arg(metric_arg(metric)))
}

/// `FT.ALTER idx SCHEMA ADD <field> TAG|NUMERIC ..` (TAG: case-sensitive, unit-separator-delimited).
pub fn alter_add_field(index: &str, field: &str, kind: FieldKind) -> Cmd {
    let c = Cmd::new("FT.ALTER").arg(index).arg("SCHEMA").arg("ADD").arg(field);
    if kind.is_numeric() {
        c.arg("NUMERIC")
    } else {
        c.arg("TAG").arg("SEPARATOR").arg(TAG_SEPARATOR.to_string()).arg("CASESENSITIVE")
    }
}

/// `FT.DROPINDEX idx DD` (also deletes the documents).
pub fn drop_index(index: &str) -> Cmd {
    Cmd::new("FT.DROPINDEX").arg(index).arg("DD")
}

/// Metadata-hash commands.
pub fn meta_get(meta: &str) -> Cmd {
    Cmd::new("HGETALL").arg(meta)
}

/// `HSETNX meta field value`.
pub fn meta_setnx(meta: &str, field: &str, value: &str) -> Cmd {
    Cmd::new("HSETNX").arg(meta).arg(field).arg(value)
}

/// Registered-field entry of the metadata hash.
pub fn meta_field_entry(field: &str) -> String {
    format!("f:{field}")
}

/// What `HGETALL meta` tells us about a collection.
#[derive(Debug, Clone, PartialEq)]
pub struct CollMeta {
    /// Original collection name.
    pub name: String,
    /// Vector dimensions.
    pub dims: usize,
    /// Distance metric.
    pub metric: DistanceMetric,
    /// Indexed metadata attribute names.
    pub fields: BTreeSet<String>,
}

/// Parse `HGETALL` pairs of the metadata hash (`None` when the hash is empty = no collection).
pub fn parse_meta(pairs: &HashMap<String, Vec<u8>>) -> Result<Option<CollMeta>> {
    if pairs.is_empty() {
        return Ok(None);
    }
    let get = |k: &str| pairs.get(k).map(|v| String::from_utf8_lossy(v).into_owned()).ok_or_else(|| NexuraError::VectorStore(format!("collection metadata lacks '{k}'")));
    let dims = get("dims")?.parse::<usize>().map_err(|e| NexuraError::VectorStore(format!("bad dims in collection metadata: {e}")))?;
    let fields = pairs.keys().filter_map(|k| k.strip_prefix("f:")).map(str::to_string).collect();
    Ok(Some(CollMeta { name: get("name")?, dims, metric: parse_metric(&get("metric")?)?, fields }))
}

// ---------------------------------------------------------------------------------------------
// Record storage
// ---------------------------------------------------------------------------------------------

/// Derived indexed fields of a metadata object: `(attribute name, kind, hash value)`.
pub fn derive_fields(metadata: &Map<String, Value>) -> Result<BTreeMap<String, (FieldKind, String)>> {
    let mut out = BTreeMap::new();
    for (k, v) in metadata {
        walk(k, v, &mut out)?;
    }
    Ok(out)
}

fn tag_value_ok(path: &str, s: &str) -> Result<()> {
    if s.contains(TAG_SEPARATOR) {
        return Err(NexuraError::validation(format!("Redis metadata '{path}' contains the reserved separator U+001F")));
    }
    Ok(())
}

fn walk(path: &str, v: &Value, out: &mut BTreeMap<String, (FieldKind, String)>) -> Result<()> {
    if path.is_empty() || path.split('.').any(str::is_empty) {
        return Err(NexuraError::validation(format!("Redis metadata key '{path}' is empty or has an empty segment")));
    }
    if v.is_null() {
        return Ok(());
    }
    out.insert(field_name(path, FieldKind::Exists), (FieldKind::Exists, "1".into()));
    match v {
        Value::String(s) => {
            tag_value_ok(path, s)?;
            // Empty strings cannot be indexed as TAG values; the record still stores them in `metadata`.
            if !s.is_empty() {
                out.insert(field_name(path, FieldKind::Str), (FieldKind::Str, s.clone()));
            }
        }
        Value::Bool(b) => {
            out.insert(field_name(path, FieldKind::Bool), (FieldKind::Bool, b.to_string()));
        }
        Value::Number(n) => {
            let f = n.as_f64().filter(|f| f.is_finite()).ok_or_else(|| NexuraError::validation(format!("Redis metadata '{path}' is not a finite number")))?;
            out.insert(field_name(path, FieldKind::Num), (FieldKind::Num, f.to_string()));
        }
        Value::Array(items) => {
            let mut elems = Vec::new();
            for it in items {
                match it {
                    Value::String(s) if !s.is_empty() => {
                        tag_value_ok(path, s)?;
                        elems.push(format!("s:{s}"));
                    }
                    Value::Bool(b) => elems.push(format!("b:{b}")),
                    Value::Number(n) => {
                        if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                            elems.push(format!("n:{f}"));
                        }
                    }
                    _ => {}
                }
            }
            if !elems.is_empty() {
                out.insert(field_name(path, FieldKind::Array), (FieldKind::Array, elems.join(&TAG_SEPARATOR.to_string())));
            }
        }
        Value::Object(m) => {
            for (k, child) in m {
                walk(&format!("{path}.{k}"), child, out)?;
            }
        }
        Value::Null => {}
    }
    Ok(())
}

/// Typed array-element TAG value for [`FieldKind::Array`] queries (`s:abc`, `n:5`, `b:true`).
pub fn array_element_tag(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(format!("s:{s}")),
        Value::Bool(b) => Some(format!("b:{b}")),
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).map(|f| format!("n:{f}")),
        _ => None,
    }
}

/// Everything needed to write one record.
#[derive(Debug, Clone, PartialEq)]
pub struct UpsertPlan {
    /// Document key.
    pub key: String,
    /// `DEL key` (removes stale derived fields of a replaced record).
    pub del: Cmd,
    /// `HSET key ...`.
    pub hset: Cmd,
    /// Indexed attributes the record needs (must exist in the index before `hset`).
    pub fields: BTreeMap<String, FieldKind>,
}

/// Build the write plan of `record` for a collection with `dims` dimensions.
pub fn upsert_plan(prefix: &str, dims: usize, record: &VectorRecord) -> Result<UpsertPlan> {
    if record.id.is_empty() {
        return Err(NexuraError::validation("vector record id must not be empty"));
    }
    if record.vector.len() != dims {
        return Err(NexuraError::DimensionMismatch { expected: dims, actual: record.vector.len() });
    }
    let derived = derive_fields(&record.metadata)?;
    let key = format!("{prefix}{}", record.id);
    let mut hset = Cmd::new("HSET").arg(&key).arg("id").arg(&record.id);
    if let Some(t) = &record.text {
        hset = hset.arg("text").arg(t);
    }
    hset = hset.arg("metadata").arg(Value::Object(record.metadata.clone()).to_string()).arg(VECTOR_FIELD).arg(vector_bytes(&record.vector));
    let mut fields = BTreeMap::new();
    for (name, (kind, value)) in derived {
        hset = hset.arg(&name).arg(value);
        fields.insert(name, kind);
    }
    Ok(UpsertPlan { del: Cmd::new("DEL").arg(&key), key, hset, fields })
}

/// `HMGET key id text metadata vector`.
pub fn get_command(prefix: &str, id: &str) -> Cmd {
    Cmd::new("HMGET").arg(format!("{prefix}{id}")).arg("id").arg("text").arg("metadata").arg(VECTOR_FIELD)
}

/// `DEL key ..` for ids.
pub fn delete_command(prefix: &str, ids: &[String]) -> Cmd {
    ids.iter().fold(Cmd::new("DEL"), |c, id| c.arg(format!("{prefix}{id}")))
}

/// Build a record from `HMGET key id text metadata vector` (`None` when the key does not exist).
pub fn record_from_hmget(values: &[Option<Vec<u8>>]) -> Result<Option<VectorRecord>> {
    let [id, text, metadata, vector] = values else {
        return Err(NexuraError::VectorStore("HMGET returned an unexpected number of fields".into()));
    };
    let Some(id) = id else { return Ok(None) };
    let fields = HashMap::from([
        ("id".to_string(), id.clone()),
        ("metadata".to_string(), metadata.clone().unwrap_or_else(|| b"{}".to_vec())),
    ]);
    let mut fields = fields;
    if let Some(t) = text {
        fields.insert("text".into(), t.clone());
    }
    if let Some(v) = vector {
        fields.insert(VECTOR_FIELD.into(), v.clone());
    }
    record_from_fields(&fields, "").map(Some)
}

/// Build a record from a field map (`id`, `text`, `metadata`, `vector`).
pub fn record_from_fields(fields: &HashMap<String, Vec<u8>>, fallback_id: &str) -> Result<VectorRecord> {
    let id = fields.get("id").map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_else(|| fallback_id.to_string());
    let metadata = match fields.get("metadata") {
        None => Map::new(),
        Some(b) => match serde_json::from_slice::<Value>(b) {
            Ok(Value::Object(m)) => m,
            Ok(_) => return Err(NexuraError::VectorStore(format!("metadata of '{id}' is not a JSON object"))),
            Err(e) => return Err(NexuraError::VectorStore(format!("metadata of '{id}' is not valid JSON: {e}"))),
        },
    };
    let vector = match fields.get(VECTOR_FIELD) {
        Some(b) => bytes_to_vector(b)?,
        None => Vec::new(),
    };
    Ok(VectorRecord { id, vector, text: fields.get("text").map(|b| String::from_utf8_lossy(b).into_owned()), metadata })
}

// ---------------------------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------------------------

/// `FT.SEARCH` KNN command. `prefilter` is a RediSearch expression (`*` for none).
///
/// Plain form `<pre>=>[KNN k @vector $BLOB AS __nx_dist]`; for HNSW the runtime `EF_RUNTIME` is
/// passed with the documented query-attribute form `[KNN k @vector $BLOB]=>{$EF_RUNTIME: $EF; $YIELD_DISTANCE_AS: __nx_dist}`.
pub fn knn_search(index: &str, prefilter: &str, top_k: usize, vector: &[f32], include_vector: bool, algo: VectorAlgorithm) -> Result<Cmd> {
    if top_k == 0 || top_k > MAX_RESULTS {
        return Err(NexuraError::validation(format!("top_k must be within 1..={MAX_RESULTS} for Redis, got {top_k}")));
    }
    let pre = if prefilter == "*" { "*".to_string() } else { format!("({prefilter})") };
    let (query, mut params): (String, Vec<(&str, Vec<u8>)>) = match algo {
        VectorAlgorithm::Flat => (format!("{pre}=>[KNN {top_k} @{VECTOR_FIELD} $BLOB AS {DIST_FIELD}]"), vec![]),
        VectorAlgorithm::Hnsw { ef_runtime, .. } => (
            format!("{pre}=>[KNN {top_k} @{VECTOR_FIELD} $BLOB]=>{{$EF_RUNTIME: $EF; $YIELD_DISTANCE_AS: {DIST_FIELD}}}"),
            vec![("EF", ef_runtime.max(top_k as u32).to_string().into_bytes())],
        ),
    };
    let mut all = vec![("BLOB", vector_bytes(vector))];
    all.append(&mut params);
    let mut c = Cmd::new("FT.SEARCH").arg(index).arg(query).arg("PARAMS").arg((all.len() * 2).to_string());
    for (k, v) in all {
        c = c.arg(k).arg(v);
    }
    c = c.arg("SORTBY").arg(DIST_FIELD).arg("ASC");
    let mut ret = vec!["id", "text", "metadata", DIST_FIELD];
    if include_vector {
        ret.push(VECTOR_FIELD);
    }
    c = c.arg("RETURN").arg(ret.len().to_string());
    for r in ret {
        c = c.arg(r);
    }
    Ok(c.arg("LIMIT").arg("0").arg(top_k.to_string()).arg("DIALECT").arg("2"))
}

/// `FT.SEARCH idx <expr> LIMIT 0 0 DIALECT 2` (count only).
pub fn count_search(index: &str, expr: &str) -> Cmd {
    Cmd::new("FT.SEARCH").arg(index).arg(expr).arg("LIMIT").arg("0").arg("0").arg("DIALECT").arg("2")
}

/// Parse the total of a `FT.SEARCH` reply.
pub fn parse_count(reply: &Reply) -> Result<usize> {
    match reply {
        Reply::Array(items) => match items.first() {
            Some(Reply::Int(n)) => Ok(usize::try_from(*n).unwrap_or(0)),
            _ => Err(NexuraError::VectorStore("FT.SEARCH reply lacks a total".into())),
        },
        _ => Err(NexuraError::VectorStore("FT.SEARCH reply is not an array".into())),
    }
}

/// Parse a KNN `FT.SEARCH` reply `[total, key, [field, value, ..], ..]` into `(record, score)`.
pub fn parse_knn_reply(reply: &Reply, prefix: &str, metric: DistanceMetric, l2_is_squared: bool) -> Result<Vec<(VectorRecord, f32)>> {
    let Reply::Array(items) = reply else { return Err(NexuraError::VectorStore("FT.SEARCH reply is not an array".into())) };
    let mut out = Vec::new();
    let mut i = 1;
    while i < items.len() {
        let key = items[i].text().ok_or_else(|| NexuraError::VectorStore("FT.SEARCH result key is not a string".into()))?;
        let Some(Reply::Array(flat)) = items.get(i + 1) else {
            return Err(NexuraError::VectorStore("FT.SEARCH result lacks its field list".into()));
        };
        let mut fields: HashMap<String, Vec<u8>> = HashMap::new();
        for pair in flat.chunks(2) {
            if let [Reply::Bytes(k), Reply::Bytes(v)] = pair {
                fields.insert(String::from_utf8_lossy(k).into_owned(), v.clone());
            }
        }
        let dist: f64 = fields
            .get(DIST_FIELD)
            .and_then(|b| String::from_utf8_lossy(b).trim().parse().ok())
            .ok_or_else(|| NexuraError::VectorStore(format!("FT.SEARCH result '{key}' lacks a distance")))?;
        let record = record_from_fields(&fields, key.strip_prefix(prefix).unwrap_or(&key))?;
        out.push((record, score_from_distance(metric, dist, l2_is_squared)));
        i += 2;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn names_are_stable_and_safe() {
        let t = collection_tag("My Docs/ü");
        assert!(t.starts_with("my_docs__"), "{t}");
        assert_ne!(collection_tag("a-b"), collection_tag("a_b"));
        assert_eq!(index_name("x"), "nxidx:x");
        assert_eq!(key_prefix("x"), "nxdoc:x:");
        assert_eq!(meta_key("x"), "nxmeta:x");
        assert!(!meta_key("x").starts_with(&key_prefix("x")));
        let f = field_name("meta.score", FieldKind::Num);
        assert!(f.starts_with("m_meta_score_") && f.ends_with("_n"), "{f}");
        assert_ne!(field_name("a.b", FieldKind::Str), field_name("a_b", FieldKind::Str));
        assert!(field_name("x\"; DROP", FieldKind::Str).chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    }

    #[test]
    fn tag_escaping() {
        assert_eq!(escape_tag("hello world"), "hello\\ world");
        assert_eq!(escape_tag("a-b.c@d|e}{"), "a\\-b\\.c\\@d\\|e\\}\\{");
        assert_eq!(escape_tag("ünï_1"), "ünï_1");
        assert_eq!(escape_tag("n:5"), "n\\:5");
    }

    #[test]
    fn vector_bytes_roundtrip() {
        let b = vector_bytes(&[1.0, -2.5]);
        assert_eq!(b, [0, 0, 128, 63, 0, 0, 32, 192]);
        assert_eq!(bytes_to_vector(&b).unwrap(), vec![1.0, -2.5]);
        assert!(bytes_to_vector(&[1, 2, 3]).is_err());
    }

    #[test]
    fn score_conversion() {
        assert!((score_from_distance(DistanceMetric::Cosine, 0.25, true) - 0.75).abs() < 1e-6);
        assert!((score_from_distance(DistanceMetric::Dot, 1.0 - 2.0, true) - 2.0).abs() < 1e-6);
        assert_eq!(score_from_distance(DistanceMetric::Euclidean, 0.0, true), 1.0);
        assert!((score_from_distance(DistanceMetric::Euclidean, 9.0, true) - 0.25).abs() < 1e-6);
        assert!((score_from_distance(DistanceMetric::Euclidean, 3.0, false) - 0.25).abs() < 1e-6);
        assert_eq!(score_from_distance(DistanceMetric::Cosine, f64::NAN, true), 0.0);
        let (a, b) = ([1.0f32, 0.1], [0.8f32, 0.6]);
        let dot = a[0] * b[0] + a[1] * b[1];
        assert!((score_from_distance(DistanceMetric::Dot, 1.0 - dot as f64, true) - DistanceMetric::Dot.score(&a, &b)).abs() < 1e-6);
    }

    #[test]
    fn ft_create_flat_and_hnsw() {
        let c = create_index("nxidx:t", "nxdoc:t:", 3, DistanceMetric::Cosine, VectorAlgorithm::Flat).unwrap();
        assert_eq!(
            c.strings().join(" "),
            "FT.CREATE nxidx:t ON HASH PREFIX 1 nxdoc:t: SCHEMA vector VECTOR FLAT 6 TYPE FLOAT32 DIM 3 DISTANCE_METRIC COSINE"
        );
        let c = create_index("i", "p:", 8, DistanceMetric::Dot, VectorAlgorithm::Hnsw { m: 16, ef_construction: 200, ef_runtime: 50 }).unwrap();
        assert_eq!(
            c.strings().join(" "),
            "FT.CREATE i ON HASH PREFIX 1 p: SCHEMA vector VECTOR HNSW 12 M 16 EF_CONSTRUCTION 200 EF_RUNTIME 50 TYPE FLOAT32 DIM 8 DISTANCE_METRIC IP"
        );
        assert!(create_index("i", "p", 2, DistanceMetric::Euclidean, VectorAlgorithm::Flat).unwrap().strings().join(" ").ends_with("DISTANCE_METRIC L2"));
        assert!(create_index("i", "p", 0, DistanceMetric::Cosine, VectorAlgorithm::Flat).is_err());
        assert!(create_index("i", "p", MAX_DIMENSIONS + 1, DistanceMetric::Cosine, VectorAlgorithm::Flat).is_err());
        assert!(create_index("i", "p", 3, DistanceMetric::Cosine, VectorAlgorithm::Hnsw { m: 1, ef_construction: 1, ef_runtime: 1 }).is_err());
    }

    #[test]
    fn ft_alter_and_drop() {
        assert_eq!(alter_add_field("i", "f_n", FieldKind::Num).strings().join(" "), "FT.ALTER i SCHEMA ADD f_n NUMERIC");
        assert_eq!(alter_add_field("i", "f_s", FieldKind::Str).strings().join(" "), "FT.ALTER i SCHEMA ADD f_s TAG SEPARATOR \u{1f} CASESENSITIVE");
        assert_eq!(drop_index("i").strings(), ["FT.DROPINDEX", "i", "DD"]);
    }

    #[test]
    fn derives_fields_incl_nested_arrays_and_exists() {
        let m = meta(json!({"lang":"en","year":2020,"flag":true,"tags":["a",2,true,null,{"x":1}],"meta":{"score":5},"note":null,"empty":""}));
        let d = derive_fields(&m).unwrap();
        let get = |p: &str, k: FieldKind| d.get(&field_name(p, k)).map(|(_, v)| v.clone());
        assert_eq!(get("lang", FieldKind::Str).as_deref(), Some("en"));
        assert_eq!(get("year", FieldKind::Num).as_deref(), Some("2020"));
        assert_eq!(get("flag", FieldKind::Bool).as_deref(), Some("true"));
        assert_eq!(get("tags", FieldKind::Array).as_deref(), Some("s:a\u{1f}n:2\u{1f}b:true"));
        assert_eq!(get("meta.score", FieldKind::Num).as_deref(), Some("5"));
        assert_eq!(get("meta", FieldKind::Exists).as_deref(), Some("1"));
        assert_eq!(get("meta.score", FieldKind::Exists).as_deref(), Some("1"));
        assert_eq!(get("note", FieldKind::Exists), None);
        assert_eq!(get("empty", FieldKind::Exists).as_deref(), Some("1"));
        assert_eq!(get("empty", FieldKind::Str), None);
        assert_eq!(get("year", FieldKind::Str), None);
    }

    #[test]
    fn derive_rejects_bad_metadata() {
        assert!(matches!(derive_fields(&meta(json!({"a": "x\u{1f}y"}))), Err(NexuraError::Validation(_))));
        assert!(matches!(derive_fields(&meta(json!({"a": ["x\u{1f}y"]}))), Err(NexuraError::Validation(_))));
        assert!(matches!(derive_fields(&meta(json!({"": 1}))), Err(NexuraError::Validation(_))));
        assert!(matches!(derive_fields(&meta(json!({"a": {"": 1}}))), Err(NexuraError::Validation(_))));
    }

    #[test]
    fn upsert_plan_commands() {
        let rec = VectorRecord::new("doc/1", vec![1.0, 2.0]).with_text("hi").with_metadata(meta(json!({"lang":"en"})));
        let p = upsert_plan("nxdoc:t:", 2, &rec).unwrap();
        assert_eq!(p.key, "nxdoc:t:doc/1");
        assert_eq!(p.del.strings(), ["DEL", "nxdoc:t:doc/1"]);
        let s = p.hset.strings();
        assert_eq!(&s[..8], ["HSET", "nxdoc:t:doc/1", "id", "doc/1", "text", "hi", "metadata", "{\"lang\":\"en\"}"]);
        assert_eq!(p.hset.0[9], vector_bytes(&[1.0, 2.0]));
        assert_eq!(s[8], "vector");
        let names: Vec<_> = p.fields.keys().cloned().collect();
        assert_eq!(names.len(), 2);
        assert!(s.contains(&field_name("lang", FieldKind::Str)) && s.contains(&"en".to_string()));
        let no_text = upsert_plan("p:", 1, &VectorRecord::new("a", vec![0.5])).unwrap();
        assert!(!no_text.hset.strings().contains(&"text".to_string()));
        assert!(matches!(upsert_plan("p:", 3, &rec), Err(NexuraError::DimensionMismatch { expected: 3, actual: 2 })));
        assert!(matches!(upsert_plan("p:", 1, &VectorRecord::new("", vec![1.0])), Err(NexuraError::Validation(_))));
    }

    #[test]
    fn knn_flat_unfiltered_and_filtered() {
        let c = knn_search("nxidx:t", "*", 5, &[1.0], false, VectorAlgorithm::Flat).unwrap();
        let s = c.strings();
        assert_eq!(s[..3], ["FT.SEARCH", "nxidx:t", "*=>[KNN 5 @vector $BLOB AS __nx_dist]"]);
        assert_eq!(s[3..5], ["PARAMS", "2"]);
        assert_eq!(s[5], "BLOB");
        assert_eq!(c.0[6], vector_bytes(&[1.0]));
        assert_eq!(s[7..].join(" "), "SORTBY __nx_dist ASC RETURN 4 id text metadata __nx_dist LIMIT 0 5 DIALECT 2");
        let c = knn_search("i", "@a:{x}", 2, &[1.0, 2.0], true, VectorAlgorithm::Flat).unwrap();
        assert_eq!(c.strings()[2], "(@a:{x})=>[KNN 2 @vector $BLOB AS __nx_dist]");
        assert!(c.strings().join(" ").contains("RETURN 5 id text metadata __nx_dist vector"));
    }

    #[test]
    fn knn_hnsw_uses_ef_runtime_param() {
        let c = knn_search("i", "*", 200, &[1.0], false, VectorAlgorithm::Hnsw { m: 16, ef_construction: 200, ef_runtime: 100 }).unwrap();
        let s = c.strings();
        assert_eq!(s[2], "*=>[KNN 200 @vector $BLOB]=>{$EF_RUNTIME: $EF; $YIELD_DISTANCE_AS: __nx_dist}");
        assert_eq!(s[4], "4");
        assert_eq!((s[7].as_str(), s[8].as_str()), ("EF", "200")); // EF raised to at least k
    }

    #[test]
    fn knn_bounds() {
        assert!(matches!(knn_search("i", "*", 0, &[1.0], false, VectorAlgorithm::Flat), Err(NexuraError::Validation(_))));
        assert!(matches!(knn_search("i", "*", MAX_RESULTS + 1, &[1.0], false, VectorAlgorithm::Flat), Err(NexuraError::Validation(_))));
    }

    #[test]
    fn count_get_delete_commands() {
        assert_eq!(count_search("i", "*").strings().join(" "), "FT.SEARCH i * LIMIT 0 0 DIALECT 2");
        assert_eq!(get_command("p:", "a b").strings().join("|"), "HMGET|p:a b|id|text|metadata|vector");
        assert_eq!(delete_command("p:", &["a".into(), "b".into()]).strings(), ["DEL", "p:a", "p:b"]);
        assert_eq!(meta_get("m").strings(), ["HGETALL", "m"]);
        assert_eq!(meta_setnx("m", "dims", "3").strings(), ["HSETNX", "m", "dims", "3"]);
        assert_eq!(meta_field_entry("x"), "f:x");
    }

    fn b(s: &str) -> Reply {
        Reply::Bytes(s.as_bytes().to_vec())
    }

    #[test]
    fn parses_knn_reply() {
        let reply = Reply::Array(vec![
            Reply::Int(2),
            b("nxdoc:t:doc/1"),
            Reply::Array(vec![
                b("id"), b("doc/1"), b("text"), b("hello"), b("metadata"), b("{\"i\":1}"), b("__nx_dist"), b("0.25"),
                b("vector"), Reply::Bytes(vector_bytes(&[1.0, 2.0])),
            ]),
            b("nxdoc:t:x"),
            Reply::Array(vec![b("metadata"), b("{}"), b("__nx_dist"), b("1")]),
        ]);
        let got = parse_knn_reply(&reply, "nxdoc:t:", DistanceMetric::Cosine, true).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0.id, "doc/1");
        assert_eq!(got[0].0.text.as_deref(), Some("hello"));
        assert_eq!(got[0].0.vector, vec![1.0, 2.0]);
        assert_eq!(got[0].0.metadata.get("i"), Some(&json!(1)));
        assert!((got[0].1 - 0.75).abs() < 1e-6);
        assert_eq!(got[1].0.id, "x"); // falls back to the key without prefix
        assert!(got[1].0.text.is_none() && got[1].0.vector.is_empty());
        assert_eq!(got[1].1, 0.0);
        assert_eq!(parse_knn_reply(&Reply::Array(vec![Reply::Int(0)]), "p", DistanceMetric::Cosine, true).unwrap().len(), 0);
    }

    #[test]
    fn rejects_malformed_replies() {
        assert!(parse_knn_reply(&Reply::Nil, "p", DistanceMetric::Cosine, true).is_err());
        let no_dist = Reply::Array(vec![Reply::Int(1), b("k"), Reply::Array(vec![b("id"), b("k")])]);
        assert!(parse_knn_reply(&no_dist, "p", DistanceMetric::Cosine, true).is_err());
        let no_fields = Reply::Array(vec![Reply::Int(1), b("k")]);
        assert!(parse_knn_reply(&no_fields, "p", DistanceMetric::Cosine, true).is_err());
        assert_eq!(parse_count(&Reply::Array(vec![Reply::Int(7)])).unwrap(), 7);
        assert!(parse_count(&Reply::Array(vec![])).is_err());
        assert!(parse_count(&Reply::Int(1)).is_err());
    }

    #[test]
    fn hmget_and_meta_parsing() {
        assert_eq!(record_from_hmget(&[None, None, None, None]).unwrap(), None);
        let r = record_from_hmget(&[Some(b"a".to_vec()), None, Some(b"{\"k\":true}".to_vec()), Some(vector_bytes(&[3.0]))]).unwrap().unwrap();
        assert_eq!((r.id.as_str(), r.text.clone(), r.vector.clone()), ("a", None, vec![3.0]));
        assert_eq!(r.metadata.get("k"), Some(&json!(true)));
        assert!(record_from_hmget(&[None]).is_err());
        assert!(record_from_hmget(&[Some(b"a".to_vec()), None, Some(b"[1]".to_vec()), None]).is_err());

        let mut pairs: HashMap<String, Vec<u8>> = HashMap::new();
        assert_eq!(parse_meta(&pairs).unwrap(), None);
        pairs.insert("name".into(), b"docs".to_vec());
        pairs.insert("dims".into(), b"3".to_vec());
        pairs.insert("metric".into(), b"euclidean".to_vec());
        pairs.insert("f:m_a_1_s".into(), b"1".to_vec());
        let m = parse_meta(&pairs).unwrap().unwrap();
        assert_eq!((m.name.as_str(), m.dims, m.metric), ("docs", 3, DistanceMetric::Euclidean));
        assert!(m.fields.contains("m_a_1_s"));
        pairs.insert("dims".into(), b"x".to_vec());
        assert!(parse_meta(&pairs).is_err());
        for mt in [DistanceMetric::Cosine, DistanceMetric::Dot, DistanceMetric::Euclidean] {
            assert_eq!(parse_metric(metric_name(mt)).unwrap(), mt);
        }
    }
}
