//! The [`VectorStore`] implementation sending the commands built in [`crate::commands`].
//!
//! Layout per collection `c` with tag `T = collection_tag(c)`: index `nxidx:T` over HASH keys
//! with prefix `nxdoc:T:`, and a metadata hash `nxmeta:T` (`name`, `dims`, `metric` and one
//! `f:<attribute>` entry per indexed metadata attribute). Writes use `MULTI`/`EXEC` (`DEL` +
//! `HSET`) so replacing a record never leaves stale indexed fields; RediSearch indexes hashes
//! synchronously, so acknowledged writes are visible to the next query. Metadata attributes are
//! added to the index lazily with `FT.ALTER ... SCHEMA ADD` the first time a key/type appears.

use std::collections::{BTreeSet, HashMap, HashSet};

use async_trait::async_trait;
use nexura_core::http::safe_error_snippet;
use nexura_core::vectorstore::validate_records;
use nexura_core::{
    CollectionConfig, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use redis::aio::MultiplexedConnection;
use tokio::sync::OnceCell;

use crate::commands::{self, Cmd, CollMeta, Reply};
use crate::config::RedisConfig;
use crate::filter::{to_redis_query, Query};

const PROVIDER: &str = "redis";
const PIPELINE_CHUNK: usize = 200;
const DELETE_CHUNK: usize = 500;

/// A [`VectorStore`] backed by Redis Stack / Redis 8 (RediSearch vector fields).
pub struct RedisStore {
    config: RedisConfig,
    conn: OnceCell<MultiplexedConnection>,
}

impl std::fmt::Debug for RedisStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisStore").field("config", &self.config).finish()
    }
}

/// Classify a Redis failure (pure, unit-tested). `code` is the error prefix (`NOAUTH`, `ERR`, ..).
pub(crate) fn classify(code: Option<&str>, message: &str, secrets: &[&str]) -> NexuraError {
    let shown = safe_error_snippet(message, secrets);
    let lower = message.to_lowercase();
    match code {
        Some("NOAUTH" | "WRONGPASS" | "NOPERM") => NexuraError::ProviderAuth { provider: PROVIDER.into(), message: shown },
        _ if lower.contains("unknown index name") || lower.contains("no such index") => NexuraError::NotFound(shown),
        _ => NexuraError::VectorStore(shown),
    }
}

fn is_benign(message: &str, needles: &[&str]) -> bool {
    let lower = message.to_lowercase();
    needles.iter().any(|n| lower.contains(n))
}

fn to_redis_cmd(c: &Cmd) -> redis::Cmd {
    let mut out = redis::cmd(&String::from_utf8_lossy(&c.0[0]));
    for a in &c.0[1..] {
        out.arg(a.as_slice());
    }
    out
}

fn to_reply(v: &redis::Value) -> Reply {
    use redis::Value as V;
    match v {
        V::Int(i) => Reply::Int(*i),
        V::BulkString(b) => Reply::Bytes(b.clone()),
        V::SimpleString(s) => Reply::Bytes(s.as_bytes().to_vec()),
        V::Okay => Reply::Bytes(b"OK".to_vec()),
        V::Array(a) | V::Set(a) => Reply::Array(a.iter().map(to_reply).collect()),
        V::Map(m) => Reply::Array(m.iter().flat_map(|(k, v)| [to_reply(k), to_reply(v)]).collect()),
        V::Double(d) => Reply::Bytes(d.to_string().into_bytes()),
        _ => Reply::Nil,
    }
}

fn check_query_vector(v: &[f32]) -> Result<()> {
    if v.is_empty() || v.iter().any(|x| !x.is_finite()) {
        return Err(NexuraError::validation("query vector must be non-empty and finite"));
    }
    Ok(())
}

impl RedisStore {
    /// Store connecting lazily (on first use).
    pub fn new(config: RedisConfig) -> Self {
        Self { config, conn: OnceCell::new() }
    }

    /// Store using `REDIS_URL`.
    pub fn from_env() -> Self {
        Self::new(RedisConfig::from_env())
    }

