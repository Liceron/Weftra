//! The knowledge base: collections, documents with lineage, index generations, ingestion and
//! hybrid search over any [`VectorStore`] + [`FullTextIndex`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use nexura_core::canonical::sha256_hex;
use nexura_core::{
    CollectionConfig, DistanceMetric, EmbedPurpose, EmbeddingModel, ExecutionContext, Filter, NexuraError, Result, VectorRecord, VectorSearchQuery,
    VectorStore,
};
use futures::StreamExt;
use nexura_text::DocumentLoader;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::chunk::{Chunker, FixedWindowChunker, PageSpan, TextChunk};
use crate::parsers::{detect_mime, parse_archive, parse_document, parse_error, ParseLimits, ParsedDocument, MIME_ZIP};
use crate::fulltext::{FtsRow, FullTextIndex, IndexScope};
use crate::model::{now_secs, Collection, GenerationCatalog, IndexGeneration, IndexLineage, IngestOutcome, KnowledgeDocument, SearchHit};
use crate::search::{build_hits, extract_query_terms, fuse_rankings, ChunkRow, SearchRequest};
use crate::tokens::{HeuristicTokenEstimator, TokenEstimator};

/// Limits enforced by the knowledge base (defaults mirror Python `HybridKnowledgeIndex`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeLimits {
    /// Largest accepted document text in bytes.
    pub max_file_bytes: usize,
    /// Stored bytes (text + title + metadata + source URI) per workspace.
    pub max_workspace_bytes: usize,
    /// Largest `top_k` of a search.
    pub max_top_k: usize,
    /// JSON-encoded metadata per document.
    pub max_metadata_bytes: usize,
    /// `source_uri` length in characters.
    pub max_source_uri_chars: usize,
    /// Longest collection id in characters.
    pub max_collection_id_chars: usize,
    /// Texts per embedding request.
    pub embed_batch_size: usize,
    /// Estimated tokens per embedding request.
    pub embed_batch_tokens: usize,
    /// Records per vector-store upsert.
    pub upsert_batch_size: usize,
}

impl Default for KnowledgeLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 5_000_000,
            max_workspace_bytes: 50_000_000,
            max_top_k: 50,
            max_metadata_bytes: 1_048_576,
            max_source_uri_chars: 131_072,
            max_collection_id_chars: 512,
            embed_batch_size: 32,
            embed_batch_tokens: 8000,
            upsert_batch_size: 256,
        }
    }
}

/// A document to ingest.
#[derive(Debug, Clone, PartialEq)]
pub struct IngestRequest {
    /// Workspace id.
    pub workspace_id: String,
    /// Collection id (created on first ingest).
    pub collection_id: String,
    /// Title; a document with the same title in the collection is replaced when content differs.
    pub title: String,
    /// Document text.
    pub text: String,
    /// Source URI (`None` keeps the existing one on a duplicate).
    pub source_uri: Option<String>,
    /// MIME type (default `text/plain`).
    pub mime_type: Option<String>,
    /// Caller metadata (`None` keeps the existing one on a duplicate).
    pub metadata: Option<Map<String, Value>>,
    /// Page spans for page citations.
    pub pages: Vec<PageSpan>,
}

impl IngestRequest {
    /// Plain-text request.
    pub fn new(workspace_id: impl Into<String>, collection_id: impl Into<String>, title: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            collection_id: collection_id.into(),
            title: title.into(),
            text: text.into(),
            source_uri: None,
            mime_type: None,
            metadata: None,
            pages: Vec::new(),
        }
    }

    /// Set the source URI.
    pub fn with_source_uri(mut self, uri: impl Into<String>) -> Self {
        self.source_uri = Some(uri.into());
        self
    }

    /// Set caller metadata.
    pub fn with_metadata(mut self, metadata: Map<String, Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Set the MIME type.
    pub fn with_mime_type(mut self, mime: impl Into<String>) -> Self {
        self.mime_type = Some(mime.into());
        self
    }

    /// Set page spans.
    pub fn with_pages(mut self, pages: Vec<PageSpan>) -> Self {
        self.pages = pages;
        self
    }

    /// Build from a loaded `nexura_core::Document`: title from `metadata.title`, else the file
    /// name of `metadata.source`, else the document id; `source` becomes the source URI and the
    /// remaining metadata is kept.
    pub fn from_document(workspace_id: &str, collection_id: &str, doc: nexura_core::Document) -> Self {
        let source = doc.metadata.get("source").and_then(Value::as_str).map(str::to_string);
        let title = doc
            .metadata
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| source.as_deref().map(|s| s.rsplit(['/', '\\']).next().unwrap_or(s).to_string()))
            .or_else(|| doc.id.clone())
            .unwrap_or_else(|| format!("doc_{}", &sha256_hex(doc.page_content.as_bytes())[..12]));
        let mut req = Self::new(workspace_id, collection_id, title, doc.page_content);
        req.source_uri = source;
        req.metadata = Some(doc.metadata);
        req
    }
}

type CollKey = (String, String);

struct CollState {
    meta: Collection,
    catalog: GenerationCatalog,
    documents: BTreeMap<String, KnowledgeDocument>,
    /// generation id -> document id -> chunk ids (ordered by chunk index)
    doc_chunks: HashMap<String, HashMap<String, Vec<String>>>,
    /// document id -> sequence number of its last chunk write (higher is newer; used by `max_scan`)
    doc_seq: HashMap<String, u64>,
    next_seq: u64,
    /// generation id -> reader gate. Searches hold a read guard on the generation they
    /// resolved; retirement takes the write side before the backing data is dropped, so a
    /// retired generation is only deleted after its last in-flight reader finished.
    gates: HashMap<String, Arc<tokio::sync::RwLock<()>>>,
}

impl CollState {
    fn new(workspace_id: &str, collection_id: &str, name: &str, description: Option<String>) -> Self {
        Self {
            meta: Collection {
                workspace_id: workspace_id.into(),
                collection_id: collection_id.into(),
                name: name.into(),
                description,
                created_at: now_secs(),
            },
            catalog: GenerationCatalog::new(),
            documents: BTreeMap::new(),
            doc_chunks: HashMap::new(),
            doc_seq: HashMap::new(),
            next_seq: 0,
            gates: HashMap::new(),
        }
    }

    /// Resolve the active generation and take a reader guard on it in one step (the caller
    /// holds the state lock, so activation cannot interleave).
    fn lease_active(&mut self) -> Option<(IndexGeneration, tokio::sync::OwnedRwLockReadGuard<()>)> {
        let generation = self.catalog.active()?.clone();
        let gate = self.gates.entry(generation.generation_id.clone()).or_default().clone();
        // A writer only locks a gate after its generation stopped being active, so this
        // cannot fail for the active generation.
        let guard = gate.try_read_owned().ok()?;
        Some((generation, guard))
    }
}

