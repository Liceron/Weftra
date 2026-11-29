//! Host services for the built-in components (spec 10, 1.6.0), implemented over the server's tables:
//! flow loading for `RunFlow` / `SubFlow` / `FlowTool` / `A2AAgent`, user files, server facts, MCP
//! servers, knowledge bases and memory bases. Every lookup is scoped to the run's user
//! (`ComponentContext::user_id`); without a user (standalone runs) only the auto-login superuser is
//! assumed, and in multi-user mode nothing is found.
//!
//! The component registry is built before the [`AppState`] that owns it, so the services reach the
//! state through a [`StateHandle`] bound by [`builtin_state`].

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use weftra_components::options::{FileRecord as CompFileRecord, FileStore, FlowLoader, FlowSummary, McpServerConfig, McpServerResolver, ServerInfo};
use weftra_components::BuiltinOptions;
use weftra_core::wire::FlowDoc;
use weftra_core::ComponentError;
use serde_json::json;

use crate::config::ServerConfig;
use crate::model::{Flow, FlowQuery};
use crate::state::{AppState, ServerError, StateHandle};

/// The server side of the component host traits.
#[derive(Clone)]
pub struct ServerHost {
    handle: StateHandle,
}

fn not_found(what: &str, name: &str) -> ComponentError {
    ComponentError::build(format!("{what} '{name}' was not found"))
}

impl ServerHost {
    /// Services reaching the state through `handle`.
    pub fn new(handle: StateHandle) -> Self {
        Self { handle }
    }

    pub(crate) fn state(&self) -> Result<AppState, ComponentError> {
        self.handle.get().ok_or_else(|| ComponentError::build("the server is not running"))
    }

    /// The user a lookup runs as: the run's user, else the superuser in single-user (auto-login) mode.
    pub(crate) async fn user(&self, st: &AppState, user: Option<&str>) -> Option<String> {
        match user.filter(|u| !u.is_empty()) {
            Some(u) => Some(u.to_owned()),
            None if st.config.auto_login() => st.superuser().await.ok().flatten().map(|u| u.id),
            None => None,
        }
    }

    async fn user_flows(&self, st: &AppState, user_id: &str) -> Result<Vec<Flow>, ComponentError> {
        let q = FlowQuery { user_id: Some(user_id.to_owned()), flows_only: true, ..FlowQuery::default() };
        st.store.list_flows(&q).await.map(|(f, _)| f).map_err(|e| ComponentError::build(e.to_string()))
    }
}

pub(crate) fn flow_doc(f: &Flow) -> Result<Arc<FlowDoc>, ComponentError> {
    let v = json!({"id": f.id, "name": f.name, "description": f.description, "endpoint_name": f.endpoint_name, "data": f.data.clone().unwrap_or_else(|| json!({"nodes": [], "edges": []}))});
    FlowDoc::from_value(v).map(Arc::new).map_err(|e| ComponentError::build(format!("flow '{}' is invalid: {e}", f.name)))
}

#[async_trait]
impl FlowLoader for ServerHost {
    async fn load_flow(&self, id_or_name: &str) -> Result<Arc<FlowDoc>, ComponentError> {
        self.load_flow_for(None, id_or_name).await
    }
    async fn list_flows(&self) -> Result<Vec<FlowSummary>, ComponentError> {
        self.list_flows_for(None).await
    }
    /// A flow of `user` by id, endpoint name or name (never another user's flow).
    async fn load_flow_for(&self, user: Option<&str>, id_or_name: &str) -> Result<Arc<FlowDoc>, ComponentError> {
        let st = self.state()?;
        let uid = self.user(&st, user).await.ok_or_else(|| not_found("flow", id_or_name))?;
        if let Some(f) = st.store.get_flow(&uid, id_or_name).await.map_err(|e| ComponentError::build(e.to_string()))? {
            return flow_doc(&f);
        }
        let flows = self.user_flows(&st, &uid).await?;
        let f = flows.iter().find(|f| f.endpoint_name.as_deref() == Some(id_or_name)).or_else(|| flows.iter().find(|f| f.name == id_or_name)).ok_or_else(|| not_found("flow", id_or_name))?;
        flow_doc(f)
    }
    async fn list_flows_for(&self, user: Option<&str>) -> Result<Vec<FlowSummary>, ComponentError> {
        let st = self.state()?;
        let Some(uid) = self.user(&st, user).await else { return Ok(vec![]) };
        Ok(self.user_flows(&st, &uid).await?.into_iter().map(|f| FlowSummary { id: f.id, name: f.name }).collect())
    }
    async fn list_a2a(&self, user: Option<&str>) -> Result<Vec<FlowSummary>, ComponentError> {
        let st = self.state()?;
        let Some(uid) = self.user(&st, user).await else { return Ok(vec![]) };
        Ok(self.user_flows(&st, &uid).await?.into_iter().filter(|f| f.a2a_enabled).map(|f| FlowSummary { id: f.id, name: f.name }).collect())
    }
}

#[async_trait]
impl ServerInfo for ServerHost {
    async fn public_base_url(&self) -> String {
        match self.state() {
            Ok(st) => st.config.base_url(),
            Err(_) => "http://127.0.0.1:7860".into(),
        }
    }
}

