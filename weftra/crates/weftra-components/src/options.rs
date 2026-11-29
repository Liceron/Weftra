//! [`BuiltinOptions`]: everything the built-in components need from their host (HTTP transport,
//! chat memory, local vector store, flow loading, model registry, and the spec-10 host services:
//! knowledge bases, memory bases, files, server info, MCP servers).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use nexura_core::http::DynTransport;
use nexura_core::{ChatModel, EmbeddingModel};
use weftra_core::value::{Data, Memory};
use weftra_core::wire::FlowDoc;
use weftra_core::{ComponentContext, ComponentError, FlowEngine};
use nexura_llm::{ModelRegistry, ProviderOptions};
use serde::{Deserialize, Serialize};
use nexura_vectorstores::InMemoryVectorStore;

use crate::memory::InMemoryMessageStore;

/// One flow known to a [`FlowLoader`].
#[derive(Debug, Clone, PartialEq)]
pub struct FlowSummary {
    /// Flow id.
    pub id: String,
    /// Flow name.
    pub name: String,
}

/// Loads flows by id or name for `RunFlow` / `SubFlow`. The server implements this over its flow store.
#[async_trait]
pub trait FlowLoader: Send + Sync {
    /// Load a flow by id or by name.
    async fn load_flow(&self, id_or_name: &str) -> Result<Arc<FlowDoc>, ComponentError>;
    /// List the flows that may be run from a component (used for the `flow_name_selected` options).
    async fn list_flows(&self) -> Result<Vec<FlowSummary>, ComponentError> {
        Ok(vec![])
    }
    /// Load a flow by id or name on behalf of `user` (multi-user servers scope lookups to the user's
    /// flows). Defaults to [`FlowLoader::load_flow`].
    async fn load_flow_for(&self, user: Option<&str>, id_or_name: &str) -> Result<Arc<FlowDoc>, ComponentError> {
        let _ = user;
        self.load_flow(id_or_name).await
    }
    /// The flows `user` may run from a component. Defaults to [`FlowLoader::list_flows`].
    async fn list_flows_for(&self, user: Option<&str>) -> Result<Vec<FlowSummary>, ComponentError> {
        let _ = user;
        self.list_flows().await
    }
    /// List the flows of `user` exposed as A2A agents (`A2AAgent` internal mode).
    async fn list_a2a(&self, _user: Option<&str>) -> Result<Vec<FlowSummary>, ComponentError> {
        Ok(vec![])
    }
}

// ---------------------------------------------------------------------------------------------
// Host-service traits (spec 10, 1.6.0). The server implements them over its tables; every trait has an
// in-memory implementation here for tests and standalone embedding. `user` is the run's user id
// (`ComponentContext::user_id()`), `None` in standalone runs.
// ---------------------------------------------------------------------------------------------

/// A knowledge base known to a [`KnowledgeRegistry`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KbInfo {
    /// Name (unique per user).
    pub name: String,
    /// Embedding model id used by the base.
    #[serde(default)]
    pub embedding_model: Option<String>,
    /// Embedding provider label.
    #[serde(default)]
    pub embedding_provider: Option<String>,
    /// Number of stored chunks.
    #[serde(default)]
    pub chunks: usize,
}

/// One row of `KnowledgeIngestion.column_config` (Langflow's column table).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KbColumnConfig {
    /// Column of the input table.
    pub column_name: String,
    /// Embed this column's text.
    #[serde(default)]
    pub vectorize: bool,
    /// Use this column as the row identifier (dedupe key).
    #[serde(default)]
    pub identifier: bool,
}

/// Result of [`KnowledgeRegistry::ingest`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct KbIngestReport {
    /// Knowledge base name.
    pub knowledge_base: String,
    /// Rows received.
    pub rows: usize,
    /// Chunks written.
    pub chunks: usize,
    /// Rows skipped as duplicates.
    pub skipped_duplicates: usize,
}