/// Default number of newest chunks the vector ranker scores per search (Python `DEFAULT_MAX_SCAN`).
pub const DEFAULT_MAX_SCAN: usize = 20_000;

/// The knowledge base. Cheap to share behind an `Arc`.
pub struct KnowledgeBase {
    store: Arc<dyn VectorStore>,
    fts: Arc<dyn FullTextIndex>,
    embedder: RwLock<Arc<dyn EmbeddingModel>>,
    chunker: RwLock<Arc<dyn Chunker>>,
    estimator: Arc<dyn TokenEstimator>,
    limits: KnowledgeLimits,
    parse_limits: ParseLimits,
    max_scan: usize,
    model_revision: String,
    state: Mutex<HashMap<CollKey, CollState>>,
    locks: Mutex<HashMap<CollKey, Arc<tokio::sync::Mutex<()>>>>,
    cache: Mutex<HashMap<String, Vec<f32>>>,
    embed_concurrency: usize,
}

const EMBED_CACHE_CAP: usize = 50_000;

/// Default number of embedding batches in flight at once during ingest (see
/// [`KnowledgeBase::with_embed_concurrency`]).
pub const DEFAULT_EMBED_CONCURRENCY: usize = 4;

fn stored_size(text: &str, title: &str, source_uri: Option<&str>, metadata: &Map<String, Value>) -> usize {
    let meta = serde_json::to_string(metadata).map_or(2, |s| s.len());
    text.len() + title.len() + meta + source_uri.map_or(0, str::len)
}

fn doc_size(d: &KnowledgeDocument) -> usize {
    stored_size(&d.text, &d.title, d.source_uri.as_deref(), &d.metadata)
}

/// AND together the caller's filter and the `max_scan` filter.
fn combine_filters(user: Option<Filter>, scan: Option<Filter>) -> Option<Filter> {
    match (user, scan) {
        (Some(u), Some(s)) => Some(Filter::And { filters: vec![u, s] }),
        (u, s) => u.or(s),
    }
}

impl KnowledgeBase {
    /// Create a knowledge base over a vector store and a full-text index. Defaults: fixed-window
    /// chunker (500/50), heuristic token estimator, default limits.
    pub fn new(store: Arc<dyn VectorStore>, embedder: Arc<dyn EmbeddingModel>, fts: Arc<dyn FullTextIndex>) -> Self {
        Self {
            store,
            fts,
            embedder: RwLock::new(embedder),
            chunker: RwLock::new(Arc::new(FixedWindowChunker::default())),
            estimator: Arc::new(HeuristicTokenEstimator),
            limits: KnowledgeLimits::default(),
            parse_limits: ParseLimits::default(),
            max_scan: DEFAULT_MAX_SCAN,
            model_revision: "v1".into(),
            state: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            cache: Mutex::new(HashMap::new()),
            embed_concurrency: DEFAULT_EMBED_CONCURRENCY,
        }
    }

    /// Use a chunker for new documents (existing collections pick it up on `reindex`).
    pub fn with_chunker(self, chunker: Arc<dyn Chunker>) -> Self {
        *self.chunker.write() = chunker;
        self
    }

    /// Embedding batches requested concurrently during ingest and reindex (minimum 1; default
    /// [`DEFAULT_EMBED_CONCURRENCY`]). `1` embeds one batch after another. Batch composition
    /// (`embed_batch_size` / `embed_batch_tokens`), the number of embed calls and the stored vectors
    /// do not depend on it; results are applied in batch order and the first failing batch (in
    /// input order) fails the ingest. If the embedder splits a batch further with its own
    /// concurrency, the two limits multiply.
    pub fn with_embed_concurrency(mut self, n: usize) -> Self {
        self.embed_concurrency = n.max(1);
        self
    }

    /// Override limits.
    pub fn with_limits(mut self, limits: KnowledgeLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Size, page and archive limits for [`ingest_bytes`](Self::ingest_bytes) and
    /// [`ingest_file`](Self::ingest_file).
    pub fn with_parse_limits(mut self, limits: ParseLimits) -> Self {
        self.parse_limits = limits;
        self
    }

    /// Parse limits in effect.
    pub fn parse_limits(&self) -> &ParseLimits {
        &self.parse_limits
    }

    /// Number of newest chunks the vector ranker scores per search (Python `max_scan`, default
    /// [`DEFAULT_MAX_SCAN`]). Values below 1 are raised to 1. The keyword ranker is not bounded.
    pub fn with_max_scan(mut self, max_scan: usize) -> Self {
        self.max_scan = max_scan.max(1);
        self
    }

    /// The vector scan bound in effect.
    pub fn max_scan(&self) -> usize {
        self.max_scan
    }

    /// Token estimator used to size embedding batches.
    pub fn with_token_estimator(mut self, estimator: Arc<dyn TokenEstimator>) -> Self {
        self.estimator = estimator;
        self
    }

    /// Label stored as the lineage `model_revision`.
    pub fn with_model_revision(mut self, revision: impl Into<String>) -> Self {
        self.model_revision = revision.into();
        self
    }

    /// Current limits.
    pub fn limits(&self) -> &KnowledgeLimits {
        &self.limits
    }

    /// Switch the embedder. Collections built with a different model refuse ingest and search
    /// with `EMBEDDING_LINEAGE_MISMATCH` until [`KnowledgeBase::reindex`] rebuilds them.
    pub fn set_embedder(&self, embedder: Arc<dyn EmbeddingModel>) {
        *self.embedder.write() = embedder;
    }

    /// Switch the chunker for future ingests and reindexes.
    pub fn set_chunker(&self, chunker: Arc<dyn Chunker>) {
        *self.chunker.write() = chunker;
    }

    /// Active generation of a collection plus a guard that keeps it from being dropped.
    fn lease_active_generation(&self, key: &CollKey) -> Option<(IndexGeneration, tokio::sync::OwnedRwLockReadGuard<()>)> {
        self.state.lock().get_mut(key)?.lease_active()
    }

    fn validate_ids(&self, workspace_id: &str, collection_id: &str) -> Result<()> {
        if workspace_id.is_empty() || collection_id.is_empty() {
            return Err(NexuraError::validation("INVALID_COLLECTION_ID: workspace and collection ids must not be empty"));
        }
        if workspace_id.contains('\0') || collection_id.contains('\0') || collection_id.chars().count() > self.limits.max_collection_id_chars {
            return Err(NexuraError::validation(format!(
                "INVALID_COLLECTION_ID: ids cannot contain NUL and a collection id is at most {} characters",
                self.limits.max_collection_id_chars
            )));
        }
        Ok(())
    }

    fn lock_for(&self, key: &CollKey) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().entry(key.clone()).or_default().clone()
    }

