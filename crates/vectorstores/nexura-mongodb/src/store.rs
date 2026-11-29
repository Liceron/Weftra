//! The [`VectorStore`] implementation running the documents from [`crate::ops`] /
//! [`crate::filter`] with the official `mongodb` driver (3.x).
//!
//! Layout: one MongoDB collection per Nexura collection (`_id` = record id, `embedding`,
//! `text`, `metadata`), one Atlas `vectorSearch` index named `nexura_vector_index` on it, and a
//! registry collection holding `{_id: name, collection, dimensions, similarity}` for dimension
//! checks. Atlas search indexes are updated asynchronously: new documents become searchable
//! after a short delay (see [`MongoDbConfig::settle_delay`]); `get`, `delete` and `count` read
//! the collection directly and are immediately consistent.

use std::collections::HashSet;
use std::time::Instant;

use async_trait::async_trait;
use futures::TryStreamExt;
use mongodb::bson::{self, doc, Document};
use mongodb::error::ErrorKind;
use mongodb::{Client, Database};
use nexura_core::http::safe_error_snippet;
use nexura_core::vectorstore::validate_records;
use nexura_core::{
    CollectionConfig, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use serde_json::Value;
use tokio::sync::OnceCell;

use crate::config::MongoDbConfig;
use crate::filter::{to_mql_filter, FilterMode};
use crate::ops::{self, RegistryEntry, SearchParams};

const PROVIDER: &str = "mongodb";
const WRITE_CONCURRENCY: usize = 64;

/// A [`VectorStore`] backed by MongoDB Atlas Vector Search.
pub struct MongoDbStore {
    config: MongoDbConfig,
    client: OnceCell<Client>,
}

impl std::fmt::Debug for MongoDbStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MongoDbStore").field("config", &self.config).finish()
    }
}

/// Classify a driver failure (pure, unit-tested). Codes: 13 Unauthorized, 18 AuthenticationFailed,
/// 26 NamespaceNotFound, 59 CommandNotFound.
pub(crate) fn classify(code: Option<i32>, is_auth: bool, message: &str, secrets: &[&str]) -> NexuraError {
    let shown = safe_error_snippet(message, secrets);
    if is_auth || matches!(code, Some(13 | 18)) {
        NexuraError::ProviderAuth { provider: PROVIDER.into(), message: shown }
    } else if code == Some(26) {
        NexuraError::NotFound(shown)
    } else if code == Some(59) || message.contains("SearchNotEnabled") {
        NexuraError::Capability { provider: PROVIDER.into(), capability: "Atlas Vector Search (needs MongoDB Atlas or an Atlas local deployment)".into() }
    } else {
        NexuraError::VectorStore(match code {
            Some(c) => format!("mongodb error {c}: {shown}"),
            None => shown,
        })
    }
}

fn error_code(e: &mongodb::error::Error) -> Option<i32> {
    match e.kind.as_ref() {
        ErrorKind::Command(c) => Some(c.code),
        ErrorKind::Write(mongodb::error::WriteFailure::WriteError(w)) => Some(w.code),
        _ => None,
    }
}

fn to_doc(v: &Value) -> Result<Document> {
    bson::to_document(v).map_err(|e| NexuraError::VectorStore(format!("cannot convert document to BSON: {e}")))
}

fn from_doc(d: Document) -> Result<Value> {
    bson::from_document::<Value>(d).map_err(|e| NexuraError::VectorStore(format!("cannot read BSON document: {e}")))
}