#[async_trait]
impl FileStore for ServerHost {
    /// A v2 file id of `user`, or a per-flow path `<flow id>/<name>` of one of the user's flows.
    async fn resolve(&self, user: Option<&str>, id_or_path: &str) -> Result<PathBuf, ComponentError> {
        let st = self.state()?;
        let uid = self.user(&st, user).await.ok_or_else(|| not_found("file", id_or_path))?;
        let raw = id_or_path.trim();
        if let Some(rec) = st.store.get_file(&uid, raw).await.map_err(|e| ComponentError::build(e.to_string()))? {
            return Ok(st.config.files_dir.join(&rec.path));
        }
        let (flow_id, name) = raw.split_once('/').ok_or_else(|| not_found("file", raw))?;
        let name = crate::routes::files::sanitize_name(name).filter(|n| n == name).ok_or_else(|| not_found("file", raw))?;
        if st.store.get_flow(&uid, flow_id).await.map_err(|e| ComponentError::build(e.to_string()))?.is_none() {
            return Err(not_found("file", raw));
        }
        let p = st.config.files_dir.join(flow_id).join(name);
        if !p.is_file() {
            return Err(not_found("file", raw));
        }
        Ok(p)
    }
    async fn save(&self, user: Option<&str>, name: &str, bytes: Vec<u8>, mime: Option<&str>) -> Result<CompFileRecord, ComponentError> {
        let st = self.state()?;
        let uid = self.user(&st, user).await.ok_or_else(|| ComponentError::build("files can only be saved for a signed-in user"))?;
        let rec = crate::routes::files::store_user_file(&st, &uid, name, &bytes).await.map_err(|e| ComponentError::build(format!("cannot save '{name}': {}", e.detail)))?;
        Ok(CompFileRecord { id: rec.id, name: rec.name, path: st.config.files_dir.join(&rec.path), size: rec.size.max(0) as u64, mime: mime.map(str::to_owned) })
    }
}

#[async_trait]
impl McpServerResolver for ServerHost {
    /// The user's stored server (decrypted), subject to the destination policy and the stdio switch.
    async fn resolve(&self, user: Option<&str>, name: &str) -> Result<McpServerConfig, ComponentError> {
        let st = self.state()?;
        let uid = self.user(&st, user).await.ok_or_else(|| not_found("MCP server", name))?;
        let row = st.store.get_mcp_server(&uid, name).await.map_err(|e| ComponentError::build(e.to_string()))?.ok_or_else(|| not_found("MCP server", name))?;
        let cfg = crate::routes::mcp_servers::decrypt_row(&st, &row).map_err(|e| ComponentError::build(e.detail.to_string()))?;
        let transport = crate::routes::mcp_servers::transport_of(&cfg).ok_or_else(|| ComponentError::build(format!("MCP server '{name}' has no command or url")))?;
        if transport == "stdio" && !st.config.allow_mcp_stdio {
            return Err(ComponentError::build("stdio MCP servers are disabled on this server (--allow-mcp-stdio)"));
        }
        let url = cfg.get("url").and_then(serde_json::Value::as_str).map(str::to_owned);
        if let Some(u) = &url {
            crate::outbound::check_url(u, st.config.allow_private_destinations).map_err(ComponentError::build)?;
        }
        let strings = |key: &str| -> std::collections::BTreeMap<String, String> {
            cfg.get(key).and_then(serde_json::Value::as_object).map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned()))).collect()).unwrap_or_default()
        };
        Ok(McpServerConfig {
            name: name.to_owned(),
            transport: transport.to_owned(),
            url,
            command: cfg.get("command").and_then(serde_json::Value::as_str).map(str::to_owned),
            args: cfg.get("args").and_then(serde_json::Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
            env: strings("env"),
            headers: strings("headers"),
        })
    }
    async fn list(&self, user: Option<&str>) -> Result<Vec<String>, ComponentError> {
        let st = self.state()?;
        let Some(uid) = self.user(&st, user).await else { return Ok(vec![]) };
        Ok(st.store.list_mcp_servers(&uid).await.map_err(|e| ComponentError::build(e.to_string()))?.into_iter().map(|r| r.name).collect())
    }
}

/// The component options of the shipped binary: real HTTP transport, files confined to the files
/// directory, the server's host services and the configured model override.
pub fn builtin_options(cfg: &ServerConfig, handle: &StateHandle) -> BuiltinOptions {
    let host = Arc::new(ServerHost::new(handle.clone()));
    let mut opts = BuiltinOptions::new()
        .with_transport(nexura_core::http::ReqwestTransport::shared())
        .with_file_root(cfg.files_dir.clone())
        .with_flows(host.clone())
        .with_file_store(host.clone())
        .with_server_info(host.clone())
        .with_mcp_servers(host.clone())
        .with_knowledge_registry(host.clone())
        .with_memory_bases(host.clone())
        .allow_private_hosts(cfg.allow_private_destinations);
    if let Some(p) = &cfg.model_override {
        opts = opts.with_model_override(p.clone());
    }
    opts
}

/// Open the server with the full built-in component catalog wired to the server's host services
/// (`RunFlow` / `SubFlow` run on the shared engine as the calling user).
pub async fn builtin_state(cfg: ServerConfig) -> Result<AppState, ServerError> {
    builtin_state_with(cfg, |o| o).await
}

/// [`builtin_state`] with a hook to adjust the options (tests inject a mock transport).
pub async fn builtin_state_with(cfg: ServerConfig, adjust: impl FnOnce(BuiltinOptions) -> BuiltinOptions) -> Result<AppState, ServerError> {
    std::fs::create_dir_all(&cfg.files_dir)?;
    let handle = StateHandle::new();
    let opts = adjust(builtin_options(&cfg, &handle));
    let mut registry = weftra_components::builtin_registry(opts.clone());
    // opt-in out-of-process workers (spec 10, 2.8): external components and Python custom components
    let workers = crate::workers::install(&cfg, &mut registry).await?;
    let state = AppState::new(cfg, Arc::new(registry)).await?;
    state.set_workers(workers);
    handle.bind(&state);
    opts.engine.bind(&state.engine);
    Ok(state)
}