    /// Store over an existing multiplexed connection.
    pub fn with_connection(config: RedisConfig, conn: MultiplexedConnection) -> Self {
        let cell = OnceCell::new();
        let _ = cell.set(conn);
        Self { config, conn: cell }
    }

    /// The configuration in use.
    pub fn config(&self) -> &RedisConfig {
        &self.config
    }

    fn err(&self, e: redis::RedisError) -> NexuraError {
        classify(e.code(), &e.to_string(), &[self.config.url.as_str()])
    }

    async fn conn(&self) -> Result<MultiplexedConnection> {
        let c = self
            .conn
            .get_or_try_init(|| async {
                let client = redis::Client::open(self.config.url.as_str()).map_err(|e| self.err(e))?;
                client.get_multiplexed_async_connection().await.map_err(|e| self.err(e))
            })
            .await?;
        Ok(c.clone())
    }

    async fn run<T: redis::FromRedisValue>(&self, cmd: &Cmd) -> Result<T> {
        let mut c = self.conn().await?;
        to_redis_cmd(cmd).query_async(&mut c).await.map_err(|e| self.err(e))
    }

    async fn pipeline(&self, cmds: &[&Cmd], atomic: bool) -> Result<Vec<redis::Value>> {
        let mut p = redis::pipe();
        if atomic {
            p.atomic();
        }
        for c in cmds {
            p.add_command(to_redis_cmd(c));
        }
        let mut c = self.conn().await?;
        let v: redis::Value = p.query_async(&mut c).await.map_err(|e| self.err(e))?;
        Ok(match v {
            redis::Value::Array(a) => a,
            other => vec![other],
        })
    }

    async fn meta(&self, tag: &str) -> Result<Option<CollMeta>> {
        let pairs: HashMap<String, Vec<u8>> = self.run(&commands::meta_get(&commands::meta_key(tag))).await?;
        commands::parse_meta(&pairs)
    }

    async fn require(&self, collection: &str) -> Result<(String, CollMeta)> {
        let tag = commands::collection_tag(collection);
        let meta = self.meta(&tag).await?.ok_or_else(|| NexuraError::NotFound(format!("collection '{collection}' does not exist")))?;
        Ok((tag, meta))
    }

    fn query(filter: Option<&Filter>, known: &BTreeSet<String>) -> Result<Query> {
        match filter {
            Some(f) => to_redis_query(f, known),
            None => Ok(Query::MatchAll),
        }
    }
}

#[async_trait]
impl VectorStore for RedisStore {
    fn backend(&self) -> &'static str {
        "redis"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        if config.name.is_empty() {
            return Err(NexuraError::validation("collection name must not be empty"));
        }
        let tag = commands::collection_tag(&config.name);
        let create = commands::create_index(&commands::index_name(&tag), &commands::key_prefix(&tag), config.dimensions, config.metric, self.config.algorithm)?;
        let verify = |m: &CollMeta| -> Result<()> {
            if m.dims != config.dimensions {
                return Err(NexuraError::DimensionMismatch { expected: m.dims, actual: config.dimensions });
            }
            if m.metric != config.metric {
                return Err(NexuraError::validation(format!("collection '{}' exists with metric {:?}, requested {:?}", config.name, m.metric, config.metric)));
            }
            Ok(())
        };
        if let Some(m) = self.meta(&tag).await? {
            return verify(&m);
        }
        match self.run::<redis::Value>(&create).await {
            Ok(_) => {}
            Err(e) if is_benign(&e.to_string(), &["index already exists"]) => {}
            Err(e) => return Err(e),
        }
        let key = commands::meta_key(&tag);
        let sets = [
            commands::meta_setnx(&key, "name", &config.name),
            commands::meta_setnx(&key, "dims", &config.dimensions.to_string()),
            commands::meta_setnx(&key, "metric", commands::metric_name(config.metric)),
        ];
        self.pipeline(&sets.iter().collect::<Vec<_>>(), true).await?;
        let m = self.meta(&tag).await?.ok_or_else(|| NexuraError::VectorStore("collection metadata missing after creation".into()))?;
        verify(&m)
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        let tag = commands::collection_tag(name);
        match self.run::<redis::Value>(&commands::drop_index(&commands::index_name(&tag))).await {
            Ok(_) => {}
            Err(e) if matches!(e, NexuraError::NotFound(_)) || is_benign(&e.to_string(), &["unknown index name", "no such index"]) => {}
            Err(e) => return Err(e),
        }
        let _: i64 = self.run(&Cmd::new("DEL").arg(commands::meta_key(&tag))).await?;
        Ok(())
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        Ok(self.meta(&commands::collection_tag(name)).await?.is_some())
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        validate_records(&records, None)?;
        if records.is_empty() {
            return Ok(0);
        }
        let (tag, meta) = self.require(collection).await?;
        validate_records(&records, Some(meta.dims))?;
        let prefix = commands::key_prefix(&tag);
        let plans = records.iter().map(|r| commands::upsert_plan(&prefix, meta.dims, r)).collect::<Result<Vec<_>>>()?;