/// Named knowledge bases of a user (`Knowledge`, `KnowledgeIngestion`, `KnowledgeBase`).
#[async_trait]
pub trait KnowledgeRegistry: Send + Sync {
    /// The knowledge bases `user` can read.
    async fn list(&self, user: Option<&str>) -> Result<Vec<KbInfo>, ComponentError>;
    /// Open one knowledge base by name.
    async fn get(&self, user: Option<&str>, name: &str) -> Result<Arc<nexura_knowledge::KnowledgeBase>, ComponentError>;
    /// Ingest table rows (`column_config` selects the text and identifier columns).
    async fn ingest(
        &self,
        user: Option<&str>,
        name: &str,
        rows: Vec<Data>,
        column_config: Vec<KbColumnConfig>,
        chunk_size: usize,
        allow_duplicates: bool,
    ) -> Result<KbIngestReport, ComponentError>;
}

/// A memory base known to a [`MemoryBaseRegistry`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryBaseInfo {
    /// Id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Flow the memory base belongs to.
    #[serde(default)]
    pub flow_id: Option<String>,
}

/// Per-flow memory bases (`MemoryBase` component; Langflow "Memories").
#[async_trait]
pub trait MemoryBaseRegistry: Send + Sync {
    /// Memory bases of `user` attached to `flow_id` (all of the user's when `flow_id` is `None`).
    async fn list(&self, user: Option<&str>, flow_id: Option<&str>) -> Result<Vec<MemoryBaseInfo>, ComponentError>;
    /// The `top_k` memories most relevant to `query`, optionally restricted to one chat session.
    async fn search(&self, user: Option<&str>, id: &str, query: &str, top_k: usize, session_id: Option<&str>) -> Result<Vec<Data>, ComponentError>;
}

/// A file stored by a [`FileStore`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileRecord {
    /// Id (v2 file id).
    pub id: String,
    /// File name.
    pub name: String,
    /// Local path of the content.
    pub path: PathBuf,
    /// Size in bytes.
    pub size: u64,
    /// MIME type.
    #[serde(default)]
    pub mime: Option<String>,
}

/// User files (`File`, `SaveToFile`, `FileContentRetriever`, `ChatInput` attachments).
#[async_trait]
pub trait FileStore: Send + Sync {
    /// Resolve a v2 file id or a stored path of `user` to a local path (errors when not the user's).
    async fn resolve(&self, user: Option<&str>, id_or_path: &str) -> Result<PathBuf, ComponentError>;
    /// Store `bytes` as a new file of `user`.
    async fn save(&self, user: Option<&str>, name: &str, bytes: Vec<u8>, mime: Option<&str>) -> Result<FileRecord, ComponentError>;
}

/// Facts about the serving host (`Webhook` display fields, `InboundWebhookTrigger`).
#[async_trait]
pub trait ServerInfo: Send + Sync {
    /// Public base URL (`http://127.0.0.1:7860`).
    async fn public_base_url(&self) -> String;
    /// The webhook URL of a flow (`{base}/api/v1/webhook/{flow_id}`).
    async fn webhook_url(&self, flow_id: &str) -> String {
        format!("{}/api/v1/webhook/{flow_id}", self.public_base_url().await.trim_end_matches('/'))
    }
}

/// A user MCP server configuration (Langflow's `{name, config}` server object).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Server name.
    pub name: String,
    /// `stdio`, `sse` or `streamable_http`.
    pub transport: String,
    /// Endpoint URL (SSE / Streamable HTTP).
    #[serde(default)]
    pub url: Option<String>,
    /// Command (stdio).
    #[serde(default)]
    pub command: Option<String>,
    /// Arguments (stdio).
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment (stdio). Values may be secrets: never log them.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// HTTP headers (SSE / Streamable HTTP). Values may be secrets: never log them.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

/// Resolves the user's MCP servers by name (`MCPTools`).
#[async_trait]
pub trait McpServerResolver: Send + Sync {
    /// The configuration of server `name` of `user`.
    async fn resolve(&self, user: Option<&str>, name: &str) -> Result<McpServerConfig, ComponentError>;
    /// Names of the user's servers (dropdown options).
    async fn list(&self, _user: Option<&str>) -> Result<Vec<String>, ComponentError> {
        Ok(vec![])
    }
}

fn user_key(user: Option<&str>) -> String {
    user.unwrap_or("").to_owned()
}