fn dedup_last_wins(records: Vec<VectorRecord>) -> Vec<VectorRecord> {
    let mut idx = std::collections::HashMap::new();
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

impl MongoDbStore {
    /// Store connecting lazily (on first use).
    pub fn new(config: MongoDbConfig) -> Self {
        Self { config, client: OnceCell::new() }
    }

    /// Store using `MONGODB_URI` / `MONGODB_DATABASE`.
    pub fn from_env() -> Self {
        Self::new(MongoDbConfig::from_env())
    }

    /// Store over an existing client.
    pub fn with_client(config: MongoDbConfig, client: Client) -> Self {
        let cell = OnceCell::new();
        let _ = cell.set(client);
        Self { config, client: cell }
    }

    /// The configuration in use.
    pub fn config(&self) -> &MongoDbConfig {
        &self.config
    }

    fn err(&self, e: mongodb::error::Error) -> NexuraError {
        let is_auth = matches!(e.kind.as_ref(), ErrorKind::Authentication { .. });
        classify(error_code(&e), is_auth, &e.to_string(), &[self.config.uri.as_str()])
    }

    async fn db(&self) -> Result<Database> {
        let client = self.client.get_or_try_init(|| async { Client::with_uri_str(&self.config.uri).await.map_err(|e| self.err(e)) }).await?;
        Ok(client.database(&self.config.database))
    }

    async fn registry_entry(&self, name: &str) -> Result<Option<RegistryEntry>> {
        let db = self.db().await?;
        let found = db.collection::<Document>(&self.config.registry_collection).find_one(doc! {"_id": name}).await.map_err(|e| self.err(e))?;
        found.map(|d| ops::parse_registry(&from_doc(d)?)).transpose()
    }

    async fn require(&self, name: &str) -> Result<RegistryEntry> {
        self.registry_entry(name).await?.ok_or_else(|| NexuraError::NotFound(format!("collection '{name}' does not exist")))
    }

    async fn settle(&self) {
        if let Some(d) = self.config.settle_delay {
            tokio::time::sleep(d).await;
        }
    }

    async fn wait_until_queryable(&self, db: &Database, collection: &str) -> Result<()> {
        let started = Instant::now();
        let pipeline = ops::list_search_index_pipeline().iter().map(to_doc).collect::<Result<Vec<_>>>()?;
        loop {
            let cursor = db.collection::<Document>(collection).aggregate(pipeline.clone()).await.map_err(|e| self.err(e))?;
            let docs: Vec<Document> = cursor.try_collect().await.map_err(|e| self.err(e))?;
            let values = docs.into_iter().map(from_doc).collect::<Result<Vec<_>>>()?;
            if ops::index_queryable(&values) {
                return Ok(());
            }
            if started.elapsed() >= self.config.index_ready_timeout {
                return Err(NexuraError::ProviderTimeout { provider: PROVIDER.into(), seconds: self.config.index_ready_timeout.as_secs_f64() });
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }
}

#[async_trait]
impl VectorStore for MongoDbStore {
    fn backend(&self) -> &'static str {
        "mongodb"
    }

    async fn ensure_collection(&self, config: &CollectionConfig) -> Result<()> {
        if config.name.is_empty() {
            return Err(NexuraError::validation("collection name must not be empty"));
        }
        let coll_name = ops::collection_name(&self.config.collection_prefix, &config.name);
        let command = to_doc(&ops::create_search_index_command(&coll_name, config.dimensions, config.metric, &self.config.filter_fields)?)?;
        let registry = to_doc(&ops::registry_doc(&config.name, &coll_name, config.dimensions, config.metric))?;
        let verify = |e: &RegistryEntry| -> Result<()> {
            if e.dims != config.dimensions {
                return Err(NexuraError::DimensionMismatch { expected: e.dims, actual: config.dimensions });
            }
            if e.metric != config.metric {
                return Err(NexuraError::validation(format!("collection '{}' exists with metric {:?}, requested {:?}", config.name, e.metric, config.metric)));
            }
            Ok(())
        };
        if let Some(e) = self.registry_entry(&config.name).await? {
            return verify(&e);
        }
        let db = self.db().await?;
        match db.create_collection(&coll_name).await {
            Ok(()) => {}
            Err(e) if error_code(&e) == Some(48) => {} // NamespaceExists
            Err(e) => return Err(self.err(e)),
        }
        match db.run_command(command).await {
            Ok(_) => {}
            Err(e) if error_code(&e) == Some(68) || e.to_string().to_lowercase().contains("already exists") => {}
            Err(e) => return Err(self.err(e)),
        }
        self.wait_until_queryable(&db, &coll_name).await?;
        match db.collection::<Document>(&self.config.registry_collection).insert_one(registry).await {
            Ok(_) => Ok(()),
            Err(e) if error_code(&e) == Some(11000) => match self.registry_entry(&config.name).await? {
                Some(existing) => verify(&existing),
                None => Err(self.err(e)),
            },
            Err(e) => Err(self.err(e)),
        }
    }

    async fn delete_collection(&self, name: &str) -> Result<()> {
        let Some(entry) = self.registry_entry(name).await? else { return Ok(()) };
        let db = self.db().await?;
        db.collection::<Document>(&entry.collection).drop().await.map_err(|e| self.err(e))?;
        db.collection::<Document>(&self.config.registry_collection).delete_one(doc! {"_id": name}).await.map_err(|e| self.err(e))?;
        Ok(())
    }

    async fn collection_exists(&self, name: &str) -> Result<bool> {
        Ok(self.registry_entry(name).await?.is_some())
    }

    async fn upsert(&self, collection: &str, records: Vec<VectorRecord>) -> Result<usize> {
        validate_records(&records, None)?;
        if records.is_empty() {
            return Ok(0);
        }
        let entry = self.require(collection).await?;
        validate_records(&records, Some(entry.dims))?;
        let records = dedup_last_wins(records);
        let docs = records.iter().map(|r| Ok((r.id.clone(), to_doc(&ops::record_document(r)?)?))).collect::<Result<Vec<_>>>()?;
        let coll = self.db().await?.collection::<Document>(&entry.collection);
        for chunk in docs.chunks(WRITE_CONCURRENCY) {
            futures::future::try_join_all(chunk.iter().map(|(id, d)| {
                let coll = coll.clone();
                let (id, d) = (id.clone(), d.clone());
                async move { coll.replace_one(doc! {"_id": id}, d).upsert(true).await }
            }))
            .await
            .map_err(|e| self.err(e))?;
        }
        self.settle().await;
        Ok(records.len())
    }

    async fn search(&self, collection: &str, query: &VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        if query.vector.is_empty() || query.vector.iter().any(|x| !x.is_finite()) {
            return Err(NexuraError::validation("query vector must be non-empty and finite"));
        }
        let entry = self.require(collection).await?;
        if query.vector.len() != entry.dims {
            return Err(NexuraError::DimensionMismatch { expected: entry.dims, actual: query.vector.len() });
        }
        if query.top_k == 0 {
            return Ok(vec![]);
        }
        let filter = match &query.filter {
            Some(f) => Some(to_mql_filter(f, FilterMode::VectorSearch { allowed_fields: &self.config.filter_fields })?),
            None => None,
        };
        let pipeline = ops::search_pipeline(&SearchParams {
            vector: &query.vector,
            top_k: query.top_k,
            filter,
            exact: self.config.exact,
            candidates_multiplier: self.config.candidates_multiplier,
            include_vectors: query.include_vectors,
        })?
        .iter()
        .map(to_doc)
        .collect::<Result<Vec<_>>>()?;
        let coll = self.db().await?.collection::<Document>(&entry.collection);
        let docs: Vec<Document> = coll.aggregate(pipeline).await.map_err(|e| self.err(e))?.try_collect().await.map_err(|e| self.err(e))?;
        let values = docs.into_iter().map(from_doc).collect::<Result<Vec<_>>>()?;
        Ok(ops::parse_hits(&values, entry.metric, self.config.euclidean_score_squared)?
            .into_iter()
            .filter(|(_, s)| query.min_score.is_none_or(|m| *s >= m))
            .map(|(record, score)| VectorSearchResult { record, score })
            .collect())
    }

    async fn get(&self, collection: &str, ids: &[String]) -> Result<Vec<VectorRecord>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let entry = self.require(collection).await?;
        let mut seen = HashSet::new();
        let unique: Vec<String> = ids.iter().filter(|i| seen.insert(i.as_str())).cloned().collect();
        let coll = self.db().await?.collection::<Document>(&entry.collection);
        let docs: Vec<Document> = coll.find(to_doc(&ops::ids_filter(&unique))?).await.map_err(|e| self.err(e))?.try_collect().await.map_err(|e| self.err(e))?;
        let records = docs.into_iter().map(|d| ops::record_from_doc(&from_doc(d)?)).collect::<Result<Vec<_>>>()?;
        Ok(ops::order_records_by_ids(ids, records))
    }

    async fn delete(&self, collection: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let entry = self.require(collection).await?;
        let coll = self.db().await?.collection::<Document>(&entry.collection);
        let res = coll.delete_many(to_doc(&ops::ids_filter(ids))?).await.map_err(|e| self.err(e))?;
        self.settle().await;
        Ok(usize::try_from(res.deleted_count).unwrap_or(usize::MAX))
    }

    async fn count(&self, collection: &str, filter: Option<&Filter>) -> Result<usize> {
        let entry = self.require(collection).await?;
        let f = match filter {
            Some(f) => to_doc(&to_mql_filter(f, FilterMode::Query)?)?,
            None => Document::new(),
        };
        let coll = self.db().await?.collection::<Document>(&entry.collection);
        let n = coll.count_documents(f).await.map_err(|e| self.err(e))?;
        Ok(usize::try_from(n).unwrap_or(usize::MAX))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn error_classification() {
        assert!(matches!(classify(Some(18), false, "Authentication failed", &[]), NexuraError::ProviderAuth { .. }));
        assert!(matches!(classify(Some(13), false, "not authorized", &[]), NexuraError::ProviderAuth { .. }));
        assert!(matches!(classify(None, true, "bad creds", &[]), NexuraError::ProviderAuth { .. }));
        assert!(matches!(classify(Some(26), false, "ns not found", &[]), NexuraError::NotFound(_)));
        assert!(matches!(classify(Some(59), false, "no such command: 'createSearchIndexes'", &[]), NexuraError::Capability { .. }));
        let e = classify(Some(8000), false, "boom mongodb://u:pw@h", &["mongodb://u:pw@h"]);
        assert!(!e.to_string().contains("pw@h") && e.to_string().contains("8000"), "{e}");
    }

    #[test]
    fn bson_conversion_roundtrip() {
        let v = json!({"_id": "a", "embedding": [1.0, 0.5], "metadata": {"n": 3, "s": "x", "b": true, "nested": {"f": 2.5}}});
        let back = from_doc(to_doc(&v).unwrap()).unwrap();
        assert_eq!(back, v);
        assert!(to_doc(&json!([1, 2])).is_err());
    }

    #[test]
    fn dedup() {
        let r = |id: &str, x: f32| VectorRecord::new(id, vec![x]);
        let out = dedup_last_wins(vec![r("a", 1.0), r("b", 2.0), r("a", 3.0)]);
        assert_eq!(out.iter().map(|r| (r.id.as_str(), r.vector[0])).collect::<Vec<_>>(), vec![("a", 3.0), ("b", 2.0)]);
    }

    #[test]
    fn debug_masks_credentials() {
        let s = MongoDbStore::new(MongoDbConfig::new("mongodb+srv://u:hunter2@c.example.net/"));
        assert!(!format!("{s:?}").contains("hunter2"));
        assert_eq!(s.backend(), "mongodb");
    }

    // Validation precedes any connection attempt, so these pass without a server.
    fn offline() -> MongoDbStore {
        MongoDbStore::new(MongoDbConfig::new("mongodb://127.0.0.1:1/?serverSelectionTimeoutMS=200"))
    }

    #[tokio::test]
    async fn validates_offline() {
        let s = offline();
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("", 3)).await, Err(NexuraError::Validation(_))));
        assert!(matches!(s.ensure_collection(&CollectionConfig::new("c", 0)).await, Err(NexuraError::Validation(_))));
        assert_eq!(s.upsert("c", vec![]).await.unwrap(), 0);
        assert!(matches!(s.upsert("c", vec![VectorRecord::new("", vec![1.0])]).await, Err(NexuraError::Validation(_))));
        assert!(matches!(s.search("c", &VectorSearchQuery::new(vec![], 3)).await, Err(NexuraError::Validation(_))));
        assert_eq!(s.get("c", &[]).await.unwrap(), vec![]);
        assert_eq!(s.delete("c", &[]).await.unwrap(), 0);
    }

    /// Needs MongoDB Atlas (or an Atlas local deployment) with Vector Search:
    /// `NEXURA_TEST_MONGODB_URI=mongodb+srv://... cargo test -p nexura-mongodb -- --ignored`.
    /// Filter fields cover the ones the conformance suite filters on; the settle delay covers
    /// Atlas' asynchronous index updates.
    #[tokio::test]
    #[ignore = "requires a live MongoDB Atlas Vector Search deployment"]
    async fn live_conformance() {
        let Some(uri) = std::env::var("NEXURA_TEST_MONGODB_URI").ok().filter(|v| !v.trim().is_empty()) else {
            eprintln!("NEXURA_TEST_MONGODB_URI not set; skipping");
            return;
        };
        let cfg = MongoDbConfig::new(uri)
            .with_database("nexura_conformance")
            .with_exact(true)
            .with_filter_fields(["lang", "year", "flag", "meta.score", "tags", "note", "title"])
            .with_settle_delay(std::time::Duration::from_secs(3));
        nexura_vectorstores::conformance::run_conformance(Arc::new(MongoDbStore::new(cfg))).await.unwrap();
    }
}