        // Register new metadata attributes in the index before writing records that use them.
        let mut needed: Vec<(&String, &commands::FieldKind)> = Vec::new();
        let mut seen = HashSet::new();
        for p in &plans {
            for (name, kind) in &p.fields {
                if !meta.fields.contains(name) && seen.insert(name.clone()) {
                    needed.push((name, kind));
                }
            }
        }
        let index = commands::index_name(&tag);
        let meta_key = commands::meta_key(&tag);
        for (name, kind) in needed {
            match self.run::<redis::Value>(&commands::alter_add_field(&index, name, *kind)).await {
                Ok(_) => {}
                Err(e) if is_benign(&e.to_string(), &["duplicate field", "already exists"]) => {}
                Err(e) => return Err(e),
            }
            let _: i64 = self.run(&commands::meta_setnx(&meta_key, &commands::meta_field_entry(name), "1")).await?;
        }

        for chunk in plans.chunks(PIPELINE_CHUNK) {
            let cmds: Vec<&Cmd> = chunk.iter().flat_map(|p| [&p.del, &p.hset]).collect();
            self.pipeline(&cmds, true).await?;
        }
        Ok(records.iter().map(|r| r.id.as_str()).collect::<HashSet<_>>().len())
    }

    async fn search(&self, collection: &str, query: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        check_query_vector(&query.vector)?;
        let (tag, meta) = self.require(collection).await?;
        if query.vector.len() != meta.dims {
            return Err(NexuraError::DimensionMismatch { expected: meta.dims, actual: query.vector.len() });
        }
        if query.top_k == 0 {
            return Ok(vec![]);
        }
        let Some(expr) = Self::query(query.filter.as_ref(), &meta.fields)?.expr() else { return Ok(vec![]) };
        let cmd = commands::knn_search(&commands::index_name(&tag), &expr, query.top_k, &query.vector, query.include_vectors, self.config.algorithm)?;
        let reply: redis::Value = self.run(&cmd).await?;
        let hits = commands::parse_knn_reply(&to_reply(&reply), &commands::key_prefix(&tag), meta.metric, self.config.l2_is_squared)?;
        Ok(hits
            .into_iter()
            .filter(|(_, score)| query.min_score.is_none_or(|m| *score >= m))
            .map(|(record, score)| VectorSearchResult { record, score })
            .collect())
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let (tag, _) = self.require(collection).await?;
        let prefix = commands::key_prefix(&tag);
        let mut seen = HashSet::new();
        let unique: Vec<&String> = ids.iter().filter(|i| seen.insert(i.as_str())).collect();
        let mut out = Vec::new();
        for chunk in unique.chunks(PIPELINE_CHUNK) {
            let cmds: Vec<Cmd> = chunk.iter().map(|id| commands::get_command(&prefix, id)).collect();
            let replies = self.pipeline(&cmds.iter().collect::<Vec<_>>(), false).await?;
            for r in replies {
                let Reply::Array(fields) = to_reply(&r) else { continue };
                let values: Vec<Option<Vec<u8>>> = fields.into_iter().map(|f| if let Reply::Bytes(b) = f { Some(b) } else { None }).collect();
                if let Some(rec) = commands::record_from_hmget(&values)? {
                    out.push(rec);
                }
            }
        }
        Ok(out)
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let (tag, _) = self.require(collection).await?;
        let prefix = commands::key_prefix(&tag);
        let mut removed = 0usize;
        for chunk in ids.chunks(DELETE_CHUNK) {
            let n: i64 = self.run(&commands::delete_command(&prefix, chunk)).await?;
            removed += usize::try_from(n).unwrap_or(0);
        }
        Ok(removed)
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        let (tag, meta) = self.require(collection).await?;
        let Some(expr) = Self::query(filter, &meta.fields)?.expr() else { return Ok(0) };
        let reply: redis::Value = self.run(&commands::count_search(&commands::index_name(&tag), &expr)).await?;
        commands::parse_count(&to_reply(&reply))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn error_classification() {
        assert!(matches!(classify(Some("NOAUTH"), "Authentication required", &[]), NexuraError::ProviderAuth { .. }));
        assert!(matches!(classify(Some("WRONGPASS"), "invalid username-password pair", &[]), NexuraError::ProviderAuth { .. }));
        assert!(matches!(classify(Some("ERR"), "Unknown index name", &[]), NexuraError::NotFound(_)));
        assert!(matches!(classify(Some("ERR"), "idx: no such index", &[]), NexuraError::NotFound(_)));
        let e = classify(Some("ERR"), "boom redis://u:pw@h", &["redis://u:pw@h"]);
        assert!(!e.to_string().contains("pw@h"), "{e}");
        assert!(is_benign("Index already exists", &["index already exists"]));
        assert!(!is_benign("other", &["index already exists"]));
    }

    #[test]
    fn reply_conversion() {
        use redis::Value as V;
        let v = V::Array(vec![V::Int(2), V::BulkString(b"k".to_vec()), V::Array(vec![V::BulkString(b"a".to_vec()), V::Nil]), V::Okay]);
        assert_eq!(
            to_reply(&v),
            Reply::Array(vec![Reply::Int(2), Reply::Bytes(b"k".to_vec()), Reply::Array(vec![Reply::Bytes(b"a".to_vec()), Reply::Nil]), Reply::Bytes(b"OK".to_vec())])
        );
        let c = Cmd::new("HSET").arg("k").arg([0u8, 255]);
        assert_eq!(to_redis_cmd(&c).args_iter().count(), 3);
    }

    #[test]
    fn debug_masks_password() {
        let s = RedisStore::new(RedisConfig::new("redis://u:hunter2@h:6379"));
        assert!(!format!("{s:?}").contains("hunter2"));
        assert_eq!(s.backend(), "redis");
    }

    // Validation precedes any connection attempt, so these pass without a server.
    fn offline() -> RedisStore {
        RedisStore::new(RedisConfig::new("redis://127.0.0.1:1"))
    }

    #[tokio::test]
    async fn validates_offline() {
        let s = offline();
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("", 3)).await, Err(NexuraError::Validation(_))));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("c", 0)).await, Err(NexuraError::Validation(_))));
        assert_eq!(s.upsert("c", vec![]).await.unwrap(), 0);
        assert!(matches!(s.upsert("c", vec![VectorRecord::new("", vec![1.0])]).await, Err(NexuraError::Validation(_))));
        assert!(matches!(s.search("c", &VectorSearchQuery::new(vec![f32::NAN], 3)).await, Err(NexuraError::Validation(_))));
        assert_eq!(s.get("c", &[]).await.unwrap(), vec![]);
        assert_eq!(s.delete("c", &[]).await.unwrap(), 0);
    }

    /// Needs Redis Stack / Redis 8 with the search module:
    /// `NEXURA_TEST_REDIS_URL=redis://127.0.0.1:6379 cargo test -p nexura-redis -- --ignored`.
    #[tokio::test]
    #[ignore = "requires a live Redis Stack / Redis 8"]
    async fn live_conformance() {
        let Some(url) = std::env::var("NEXURA_TEST_REDIS_URL").ok().filter(|v| !v.trim().is_empty()) else {
            eprintln!("NEXURA_TEST_REDIS_URL not set; skipping");
            return;
        };
        nexura_vectorstores::conformance::run_conformance(Arc::new(RedisStore::new(RedisConfig::new(url)))).await.unwrap();
    }
}