    fn store_collection(workspace_id: &str, collection_id: &str, generation_id: &str) -> String {
        let h = sha256_hex(format!("{workspace_id}\0{collection_id}").as_bytes());
        format!("nexura_kb_{}_{generation_id}", &h[..16])
    }

    fn scope(workspace_id: &str, collection_id: &str, generation_id: &str) -> IndexScope {
        IndexScope::new(workspace_id, collection_id, generation_id)
    }

    // ---- collections and catalog ------------------------------------------------------

    /// Create a collection (idempotent: an existing one is returned unchanged).
    pub fn create_collection(&self, workspace_id: &str, collection_id: &str, name: &str, description: Option<&str>) -> Result<Collection> {
        self.validate_ids(workspace_id, collection_id)?;
        let mut st = self.state.lock();
        let c = st
            .entry((workspace_id.into(), collection_id.into()))
            .or_insert_with(|| CollState::new(workspace_id, collection_id, name, description.map(str::to_string)));
        Ok(c.meta.clone())
    }

    /// Collections of a workspace, ordered by id.
    pub fn list_collections(&self, workspace_id: &str) -> Vec<Collection> {
        let mut v: Vec<Collection> = self.state.lock().iter().filter(|((w, _), _)| w == workspace_id).map(|(_, c)| c.meta.clone()).collect();
        v.sort_by(|a, b| a.collection_id.cmp(&b.collection_id));
        v
    }

    /// The generation serving searches, if the collection has been built.
    pub fn active_generation(&self, workspace_id: &str, collection_id: &str) -> Option<IndexGeneration> {
        self.state.lock().get(&(workspace_id.into(), collection_id.into())).and_then(|c| c.catalog.active().cloned())
    }

    /// Every generation of a collection, oldest first.
    pub fn generations(&self, workspace_id: &str, collection_id: &str) -> Vec<IndexGeneration> {
        self.state.lock().get(&(workspace_id.into(), collection_id.into())).map(|c| c.catalog.all().to_vec()).unwrap_or_default()
    }

    /// Name of the vector-store collection backing a generation.
    pub fn vector_collection_name(workspace_id: &str, collection_id: &str, generation_id: &str) -> String {
        Self::store_collection(workspace_id, collection_id, generation_id)
    }

    // ---- reads -------------------------------------------------------------------------