/// Workspace id under which a [`KnowledgeRegistry`] keeps the knowledge bases of `user` inside a
/// `nexura_knowledge::KnowledgeBase`; the collection id is the knowledge base name. Components search
/// `(kb_workspace(user), name)` of the base returned by [`KnowledgeRegistry::get`].
pub fn kb_workspace(user: Option<&str>) -> String {
    match user {
        Some(u) if !u.is_empty() => u.to_owned(),
        _ => "default".to_owned(),
    }
}

/// `(user, name)` -> knowledge base.
type KbMap = BTreeMap<(String, String), Arc<nexura_knowledge::KnowledgeBase>>;
/// `(user, info, rows)`.
type MemoryBaseEntry = (String, MemoryBaseInfo, Vec<Data>);

/// In-memory [`KnowledgeRegistry`]: named `KnowledgeBase`s per user, ingesting with the base's own
/// chunker and embeddings (`chunk_size` is not applied: the base's chunker decides; identical content
/// is always deduplicated by the base, whatever `allow_duplicates` says).
#[derive(Default, Clone)]
pub struct InMemoryKnowledgeRegistry {
    bases: Arc<parking_lot::Mutex<KbMap>>,
}

impl InMemoryKnowledgeRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }
    /// Register `kb` under `name` for `user`.
    pub fn insert(&self, user: Option<&str>, name: &str, kb: Arc<nexura_knowledge::KnowledgeBase>) {
        self.bases.lock().insert((user_key(user), name.to_owned()), kb);
    }
}

#[async_trait]
impl KnowledgeRegistry for InMemoryKnowledgeRegistry {
    async fn list(&self, user: Option<&str>) -> Result<Vec<KbInfo>, ComponentError> {
        let u = user_key(user);
        let bases: Vec<(String, Arc<nexura_knowledge::KnowledgeBase>)> = self.bases.lock().iter().filter(|((owner, _), _)| *owner == u).map(|((_, n), kb)| (n.clone(), kb.clone())).collect();
        let ws = kb_workspace(user);
        Ok(bases
            .into_iter()
            .map(|(name, kb)| {
                let chunks = kb.list_documents(&ws, &name).iter().map(|d| d.chunk_count).sum();
                KbInfo { name, embedding_model: None, embedding_provider: None, chunks }
            })
            .collect())
    }
    async fn get(&self, user: Option<&str>, name: &str) -> Result<Arc<nexura_knowledge::KnowledgeBase>, ComponentError> {
        self.bases.lock().get(&(user_key(user), name.to_owned())).cloned().ok_or_else(|| ComponentError::build(format!("knowledge base '{name}' was not found")))
    }
    async fn ingest(&self, user: Option<&str>, name: &str, rows: Vec<Data>, column_config: Vec<KbColumnConfig>, _chunk_size: usize, allow_duplicates: bool) -> Result<KbIngestReport, ComponentError> {
        let kb = self.get(user, name).await?;
        let ws = kb_workspace(user);
        let text_cols: Vec<&str> = column_config.iter().filter(|c| c.vectorize).map(|c| c.column_name.as_str()).collect();
        let id_cols: Vec<&str> = column_config.iter().filter(|c| c.identifier).map(|c| c.column_name.as_str()).collect();
        let mut report = KbIngestReport { knowledge_base: name.to_owned(), rows: rows.len(), ..KbIngestReport::default() };
        let exec = nexura_core::ExecutionContext::new();
        for (i, row) in rows.iter().enumerate() {
            let text = if text_cols.is_empty() {
                row.get_text()
            } else {
                text_cols.iter().filter_map(|c| row.data.get(*c)).map(crate::util::json_to_string).collect::<Vec<_>>().join("\n")
            };
            if text.trim().is_empty() {
                continue;
            }
            let id = if id_cols.is_empty() {
                use sha2::Digest;
                format!("{:x}", sha2::Sha256::digest(text.as_bytes()))
            } else {
                id_cols.iter().filter_map(|c| row.data.get(*c)).map(crate::util::json_to_string).collect::<Vec<_>>().join("|")
            };
            let mut meta = row.data.clone();
            meta.remove(&row.text_key);
            let title = if allow_duplicates { format!("{id}#{i}") } else { id };
            let req = nexura_knowledge::IngestRequest::new(ws.clone(), name, title, text).with_metadata(meta);
            let outcome = kb.ingest(req, &exec).await.map_err(crate::util::nx)?;
            if outcome.deduplicated {
                report.skipped_duplicates += 1;
            } else {
                report.chunks += outcome.document.chunk_count;
            }
        }
        Ok(report)
    }
}