    /// Documents of a collection (without chunk data), ordered by creation time.
    pub fn list_documents(&self, workspace_id: &str, collection_id: &str) -> Vec<KnowledgeDocument> {
        let mut v: Vec<KnowledgeDocument> = self
            .state
            .lock()
            .get(&(workspace_id.into(), collection_id.into()))
            .map(|c| c.documents.values().cloned().collect())
            .unwrap_or_default();
        v.sort_by(|a, b| a.created_at.partial_cmp(&b.created_at).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.document_id.cmp(&b.document_id)));
        v
    }

    /// A document by id.
    pub fn get_document(&self, workspace_id: &str, document_id: &str) -> Option<KnowledgeDocument> {
        self.state.lock().iter().filter(|((w, _), _)| w == workspace_id).find_map(|(_, c)| c.documents.get(document_id).cloned())
    }

    /// A document's full text.
    pub fn get_document_text(&self, workspace_id: &str, document_id: &str) -> Option<String> {
        self.get_document(workspace_id, document_id).map(|d| d.text)
    }

    /// Stored bytes of a workspace (text + title + metadata + source URI of each document).
    pub fn workspace_usage(&self, workspace_id: &str) -> usize {
        self.state.lock().iter().filter(|((w, _), _)| w == workspace_id).flat_map(|(_, c)| c.documents.values()).map(doc_size).sum()
    }

    /// Whether the workspace holds any document.
    pub fn has_documents(&self, workspace_id: &str) -> bool {
        self.state.lock().iter().any(|((w, _), c)| w == workspace_id && !c.documents.is_empty())
    }

    /// One chunk of a document in the active generation, read back from the vector store.
    pub async fn get_chunk(&self, workspace_id: &str, document_id: &str, chunk_index: usize) -> Result<Option<ChunkRow>> {
        let found = {
            let mut st = self.state.lock();
            st.iter_mut().filter(|((w, _), _)| w == workspace_id).find_map(|((w, c), cs)| {
                let (g, guard) = cs.lease_active()?;
                let id = cs.doc_chunks.get(&g.generation_id)?.get(document_id)?.get(chunk_index)?.clone();
                Some((Self::store_collection(w, c, &g.generation_id), id, guard))
            })
        };
        let Some((coll, id, _lease)) = found else { return Ok(None) };
        Ok(self.store.get(&coll, &[id]).await?.first().map(ChunkRow::from_record))
    }

    // ---- ingestion ---------------------------------------------------------------------

    fn check_upload(&self, req: &IngestRequest) -> Result<(Map<String, Value>, String)> {
        let lim = &self.limits;
        if req.title.trim().is_empty() {
            return Err(NexuraError::validation("INVALID_TITLE: document title must not be empty"));
        }
        if req.text.len() > lim.max_file_bytes {
            return Err(NexuraError::validation(format!("OVERSIZED_DOCUMENT: {} bytes exceeds the {} byte limit", req.text.len(), lim.max_file_bytes)));
        }
        let meta = req.metadata.clone().unwrap_or_default();
        let meta_len = serde_json::to_string(&meta).map_or(0, |s| s.len());
        if meta_len > lim.max_metadata_bytes {
            return Err(NexuraError::validation(format!("METADATA_TOO_LARGE: {meta_len} bytes exceeds {}", lim.max_metadata_bytes)));
        }
        if req.source_uri.as_ref().is_some_and(|u| u.chars().count() > lim.max_source_uri_chars) {
            return Err(NexuraError::validation(format!("SOURCE_URI_TOO_LONG: at most {} characters", lim.max_source_uri_chars)));
        }
        if req.text.trim().is_empty() {
            return Err(NexuraError::validation("EMPTY_DOCUMENT: the document has no text"));
        }
        Ok((meta, sha256_hex(req.text.as_bytes())))
    }

    fn check_lineage(&self, key: &CollKey, embedder: &Arc<dyn EmbeddingModel>) -> Result<()> {
        let st = self.state.lock();
        if let Some(g) = st.get(key).and_then(|c| c.catalog.active()) {
            if g.lineage.model_name != embedder.model_id() {
                return Err(NexuraError::Conflict(format!(
                    "EMBEDDING_LINEAGE_MISMATCH: collection {} was built with embedder '{}', current embedder is '{}'; reindex the collection first",
                    key.1,
                    g.lineage.model_name,
                    embedder.model_id()
                )));
            }
        }
        Ok(())
    }

    fn check_quota(&self, workspace_id: &str, replacing: Option<usize>, new_size: usize) -> Result<()> {
        let usage = self.workspace_usage(workspace_id);
        if usage.saturating_sub(replacing.unwrap_or(0)) + new_size > self.limits.max_workspace_bytes {
            return Err(NexuraError::validation(format!(
                "WORKSPACE_QUOTA_EXCEEDED: workspace storage limit of {} bytes would be exceeded",
                self.limits.max_workspace_bytes
            )));
        }
        Ok(())
    }

    /// Vector-stage filter that keeps only the newest `max_scan` chunks of the generation, or
    /// `None` when the generation has no more chunks than that.
    ///
    /// Documents are taken newest first (by last chunk write). Whole documents are matched with
    /// `In(document_id)`. The document that crosses the budget keeps only its highest chunk
    /// indexes, matched with `Gte(chunk_index)`. This mirrors Python's `ORDER BY rowid DESC LIMIT`.
    fn newest_scan_filter(&self, key: &CollKey, generation_id: &str) -> Option<Filter> {
        let st = self.state.lock();
        let cs = st.get(key)?;
        let docs = cs.doc_chunks.get(generation_id)?;
        let total: usize = docs.values().map(Vec::len).sum();
        if total <= self.max_scan {
            return None;
        }
        let mut order: Vec<(u64, &String, usize)> =
            docs.iter().map(|(doc, ids)| (cs.doc_seq.get(doc).copied().unwrap_or(0), doc, ids.len())).collect();
        order.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));

        let mut budget = self.max_scan;
        let mut whole: Vec<Value> = Vec::new();
        let mut boundary: Option<(&String, usize, usize)> = None;
        for (_, doc, chunks) in order {
            if budget == 0 {
                break;
            }
            if chunks <= budget {
                whole.push(json!(doc));
                budget -= chunks;
            } else {
                boundary = Some((doc, chunks, budget));
                break;
            }
        }
        let mut alternatives = Vec::new();
        if !whole.is_empty() {
            alternatives.push(Filter::In { field: "document_id".into(), values: whole });
        }
        if let Some((doc, chunks, keep)) = boundary {
            alternatives.push(Filter::And {
                filters: vec![
                    Filter::Eq { field: "document_id".into(), value: json!(doc) },
                    Filter::Gte { field: "chunk_index".into(), value: (chunks - keep) as f64 },
                ],
            });
        }
        if alternatives.len() == 1 {
            alternatives.pop()
        } else {
            Some(Filter::Or { filters: alternatives })
        }
    }

    /// Parse a file and ingest it. See [`ingest_bytes`](Self::ingest_bytes) for the outcome.
    ///
    /// The size is checked against [`ParseLimits::max_file_bytes`] before the file is read. The
    /// document's `source_uri` is the file path as given.
    pub async fn ingest_file(&self, workspace_id: &str, collection_id: &str, path: impl AsRef<std::path::Path>, ctx: &ExecutionContext) -> Result<Vec<IngestOutcome>> {
        let path = path.as_ref();
        let meta = tokio::fs::metadata(path).await.map_err(|e| NexuraError::Other(format!("cannot read '{}': {e}", path.display())))?;
        if !meta.is_file() {
            return Err(NexuraError::validation(format!("INVALID_PATH: '{}' is not a regular file", path.display())));
        }
        let max = self.parse_limits.max_file_bytes;
        if usize::try_from(meta.len()).unwrap_or(usize::MAX) > max {
            return Err(parse_error("OVERSIZED_DOCUMENT", format!("'{}' exceeded file_size limit: {} > {max} bytes", path.display(), meta.len())));
        }
        let data = tokio::fs::read(path).await.map_err(|e| NexuraError::Other(format!("cannot read '{}': {e}", path.display())))?;
        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        self.ingest_parsed(workspace_id, collection_id, &name, &data, Some(path.display().to_string()), ctx).await
    }

    /// Detect the format of `data` (from its bytes and `name`), parse it and ingest the result.
    ///
    /// Plain text, Markdown, CSV, JSON, HTML, PDF and DOCX give one outcome. A ZIP archive gives
    /// one outcome per supported member, titled `name/member/path`. Every member is parsed before
    /// the first one is ingested, so a bad member leaves nothing behind. Ingest-level failures
    /// (quota, text limit) can still stop an archive partway, and earlier members stay ingested.
    pub async fn ingest_bytes(&self, workspace_id: &str, collection_id: &str, name: &str, data: &[u8], ctx: &ExecutionContext) -> Result<Vec<IngestOutcome>> {
        self.ingest_parsed(workspace_id, collection_id, name, data, None, ctx).await
    }

    async fn ingest_parsed(
        &self,
        workspace_id: &str,
        collection_id: &str,
        name: &str,
        data: &[u8],
        source_uri: Option<String>,
        ctx: &ExecutionContext,
    ) -> Result<Vec<IngestOutcome>> {
        self.validate_ids(workspace_id, collection_id)?;
        let documents = self.parse_documents(name, data)?;
        let mut out = Vec::with_capacity(documents.len());
        for (title, parsed) in documents {
            let mut req = IngestRequest::new(workspace_id, collection_id, title, parsed.text).with_mime_type(parsed.mime_type).with_pages(parsed.pages);
            if !parsed.metadata.is_empty() {
                req = req.with_metadata(parsed.metadata);
            }
            if let Some(uri) = &source_uri {
                req = req.with_source_uri(uri.clone());
            }
            out.push(self.ingest(req, ctx).await?);
        }
        Ok(out)
    }

    /// Parse every document in `data` (one, or one per archive member) without touching the store.
    fn parse_documents(&self, name: &str, data: &[u8]) -> Result<Vec<(String, ParsedDocument)>> {
        let mime = detect_mime(data, name);
        if mime == MIME_ZIP {
            let archive = parse_archive(name, data, &self.parse_limits)?;
            if archive.members.is_empty() {
                return Err(parse_error("UNSUPPORTED_MIME_TYPE", format!("archive '{name}' has no supported members")));
            }
            return Ok(archive.members.into_iter().map(|m| (format!("{name}/{}", m.path), m.parsed)).collect());
        }
        let parsed = parse_document(name, mime, data, &self.parse_limits)?;
        Ok(vec![(name.to_owned(), parsed)])
    }

    /// Ingest a document: dedupe by content hash, chunk, embed in batches, upsert into the vector
    /// store and the full-text index under the active generation (created on first ingest).
    ///
    /// * Same title and same content: `deduplicated` (source URI / metadata updates are applied
    ///   in place and flagged `metadata_updated`).
    /// * Different title, same content: `deduplicated` against the existing document.
    /// * Same title, different content: the document is replaced in place (id and `created_at`
    ///   kept, `version` incremented, stale chunks removed).
    pub async fn ingest(&self, req: IngestRequest, ctx: &ExecutionContext) -> Result<IngestOutcome> {
        self.validate_ids(&req.workspace_id, &req.collection_id)?;
        let (meta, content_hash) = self.check_upload(&req)?;
        let key: CollKey = (req.workspace_id.clone(), req.collection_id.clone());
        let lock = self.lock_for(&key);
        let _guard = lock.lock().await;
        ctx.check_cancelled()?;
        let embedder = self.embedder.read().clone();
        let chunker = self.chunker.read().clone();
        self.check_lineage(&key, &embedder)?;

        enum Plan {
            Dedup(KnowledgeDocument),
            Replace(KnowledgeDocument),
            New,
        }
        let plan = {
            let st = self.state.lock();
            match st.get(&key) {
                None => Plan::New,
                Some(cs) => match cs.documents.values().find(|d| d.title == req.title) {
                    Some(d) if d.content_hash == content_hash => Plan::Dedup(d.clone()),
                    Some(d) => Plan::Replace(d.clone()),
                    None => cs.documents.values().find(|d| d.content_hash == content_hash).map_or(Plan::New, |d| Plan::Dedup(d.clone())),
                },
            }
        };

        let replacing = match plan {
            Plan::Dedup(doc) => return self.dedup_outcome(&key, doc, &req, ctx).await,
            Plan::Replace(d) => Some(d),
            Plan::New => None,
        };
        let new_size = stored_size(&req.text, &req.title, req.source_uri.as_deref(), &meta);
        self.check_quota(&req.workspace_id, replacing.as_ref().map(doc_size), new_size)?;

        let now = now_secs();
        let document = KnowledgeDocument {
            document_id: replacing.as_ref().map_or_else(|| format!("doc_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]), |d| d.document_id.clone()),
            workspace_id: req.workspace_id.clone(),
            collection_id: req.collection_id.clone(),
            title: req.title.clone(),
            source_uri: req.source_uri.clone(),
            mime_type: req.mime_type.clone().unwrap_or_else(|| "text/plain".into()),
            content_hash,
            byte_size: req.text.len(),
            text: req.text.clone(),
            chunk_count: 0,
            status: "indexed".into(),
            version: replacing.as_ref().map_or(1, |d| d.version + 1),
            created_at: replacing.as_ref().map_or(now, |d| d.created_at),
            updated_at: now,
            metadata: meta,
            pages: req.pages.clone(),
        };

        let chunks = chunker.chunk_document(&document.text, &document.pages, &Map::new(), &document.document_id)?;
        let vectors = self.embed_chunks(&embedder, &chunks, ctx).await?;
        let dims = vectors.first().map_or(0, Vec::len);
        let generation = self.ensure_active_generation(&key, &embedder, &chunker, dims).await?;
        if generation.dimensions != dims {
            return Err(NexuraError::DimensionMismatch { expected: generation.dimensions, actual: dims });
        }
        self.write_document(&key, &generation, document, &chunks, vectors, replacing.is_some()).await
    }

    /// Load documents with a `nexura-text` loader and ingest each one (see
    /// [`IngestRequest::from_document`] for the title and source mapping).
    pub async fn ingest_loader(&self, workspace_id: &str, collection_id: &str, loader: &dyn DocumentLoader, ctx: &ExecutionContext) -> Result<Vec<IngestOutcome>> {
        let docs = loader.load().await?;
        let mut out = Vec::with_capacity(docs.len());
        for d in docs {
            out.push(self.ingest(IngestRequest::from_document(workspace_id, collection_id, d), ctx).await?);
        }
        Ok(out)
    }

    async fn dedup_outcome(&self, key: &CollKey, doc: KnowledgeDocument, req: &IngestRequest, _ctx: &ExecutionContext) -> Result<IngestOutcome> {
        let new_uri = req.source_uri.clone().or_else(|| doc.source_uri.clone());
        let new_meta = req.metadata.clone().unwrap_or_else(|| doc.metadata.clone());
        if new_uri == doc.source_uri && new_meta == doc.metadata {
            return Ok(IngestOutcome { document: doc, deduplicated: true, replaced: false, metadata_updated: false });
        }
        let new_size = stored_size(&doc.text, &doc.title, new_uri.as_deref(), &new_meta);
        self.check_quota(&key.0, Some(doc_size(&doc)), new_size)?;
        let mut updated = doc.clone();
        updated.source_uri = new_uri;
        updated.metadata = new_meta;
        updated.updated_at = now_secs();

        // Patch the chunk records' metadata so filters and citations see the change.
        let target = {
            let st = self.state.lock();
            st.get(key).and_then(|cs| {
                let g = cs.catalog.active()?;
                let ids = cs.doc_chunks.get(&g.generation_id)?.get(&doc.document_id)?.clone();
                Some((Self::store_collection(&key.0, &key.1, &g.generation_id), ids))
            })
        };
        if let Some((coll, ids)) = target {
            let mut records = self.store.get(&coll, &ids).await?;
            for r in &mut records {
                r.metadata.insert("source_uri".into(), updated.source_uri.clone().map_or(Value::Null, Value::String));
                r.metadata.insert("metadata".into(), Value::Object(updated.metadata.clone()));
            }
            self.store.upsert(&coll, records).await?;
        }
        if let Some(cs) = self.state.lock().get_mut(key) {
            cs.documents.insert(updated.document_id.clone(), updated.clone());
        }
        Ok(IngestOutcome { document: updated, deduplicated: true, replaced: false, metadata_updated: true })
    }

    async fn ensure_active_generation(&self, key: &CollKey, embedder: &Arc<dyn EmbeddingModel>, chunker: &Arc<dyn Chunker>, dims: usize) -> Result<IndexGeneration> {
        if let Some(g) = self.active_generation(&key.0, &key.1) {
            return Ok(g);
        }
        let lineage = IndexLineage::new(chunker.name(), &chunker.config_hash(), embedder.model_id(), &self.model_revision, dims);
        let generation = {
            let mut st = self.state.lock();
            let cs = st.entry(key.clone()).or_insert_with(|| CollState::new(&key.0, &key.1, &key.1, None));
            cs.catalog.create_generation(&key.0, &key.1, lineage, DistanceMetric::Cosine)?
        };
        let coll = Self::store_collection(&key.0, &key.1, &generation.generation_id);
        let prepared = self.store.ensure_collection(&CollectionConfig::new(coll, dims)).await;
        let mut st = self.state.lock();
        let cs = st.get_mut(&key.clone()).ok_or_else(|| NexuraError::NotFound("collection vanished during ingest".into()))?;
        match prepared.and_then(|()| cs.catalog.activate(&generation.generation_id)) {
            Ok(_) => Ok(cs.catalog.get(&generation.generation_id).cloned().unwrap_or(generation)),
            Err(e) => {
                let _ = cs.catalog.drop_generation(&generation.generation_id);
                Err(e)
            }
        }
    }

    fn chunk_record(document: &KnowledgeDocument, generation_id: &str, c: &TextChunk, vector: Vec<f32>) -> VectorRecord {
        let mut m = Map::new();
        m.insert("workspace_id".into(), json!(document.workspace_id));
        m.insert("collection_id".into(), json!(document.collection_id));
        m.insert("document_id".into(), json!(document.document_id));
        m.insert("title".into(), json!(document.title));
        m.insert("source_uri".into(), json!(document.source_uri));
        m.insert("chunk_index".into(), json!(c.chunk_index));
        m.insert("start_char".into(), json!(c.start_char));
        m.insert("end_char".into(), json!(c.end_char));
        m.insert("token_count".into(), json!(c.token_count));
        m.insert("chunk_hash".into(), json!(c.content_hash));
        m.insert("content_hash".into(), json!(document.content_hash));
        m.insert("doc_version".into(), json!(document.version));
        m.insert("generation_id".into(), json!(generation_id));
        if !document.pages.is_empty() {
            m.insert("page_start".into(), json!(c.page_start));
            m.insert("page_end".into(), json!(c.page_end));
        }
        if let Some(h) = c.metadata.get("headings") {
            m.insert("headings".into(), h.clone());
        }
        m.insert("metadata".into(), Value::Object(document.metadata.clone()));
        VectorRecord::new(c.chunk_id.clone(), vector).with_text(c.text.clone()).with_metadata(m)
    }

    /// Write one document into a generation: upsert vectors, replace FTS rows, remove stale
    /// chunks, then record it in the registry. Best-effort rollback of new chunks on failure.
    async fn write_document(&self, key: &CollKey, generation: &IndexGeneration, mut document: KnowledgeDocument, chunks: &[TextChunk], vectors: Vec<Vec<f32>>, replaced: bool) -> Result<IngestOutcome> {
        let gid = &generation.generation_id;
        let coll = Self::store_collection(&key.0, &key.1, gid);
        let scope = Self::scope(&key.0, &key.1, gid);
        let old_ids: Vec<String> = self.state.lock().get(key).and_then(|cs| cs.doc_chunks.get(gid)?.get(&document.document_id).cloned()).unwrap_or_default();
        let new_ids: Vec<String> = chunks.iter().map(|c| c.chunk_id.clone()).collect();
        let records: Vec<VectorRecord> = chunks.iter().zip(vectors).map(|(c, v)| Self::chunk_record(&document, gid, c, v)).collect();

        let written = self.write_records(&coll, &scope, &document.document_id, records, chunks).await;
        if let Err(e) = written {
            let fresh: Vec<String> = new_ids.iter().filter(|id| !old_ids.contains(id)).cloned().collect();
            let _ = self.store.delete(&coll, &fresh).await;
            return Err(e);
        }
        let stale: Vec<String> = old_ids.iter().filter(|id| !new_ids.contains(id)).cloned().collect();
        if !stale.is_empty() {
            self.store.delete(&coll, &stale).await?;
        }
        document.chunk_count = chunks.len();
        let mut st = self.state.lock();
        let cs = st.get_mut(key).ok_or_else(|| NexuraError::NotFound("collection vanished during ingest".into()))?;
        cs.documents.insert(document.document_id.clone(), document.clone());
        cs.next_seq += 1;
        let seq = cs.next_seq;
        cs.doc_seq.insert(document.document_id.clone(), seq);
        cs.doc_chunks.entry(gid.clone()).or_default().insert(document.document_id.clone(), new_ids);
        let total: usize = cs.doc_chunks.get(gid).map_or(0, |m| m.values().map(Vec::len).sum());
        cs.catalog.set_record_count(gid, total);
        Ok(IngestOutcome { document, deduplicated: false, replaced, metadata_updated: false })
    }

    async fn write_records(&self, coll: &str, scope: &IndexScope, document_id: &str, records: Vec<VectorRecord>, chunks: &[TextChunk]) -> Result<()> {
        let mut it = records.into_iter().peekable();
        while it.peek().is_some() {
            let batch: Vec<VectorRecord> = it.by_ref().take(self.limits.upsert_batch_size.max(1)).collect();
            self.store.upsert(coll, batch).await?;
        }
        let rows = chunks.iter().map(|c| FtsRow { chunk_id: c.chunk_id.clone(), document_id: document_id.into(), text: c.text.clone() }).collect();
        self.fts.replace_document(scope, document_id, rows).await
    }

    /// Embed chunk texts in batches of `embed_batch_size` texts / `embed_batch_tokens` estimated
    /// tokens, reusing cached vectors by `(model, content hash)`.
    async fn embed_chunks(&self, embedder: &Arc<dyn EmbeddingModel>, chunks: &[TextChunk], ctx: &ExecutionContext) -> Result<Vec<Vec<f32>>> {
        let model = embedder.model_id().to_string();
        let keys: Vec<String> = chunks.iter().map(|c| format!("{model}\0{}", c.content_hash)).collect();
        let mut missing: Vec<usize> = Vec::new();
        {
            let cache = self.cache.lock();
            let mut seen = HashSet::new();
            for (i, k) in keys.iter().enumerate() {
                if !cache.contains_key(k) && seen.insert(k.clone()) {
                    missing.push(i);
                }
            }
        }
        let mut batch: Vec<usize> = Vec::new();
        let mut batch_tokens = 0usize;
        let mut batches: Vec<Vec<usize>> = Vec::new();
        for i in missing {
            let t = self.estimator.estimate_tokens(&chunks[i].text);
            if !batch.is_empty() && (batch.len() >= self.limits.embed_batch_size.max(1) || batch_tokens + t > self.limits.embed_batch_tokens) {
                batches.push(std::mem::take(&mut batch));
                batch_tokens = 0;
            }
            batch.push(i);
            batch_tokens += t;
        }
        if !batch.is_empty() {
            batches.push(batch);
        }
        // up to `embed_concurrency` batches in flight; `buffered` yields them in batch order, so the
        // cache is filled exactly as with sequential embedding
        let futs: Vec<_> = batches
            .iter()
            .map(|b| async move {
                ctx.check_cancelled()?;
                let texts: Vec<String> = b.iter().map(|&i| chunks[i].text.clone()).collect();
                let res = embedder.embed(&texts, EmbedPurpose::Document, ctx).await?;
                if res.vectors.len() != texts.len() {
                    return Err(NexuraError::ProviderResponse {
                        provider: embedder.model_id().to_string(),
                        message: format!("embedder returned {} vectors for {} texts", res.vectors.len(), texts.len()),
                    });
                }
                Ok(res.vectors)
            })
            .collect();
        let mut embedded = futures::stream::iter(futs).buffered(self.embed_concurrency);
        for b in &batches {
            let vectors = embedded.next().await.ok_or_else(|| NexuraError::Other("embedding stream ended early".into()))??;
            let mut cache = self.cache.lock();
            if cache.len() + vectors.len() > EMBED_CACHE_CAP {
                cache.clear();
            }
            for (&i, v) in b.iter().zip(vectors) {
                cache.insert(keys[i].clone(), v);
            }
        }
        let cache = self.cache.lock();
        keys.iter().map(|k| cache.get(k).cloned().ok_or_else(|| NexuraError::Other("embedding cache entry vanished".into()))).collect()
    }

    // ---- deletion ----------------------------------------------------------------------

    /// Delete a document everywhere (vector store, full-text index, registry). `false` when
    /// the workspace has no such document.
    pub async fn delete_document(&self, workspace_id: &str, document_id: &str) -> Result<bool> {
        let key = {
            let st = self.state.lock();
            st.iter().find(|((w, _), c)| w == workspace_id && c.documents.contains_key(document_id)).map(|(k, _)| k.clone())
        };
        let Some(key) = key else { return Ok(false) };
        let lock = self.lock_for(&key);
        let _guard = lock.lock().await;
        let target = {
            let st = self.state.lock();
            let Some(cs) = st.get(&key) else { return Ok(false) };
            if !cs.documents.contains_key(document_id) {
                return Ok(false);
            }
            cs.catalog.active().map(|g| (g.generation_id.clone(), cs.doc_chunks.get(&g.generation_id).and_then(|m| m.get(document_id)).cloned().unwrap_or_default()))
        };
        if let Some((gid, ids)) = target {
            let coll = Self::store_collection(&key.0, &key.1, &gid);
            if !ids.is_empty() {
                self.store.delete(&coll, &ids).await?;
            }
            self.fts.delete_document(&Self::scope(&key.0, &key.1, &gid), document_id).await?;
        }
        let mut st = self.state.lock();
        if let Some(cs) = st.get_mut(&key) {
            cs.documents.remove(document_id);
            for m in cs.doc_chunks.values_mut() {
                m.remove(document_id);
            }
            if let Some(g) = cs.catalog.active().map(|g| g.generation_id.clone()) {
                let total: usize = cs.doc_chunks.get(&g).map_or(0, |m| m.values().map(Vec::len).sum());
                cs.catalog.set_record_count(&g, total);
            }
        }
        Ok(true)
    }

    /// Delete a collection with all its generations; returns the deleted document ids.
    pub async fn delete_collection(&self, workspace_id: &str, collection_id: &str) -> Result<Vec<String>> {
        let key: CollKey = (workspace_id.into(), collection_id.into());
        let lock = self.lock_for(&key);
        let _guard = lock.lock().await;
        let snapshot = {
            let st = self.state.lock();
            st.get(&key).map(|cs| (cs.documents.keys().cloned().collect::<Vec<_>>(), cs.catalog.all().iter().filter(|g| g.status != crate::GenerationStatus::Dropped).map(|g| g.generation_id.clone()).collect::<Vec<_>>()))
        };
        let Some((mut ids, gens)) = snapshot else { return Ok(Vec::new()) };
        for gid in gens {
            self.store.delete_collection(&Self::store_collection(workspace_id, collection_id, &gid)).await?;
            self.fts.delete_scope(&Self::scope(workspace_id, collection_id, &gid)).await?;
        }
        self.state.lock().remove(&key);
        ids.sort();
        Ok(ids)
    }

    /// Delete every collection of a workspace; returns the number of documents deleted.
    pub async fn purge_workspace(&self, workspace_id: &str) -> Result<usize> {
        let cols: Vec<String> = self.state.lock().keys().filter(|(w, _)| w == workspace_id).map(|(_, c)| c.clone()).collect();
        let mut n = 0;
        for c in cols {
            n += self.delete_collection(workspace_id, &c).await?.len();
        }
        Ok(n)
    }

    // ---- reindex -----------------------------------------------------------------------

    /// Rebuild a collection under the current embedder and chunker as a NEW generation, then
    /// atomically switch to it and retire (and delete) the old one. Searches keep using the old
    /// generation until the switch; if building fails the old generation stays active and the
    /// half-built one is removed.
    pub async fn reindex(&self, workspace_id: &str, collection_id: &str, ctx: &ExecutionContext) -> Result<IndexGeneration> {
        let key: CollKey = (workspace_id.into(), collection_id.into());
        let lock = self.lock_for(&key);
        let _guard = lock.lock().await;
        let embedder = self.embedder.read().clone();
        let chunker = self.chunker.read().clone();
        let mut docs = {
            let st = self.state.lock();
            let cs = st.get(&key).ok_or_else(|| NexuraError::NotFound(format!("COLLECTION_NOT_FOUND: {collection_id}")))?;
            cs.documents.values().cloned().collect::<Vec<_>>()
        };
        docs.sort_by(|a, b| a.created_at.partial_cmp(&b.created_at).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.document_id.cmp(&b.document_id)));
        let dims = match embedder.dimensions() {
            Some(d) => d,
            None => embedder.embed_query("dimension probe", ctx).await?.len(),
        };
        let lineage = IndexLineage::new(chunker.name(), &chunker.config_hash(), embedder.model_id(), &self.model_revision, dims);
        let new_gen = {
            let mut st = self.state.lock();
            let cs = st.get_mut(&key).ok_or_else(|| NexuraError::NotFound(format!("COLLECTION_NOT_FOUND: {collection_id}")))?;
            cs.catalog.create_generation(workspace_id, collection_id, lineage, DistanceMetric::Cosine)?
        };
        let gid = new_gen.generation_id.clone();
        let coll = Self::store_collection(workspace_id, collection_id, &gid);
        let scope = Self::scope(workspace_id, collection_id, &gid);

        let built = self.build_generation(&key, &new_gen, &docs, &embedder, &chunker, ctx).await;
        let (new_docs, new_doc_chunks) = match built {
            Ok(v) => v,
            Err(e) => {
                let _ = self.store.delete_collection(&coll).await;
                let _ = self.fts.delete_scope(&scope).await;
                if let Some(cs) = self.state.lock().get_mut(&key) {
                    let _ = cs.catalog.drop_generation(&gid);
                }
                return Err(e);
            }
        };

        // The atomic switch: one critical section flips active/retired and swaps the registry.
        let (retired, activated) = {
            let mut st = self.state.lock();
            let cs = st.get_mut(&key).ok_or_else(|| NexuraError::NotFound(format!("COLLECTION_NOT_FOUND: {collection_id}")))?;
            let total: usize = new_doc_chunks.values().map(Vec::len).sum();
            let retired = cs.catalog.activate(&gid)?;
            cs.catalog.set_record_count(&gid, total);
            for d in new_docs {
                cs.documents.insert(d.document_id.clone(), d);
            }
            cs.doc_chunks.insert(gid.clone(), new_doc_chunks);
            (retired, cs.catalog.get(&gid).cloned())
        };
        if let Some(old) = retired {
            // Grace: wait for in-flight searches that resolved the old generation before the
            // switch. New searches already resolve the new generation, so this drains.
            let gate = self.state.lock().get_mut(&key).and_then(|cs| cs.gates.get(&old.generation_id).cloned());
            let _drained = match &gate {
                Some(g) => Some(g.write().await),
                None => None,
            };
            let old_coll = Self::store_collection(workspace_id, collection_id, &old.generation_id);
            let cleaned = self.store.delete_collection(&old_coll).await.is_ok()
                && self.fts.delete_scope(&Self::scope(workspace_id, collection_id, &old.generation_id)).await.is_ok();
            if cleaned {
                if let Some(cs) = self.state.lock().get_mut(&key) {
                    let _ = cs.catalog.drop_generation(&old.generation_id);
                    cs.doc_chunks.remove(&old.generation_id);
                    cs.gates.remove(&old.generation_id);
                }
            }
        }
        activated.ok_or_else(|| NexuraError::Other("generation missing after activation".into()))
    }

    #[allow(clippy::type_complexity)]
    async fn build_generation(
        &self,
        key: &CollKey,
        generation: &IndexGeneration,
        docs: &[KnowledgeDocument],
        embedder: &Arc<dyn EmbeddingModel>,
        chunker: &Arc<dyn Chunker>,
        ctx: &ExecutionContext,
    ) -> Result<(Vec<KnowledgeDocument>, HashMap<String, Vec<String>>)> {
        let gid = &generation.generation_id;
        let coll = Self::store_collection(&key.0, &key.1, gid);
        let scope = Self::scope(&key.0, &key.1, gid);
        self.store.ensure_collection(&CollectionConfig::new(coll.clone(), generation.dimensions)).await?;
        let mut out_docs = Vec::with_capacity(docs.len());
        let mut doc_chunks = HashMap::new();
        for d in docs {
            ctx.check_cancelled()?;
            let chunks = chunker.chunk_document(&d.text, &d.pages, &Map::new(), &d.document_id)?;
            let vectors = self.embed_chunks(embedder, &chunks, ctx).await?;
            if let Some(v) = vectors.iter().find(|v| v.len() != generation.dimensions) {
                return Err(NexuraError::DimensionMismatch { expected: generation.dimensions, actual: v.len() });
            }
            let mut nd = d.clone();
            nd.chunk_count = chunks.len();
            nd.updated_at = now_secs();
            let records: Vec<VectorRecord> = chunks.iter().zip(vectors).map(|(c, v)| Self::chunk_record(&nd, gid, c, v)).collect();
            self.write_records(&coll, &scope, &d.document_id, records, &chunks).await?;
            doc_chunks.insert(d.document_id.clone(), chunks.iter().map(|c| c.chunk_id.clone()).collect());
            out_docs.push(nd);
        }
        Ok((out_docs, doc_chunks))
    }

    // ---- search ------------------------------------------------------------------------

    /// Hybrid search (vector + keyword, weighted RRF) in the collection's active generation.
    ///
    /// Follows Python `HybridKnowledgeIndex.search`: terms from the query; pool
    /// `max(top_k * 4, 20)`; keyword ranking from the full-text index; vector ranking from the
    /// embedding of the space-joined terms keeping cosine scores strictly above
    /// `min_vector_score`; fusion per [`fuse_rankings`]. The metadata `filter` applies to both
    /// rankers.
    pub async fn search(&self, req: &SearchRequest, ctx: &ExecutionContext) -> Result<Vec<SearchHit>> {
        self.validate_ids(&req.workspace_id, &req.collection_id)?;
        let top_k = req.top_k.clamp(1, self.limits.max_top_k);
        let key: CollKey = (req.workspace_id.clone(), req.collection_id.clone());
        let embedder = self.embedder.read().clone();
        self.check_lineage(&key, &embedder)?;
        let Some((generation, _lease)) = self.lease_active_generation(&key) else { return Ok(Vec::new()) };
        let terms = extract_query_terms(&req.query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let gid = generation.generation_id.clone();
        let coll = Self::store_collection(&key.0, &key.1, &gid);
        let scope = Self::scope(&key.0, &key.1, &gid);
        let pool = (top_k * 4).max(20);

        let mut keyword_ids: Vec<String> = Vec::new();
        if req.keyword_weight > 0.0 {
            let limit = if req.filter.is_some() { pool * 4 } else { pool };
            let hits = self.fts.search(&scope, &terms, limit).await?;
            let mut ids: Vec<String> = hits.into_iter().map(|h| h.chunk_id).collect();
            if let Some(f) = &req.filter {
                let records = self.store.get(&coll, &ids).await?;
                let ok: HashSet<&str> = records.iter().filter(|r| f.matches(&r.metadata)).map(|r| r.id.as_str()).collect();
                ids.retain(|id| ok.contains(id.as_str()));
            }
            ids.truncate(pool);
            keyword_ids = ids;
        }

        let mut vector_ids: Vec<String> = Vec::new();
        let mut vector_scores: HashMap<String, f64> = HashMap::new();
        if req.vector_weight > 0.0 {
            let qvec = embedder.embed_query(&terms.join(" "), ctx).await?;
            let mut query = VectorSearchQuery::new(qvec, pool);
            query.filter = combine_filters(req.filter.clone(), self.newest_scan_filter(&key, &gid));
            let results = self.store.search(&coll, &query).await?;
            let mut scored: Vec<(String, f64)> = results.into_iter().map(|r| (r.record.id, f64::from(r.score))).filter(|(_, s)| *s > req.min_vector_score).collect();
            scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.0.cmp(&b.0)));
            for (id, s) in scored.into_iter().take(pool) {
                vector_ids.push(id.clone());
                vector_scores.insert(id, s);
            }
        }

        let fused = fuse_rankings(&vector_ids, &vector_scores, &keyword_ids, req.vector_weight, req.keyword_weight, req.rrf_k, req.min_score, top_k);
        if fused.ordered.is_empty() {
            return Ok(Vec::new());
        }
        let rows: Vec<ChunkRow> = self.store.get(&coll, &fused.ordered).await?.iter().map(ChunkRow::from_record).collect();
        Ok(build_hits(&fused, &rows, &terms, &vector_ids, &keyword_ids, &vector_scores))
    }
}