/// In-memory [`MemoryBaseRegistry`]: memory bases holding `Data` rows, searched by keyword overlap.
#[derive(Default, Clone)]
pub struct InMemoryMemoryBases {
    bases: Arc<parking_lot::Mutex<Vec<MemoryBaseEntry>>>,
}

impl InMemoryMemoryBases {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }
    /// Add a memory base of `user` with its rows (rows may carry `session_id`).
    pub fn insert(&self, user: Option<&str>, info: MemoryBaseInfo, rows: Vec<Data>) {
        self.bases.lock().push((user_key(user), info, rows));
    }
}

fn keyword_score(query: &str, text: &str) -> usize {
    let text = text.to_lowercase();
    query.to_lowercase().split_whitespace().filter(|w| w.len() > 1 && text.contains(*w)).count()
}

#[async_trait]
impl MemoryBaseRegistry for InMemoryMemoryBases {
    async fn list(&self, user: Option<&str>, flow_id: Option<&str>) -> Result<Vec<MemoryBaseInfo>, ComponentError> {
        let u = user_key(user);
        Ok(self.bases.lock().iter().filter(|(o, i, _)| *o == u && (flow_id.is_none() || i.flow_id.as_deref() == flow_id)).map(|(_, i, _)| i.clone()).collect())
    }
    async fn search(&self, user: Option<&str>, id: &str, query: &str, top_k: usize, session_id: Option<&str>) -> Result<Vec<Data>, ComponentError> {
        let u = user_key(user);
        let bases = self.bases.lock();
        let (_, _, rows) = bases.iter().find(|(o, i, _)| *o == u && i.id == id).ok_or_else(|| ComponentError::build(format!("memory base '{id}' was not found")))?;
        let mut scored: Vec<(usize, usize, &Data)> = rows
            .iter()
            .enumerate()
            .filter(|(_, d)| session_id.is_none_or(|s| d.data.get("session_id").and_then(serde_json::Value::as_str) == Some(s)))
            .map(|(i, d)| (keyword_score(query, &d.get_text()), i, d))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        Ok(scored.into_iter().take(top_k).map(|(_, _, d)| d.clone()).collect())
    }
}

/// In-memory [`FileStore`] writing below a directory (one subdirectory per user).
#[derive(Clone)]
pub struct DirFileStore {
    root: PathBuf,
    files: Arc<parking_lot::Mutex<BTreeMap<String, (String, FileRecord)>>>,
}

impl DirFileStore {
    /// Store files below `root` (created on first save).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into(), files: Arc::new(parking_lot::Mutex::new(BTreeMap::new())) }
    }
}

#[async_trait]
impl FileStore for DirFileStore {
    async fn resolve(&self, user: Option<&str>, id_or_path: &str) -> Result<PathBuf, ComponentError> {
        let u = user_key(user);
        if let Some((owner, rec)) = self.files.lock().get(id_or_path) {
            return if *owner == u { Ok(rec.path.clone()) } else { Err(ComponentError::build(format!("file '{id_or_path}' was not found"))) };
        }
        let dir = self.root.join(if u.is_empty() { "_" } else { &u });
        let p = dir.join(id_or_path);
        let c = std::fs::canonicalize(&p).map_err(|_| ComponentError::build(format!("file '{id_or_path}' was not found")))?;
        let dir_c = std::fs::canonicalize(&dir).map_err(|_| ComponentError::build(format!("file '{id_or_path}' was not found")))?;
        if !c.starts_with(&dir_c) {
            return Err(ComponentError::build(format!("file '{id_or_path}' was not found")));
        }
        Ok(c)
    }
    async fn save(&self, user: Option<&str>, name: &str, bytes: Vec<u8>, mime: Option<&str>) -> Result<FileRecord, ComponentError> {
        let u = user_key(user);
        let safe: String = Path::new(name).file_name().and_then(|n| n.to_str()).unwrap_or("file").to_owned();
        let id = uuid::Uuid::new_v4().to_string();
        let dir = self.root.join(if u.is_empty() { "_" } else { &u }).join(&id);
        std::fs::create_dir_all(&dir).map_err(|e| ComponentError::build(format!("cannot create the file directory: {e}")))?;
        let path = dir.join(&safe);
        std::fs::write(&path, &bytes).map_err(|e| ComponentError::build(format!("cannot write '{safe}': {e}")))?;
        let rec = FileRecord { id: id.clone(), name: safe, path, size: bytes.len() as u64, mime: mime.map(str::to_owned) };
        self.files.lock().insert(id, (u, rec.clone()));
        Ok(rec)
    }
}

/// Fixed [`ServerInfo`].
#[derive(Debug, Clone)]
pub struct StaticServerInfo {
    base: String,
}

impl StaticServerInfo {
    /// A host reachable at `base` (`http://127.0.0.1:7860`).
    pub fn new(base: impl Into<String>) -> Self {
        Self { base: base.into() }
    }
}

#[async_trait]
impl ServerInfo for StaticServerInfo {
    async fn public_base_url(&self) -> String {
        self.base.clone()
    }
}

/// In-memory [`McpServerResolver`].
#[derive(Default, Clone)]
pub struct InMemoryMcpServers {
    servers: Arc<parking_lot::Mutex<Vec<(String, McpServerConfig)>>>,
}

impl InMemoryMcpServers {
    /// An empty resolver.
    pub fn new() -> Self {
        Self::default()
    }
    /// Add a server of `user`.
    pub fn insert(&self, user: Option<&str>, cfg: McpServerConfig) {
        self.servers.lock().push((user_key(user), cfg));
    }
}

#[async_trait]
impl McpServerResolver for InMemoryMcpServers {
    async fn resolve(&self, user: Option<&str>, name: &str) -> Result<McpServerConfig, ComponentError> {
        let u = user_key(user);
        self.servers.lock().iter().find(|(o, c)| *o == u && c.name == name).map(|(_, c)| c.clone()).ok_or_else(|| ComponentError::build(format!("MCP server '{name}' was not found")))
    }
    async fn list(&self, user: Option<&str>) -> Result<Vec<String>, ComponentError> {
        let u = user_key(user);
        Ok(self.servers.lock().iter().filter(|(o, _)| *o == u).map(|(_, c)| c.name.clone()).collect())
    }
}

/// A fixed set of flows (tests, embedding, simple deployments).
#[derive(Default, Clone)]
pub struct StaticFlowLoader {
    flows: Vec<Arc<FlowDoc>>,
}

impl StaticFlowLoader {
    /// An empty loader.
    pub fn new() -> Self {
        Self::default()
    }
    /// Add a flow (it is found by its `id` or `name`).
    pub fn with_flow(mut self, flow: FlowDoc) -> Self {
        self.flows.push(Arc::new(flow));
        self
    }
}

#[async_trait]
impl FlowLoader for StaticFlowLoader {
    async fn load_flow(&self, id_or_name: &str) -> Result<Arc<FlowDoc>, ComponentError> {
        self.flows
            .iter()
            .find(|f| f.id.as_str() == Some(id_or_name) || f.name.as_str() == Some(id_or_name))
            .cloned()
            .ok_or_else(|| ComponentError::build(format!("flow '{id_or_name}' was not found")))
    }
    async fn list_flows(&self) -> Result<Vec<FlowSummary>, ComponentError> {
        Ok(self
            .flows
            .iter()
            .map(|f| FlowSummary { id: f.id.as_str().unwrap_or_default().to_owned(), name: f.name.as_str().unwrap_or_default().to_owned() })
            .collect())
    }
}

/// Late-bound handle to the engine that runs the registry's components. `RunFlow` / `SubFlow` need an
/// engine to run other flows, but the engine owns the registry, so the handle is filled after both exist:
/// build the options, call [`crate::builtin_registry`], create the `FlowEngine`, then [`EngineHandle::bind`].
#[derive(Clone, Default)]
pub struct EngineHandle {
    slot: Arc<OnceLock<Weak<FlowEngine>>>,
}

impl EngineHandle {
    /// An unbound handle.
    pub fn new() -> Self {
        Self::default()
    }
    /// Bind the engine (a weak reference, so the handle never keeps it alive). Returns false when already bound.
    pub fn bind(&self, engine: &Arc<FlowEngine>) -> bool {
        self.slot.set(Arc::downgrade(engine)).is_ok()
    }
    /// The engine, when bound and still alive.
    pub fn get(&self) -> Option<Arc<FlowEngine>> {
        self.slot.get().and_then(Weak::upgrade)
    }
}

/// Which hosts the URL and API-request components may reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkPolicy {
    /// Refuse `localhost`, loopback, private, link-local and unspecified addresses (SSRF guard).
    pub block_private_hosts: bool,
}

impl Default for NetworkPolicy {
    fn default() -> Self {
        Self { block_private_hosts: true }
    }
}

/// Options shared by the built-in components. Cheap to clone (everything is behind `Arc`).
#[derive(Clone)]
pub struct BuiltinOptions {
    /// HTTP transport for every provider client and the URL / API-request components. `None` uses the
    /// shared `reqwest` transport; tests inject `MockTransport`.
    pub transport: Option<DynTransport>,
    /// Registry for providers without a dedicated client (the offline `fake` provider is built in).
    pub models: Arc<ModelRegistry>,
    /// Chat memory read by `Memory` and written by chat components and `StoreMessage`.
    pub memory: Arc<dyn Memory>,
    /// Backing store of the local vector store components (shared by every vertex and run).
    pub vector_store: Arc<InMemoryVectorStore>,
    /// Flow source for `RunFlow` / `SubFlow`.
    pub flows: Option<Arc<dyn FlowLoader>>,
    /// Engine handle for `RunFlow` / `SubFlow`.
    pub engine: EngineHandle,
    /// When set, `File` and `Directory` only read below this directory.
    pub file_root: Option<PathBuf>,
    /// Network guard for URL fetching.
    pub network: NetworkPolicy,
    /// Knowledge base read by the `KnowledgeBase` component. Host-supplied: `None` when the host has none.
    #[cfg(feature = "knowledge")]
    pub knowledge: Option<Arc<nexura_knowledge::KnowledgeBase>>,
    /// Named knowledge bases (`Knowledge`, `KnowledgeIngestion`, `KnowledgeBase`).
    pub knowledge_registry: Option<Arc<dyn KnowledgeRegistry>>,
    /// Memory bases (`MemoryBase`).
    pub memory_bases: Option<Arc<dyn MemoryBaseRegistry>>,
    /// User files (`File`, `SaveToFile`, `FileContentRetriever`, `ChatInput` attachments).
    pub file_store: Option<Arc<dyn FileStore>>,
    /// Serving host facts (`Webhook`, `InboundWebhookTrigger`).
    pub server_info: Option<Arc<dyn ServerInfo>>,
    /// User MCP servers (`MCPTools`).
    pub mcp_servers: Option<Arc<dyn McpServerResolver>>,
    /// Force every model / embedding component through this [`ModelRegistry`] provider (`fake` in demos
    /// and tests), whatever provider and model the flow stores; `api_key` becomes optional while set.
    /// A per-run `RunRequest.model_override` wins over it (see [`BuiltinOptions::model_override_for`]).
    pub model_override: Option<String>,
}

impl Default for BuiltinOptions {
    fn default() -> Self {
        Self {
            transport: None,
            models: Arc::new(ModelRegistry::with_builtins()),
            memory: Arc::new(InMemoryMessageStore::new()),
            vector_store: Arc::new(InMemoryVectorStore::new()),
            flows: None,
            engine: EngineHandle::new(),
            file_root: None,
            network: NetworkPolicy::default(),
            #[cfg(feature = "knowledge")]
            knowledge: None,
            knowledge_registry: None,
            memory_bases: None,
            file_store: None,
            server_info: None,
            mcp_servers: None,
            model_override: None,
        }
    }
}

impl BuiltinOptions {
    /// Default options.
    pub fn new() -> Self {
        Self::default()
    }
    /// Use `t` for every HTTP call.
    pub fn with_transport(mut self, t: DynTransport) -> Self {
        self.transport = Some(t);
        self
    }
    /// Use a custom model registry.
    pub fn with_models(mut self, m: Arc<ModelRegistry>) -> Self {
        self.models = m;
        self
    }
    /// Use a custom chat memory (the server's message table).
    pub fn with_memory(mut self, m: Arc<dyn Memory>) -> Self {
        self.memory = m;
        self
    }
    /// Use a custom local vector store.
    pub fn with_vector_store(mut self, s: Arc<InMemoryVectorStore>) -> Self {
        self.vector_store = s;
        self
    }
    /// Provide a flow loader.
    pub fn with_flows(mut self, f: Arc<dyn FlowLoader>) -> Self {
        self.flows = Some(f);
        self
    }
    /// Restrict file access to `root`.
    pub fn with_file_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.file_root = Some(root.into());
        self
    }
    /// Provide the knowledge base that `KnowledgeBase` searches and `search_knowledge` tools query.
    #[cfg(feature = "knowledge")]
    pub fn with_knowledge_base(mut self, kb: Arc<nexura_knowledge::KnowledgeBase>) -> Self {
        self.knowledge = Some(kb);
        self
    }
    /// Allow (or block) private network hosts.
    pub fn allow_private_hosts(mut self, allow: bool) -> Self {
        self.network.block_private_hosts = !allow;
        self
    }
    /// Force every model / embedding component through the model-registry provider `provider`
    /// (spec 10, 1.3; `fake` for offline demos and tests).
    pub fn with_model_override(mut self, provider: impl Into<String>) -> Self {
        self.model_override = Some(provider.into());
        self
    }
    /// Provide the named knowledge bases.
    pub fn with_knowledge_registry(mut self, r: Arc<dyn KnowledgeRegistry>) -> Self {
        self.knowledge_registry = Some(r);
        self
    }
    /// Provide the memory bases.
    pub fn with_memory_bases(mut self, r: Arc<dyn MemoryBaseRegistry>) -> Self {
        self.memory_bases = Some(r);
        self
    }
    /// Provide the user file store.
    pub fn with_file_store(mut self, s: Arc<dyn FileStore>) -> Self {
        self.file_store = Some(s);
        self
    }
    /// Provide the serving host facts.
    pub fn with_server_info(mut self, s: Arc<dyn ServerInfo>) -> Self {
        self.server_info = Some(s);
        self
    }
    /// Provide the user MCP servers.
    pub fn with_mcp_servers(mut self, r: Arc<dyn McpServerResolver>) -> Self {
        self.mcp_servers = Some(r);
        self
    }

    /// The model override in force for a build: the run's `RunRequest.model_override` first, then
    /// [`BuiltinOptions::model_override`].
    pub fn model_override_for(&self, ctx: &ComponentContext) -> Option<String> {
        ctx.model_override().map(str::to_owned).or_else(|| self.model_override.clone()).filter(|p| !p.trim().is_empty())
    }
    /// When an override is in force, the chat model `<provider>:<model>` from [`BuiltinOptions::models`]
    /// (`model` = the stored model name, or `fake-model` when blank). `None` without an override.
    pub fn override_chat_model(&self, ctx: &ComponentContext, model: &str) -> Option<Result<Arc<dyn ChatModel>, ComponentError>> {
        let provider = self.model_override_for(ctx)?;
        let model = if model.trim().is_empty() { "fake-model" } else { model.trim() };
        Some(self.models.init_chat_model(&format!("{provider}:{model}"), &ProviderOptions::new()).map_err(crate::util::nx))
    }
    /// When an override is in force, the embedding model `<provider>:<model>`. `None` without an override.
    pub fn override_embeddings(&self, ctx: &ComponentContext, model: &str) -> Option<Result<Arc<dyn EmbeddingModel>, ComponentError>> {
        let provider = self.model_override_for(ctx)?;
        let model = if model.trim().is_empty() { "fake-embedding" } else { model.trim() };
        Some(self.models.init_embedding_model(&format!("{provider}:{model}"), &ProviderOptions::new()).map_err(crate::util::nx))
    }

    /// The transport to hand to provider clients.
    pub(crate) fn transport_or_default(&self) -> DynTransport {
        self.transport.clone().unwrap_or_else(nexura_core::http::ReqwestTransport::shared)
    }

    /// Resolve a user-supplied path of `user`. The only way components turn a user path into a local one:
    /// with a host [`FileStore`] the store alone decides (it accepts only the user's own files, and a refusal is
    /// final: there is no fallback to `file_root`, which holds every user's files); without one the path is taken
    /// below `file_root` (see `resolve_root_path`).
    pub(crate) async fn resolve_user_path(&self, user: Option<&str>, raw: &str) -> Result<PathBuf, ComponentError> {
        match &self.file_store {
            Some(fs) => fs.resolve(user, raw.trim()).await,
            None => self.resolve_root_path(raw),
        }
    }

    /// A server-side path that is not one of a user's files (a credentials file, a SQLite database): below `file_root`
    /// only, and refused on a host with a file store, whose `file_root` holds every user's files.
    pub(crate) fn resolve_server_path(&self, raw: &str) -> Result<PathBuf, ComponentError> {
        if self.file_store.is_some() {
            return Err(ComponentError::build("server file paths are not available on a multi-user host"));
        }
        self.resolve_root_path(raw)
    }

    /// Like [`Self::resolve_user_path`] for a directory that may not exist yet. A host with a file store has no
    /// per-user directories, so user-chosen directories are refused there.
    pub(crate) fn resolve_user_dir_for_write(&self, raw: &str) -> Result<PathBuf, ComponentError> {
        if self.file_store.is_some() {
            return Err(ComponentError::build("directories on the server are not available on a multi-user host"));
        }
        self.resolve_root_path_for_write(raw)
    }

    /// Resolve a path below `file_root` (or the working directory): relative paths are joined to `file_root`;
    /// with a `file_root` the canonical result must stay inside it. Private on purpose: components use
    /// [`Self::resolve_user_path`], which honours the host file store.
    fn resolve_root_path(&self, raw: &str) -> Result<PathBuf, ComponentError> {
        let p = Path::new(raw.trim());
        match &self.file_root {
            None => Ok(p.to_path_buf()),
            Some(root) => {
                let joined = if p.is_absolute() { p.to_path_buf() } else { root.join(p) };
                let root_c = std::fs::canonicalize(root).map_err(|e| ComponentError::build(format!("file root is not accessible: {e}")))?;
                let c = std::fs::canonicalize(&joined).map_err(|e| ComponentError::build(format!("cannot access '{raw}': {e}")))?;
                if !c.starts_with(&root_c) {
                    return Err(ComponentError::build(format!("path '{raw}' is outside the allowed file root")));
                }
                Ok(c)
            }
        }
    }

    /// Like `resolve_root_path` for a directory that may not exist yet (checks the nearest existing parent).
    fn resolve_root_path_for_write(&self, raw: &str) -> Result<PathBuf, ComponentError> {
        let Some(root) = &self.file_root else { return Ok(PathBuf::from(raw.trim())) };
        let p = Path::new(raw.trim());
        let joined = if p.is_absolute() { p.to_path_buf() } else { root.join(p) };
        let root_c = std::fs::canonicalize(root).map_err(|e| ComponentError::build(format!("file root is not accessible: {e}")))?;
        let mut existing = joined.as_path();
        while !existing.exists() {
            existing = existing.parent().ok_or_else(|| ComponentError::build("invalid path"))?;
        }
        let c = std::fs::canonicalize(existing).map_err(|e| ComponentError::build(e.to_string()))?;
        if !c.starts_with(&root_c) || joined.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            return Err(ComponentError::build(format!("path '{raw}' is outside the allowed file root")));
        }
        Ok(joined)
    }
}
