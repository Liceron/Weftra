//! Out-of-process component workers (spec 10, 2.8), all opt-in.
//!
//! * **External workers** (`WEFTRA_COMPONENT_WORKERS`): any program speaking the
//!   [component worker protocol](protocol). At startup each worker's `list` result is registered in the
//!   component registry, so its components appear in `/api/v1/all` like built-ins and every build runs
//!   in the worker.
//! * **Python custom components** (`WEFTRA_PYTHON_COMPONENTS=true`, `WEFTRA_PYTHON=<python with
//!   lfx>`): the embedded `lfx_worker.py` runs Langflow component code. Nodes whose type is not registered
//!   but that carry Python `code` build through it, and `/custom_component`, `/custom_component/update` and
//!   `/validate/code` use it instead of answering 400.
//!
//! Workers run with the server's OS user: this is not a sandbox. Only authenticated callers and stored
//! flows reach the Python worker (see [`guard_replacement_graph`] and `routes/custom.rs`).

pub mod component;
pub mod pool;
pub mod protocol;

use std::sync::Arc;
use std::time::Duration;

use weftra_core::ComponentRegistry;
use serde_json::Value;

use crate::config::ServerConfig;
use crate::error::{ApiError, ApiResult};
use crate::state::ServerError;

pub use component::{template_from_node, PythonFallback, Target, WorkerComponent};
pub use pool::{WorkerError, WorkerPool, WorkerSpec};

/// The embedded Python worker (Langflow custom components through `lfx`).
pub const LFX_WORKER_SOURCE: &str = include_str!("lfx_worker.py");

/// Timeout of `hello` (the Python worker imports lfx, which takes seconds).
const HELLO_TIMEOUT: Duration = Duration::from_secs(180);
/// Timeout of `list`, `describe`, `update` and `validate`.
pub const EDIT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Default)]
struct Inner {
    external: Vec<Arc<WorkerPool>>,
    python: Option<Arc<WorkerPool>>,
}

/// The running workers of a server (empty unless configured). Cheap to clone.
#[derive(Clone, Default)]
pub struct Workers(Arc<Inner>);

impl std::fmt::Debug for Workers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workers").field("external", &self.0.external.len()).field("python", &self.0.python.is_some()).finish()
    }
}

impl Workers {
    /// The Python worker pool, when Python custom components are enabled.
    pub fn python(&self) -> Option<&Arc<WorkerPool>> {
        self.0.python.as_ref()
    }
    /// True when Python custom components are enabled.
    pub fn python_enabled(&self) -> bool {
        self.0.python.is_some()
    }
    /// The external worker pools.
    pub fn external(&self) -> &[Arc<WorkerPool>] {
        &self.0.external
    }
    /// Kill every worker process (server shutdown).
    pub fn shutdown(&self) {
        for p in self.0.external.iter().chain(self.0.python.iter()) {
            p.shutdown();
        }
    }
}

/// The command of the Python worker: `<python> -I -c <embedded lfx_worker.py>` (isolated mode: no
/// PYTHONPATH, user site-packages or current directory on `sys.path`; no file is written).
pub fn python_worker_spec(python: &std::path::Path) -> WorkerSpec {
    WorkerSpec {
        name: "python-lfx".into(),
        program: python.to_string_lossy().into_owned(),
        args: vec!["-I".into(), "-c".into(), LFX_WORKER_SOURCE.into()],
        hello_timeout: HELLO_TIMEOUT,
    }
}

/// Start the configured workers, register external workers' components in `registry` and install the
/// Python fallback. Does nothing when no worker is configured.
pub async fn install(cfg: &ServerConfig, registry: &mut ComponentRegistry) -> Result<Workers, ServerError> {
    let ws = &cfg.workers;
    if !ws.any() {
        return Ok(Workers::default());
    }
    if ws.python_components && cfg.auto_login() && !cfg.is_loopback() {
        return Err(ServerError::Config(
            "Python custom components cannot be enabled while auto-login is on for a network bind (every caller would run code as the superuser); turn auto-login off or bind to loopback".into(),
        ));
    }
    let size = ws.effective_pool_size();
    let timeout = Duration::from_secs(ws.build_timeout_secs.max(1));
    let mut inner = Inner::default();
    for (i, argv) in ws.commands.iter().enumerate() {
        let Some((program, args)) = argv.split_first() else { continue };
        let name = std::path::Path::new(program).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| program.clone());
        let spec = WorkerSpec { name: format!("{name}#{}", i + 1), program: program.clone(), args: args.to_vec(), hello_timeout: HELLO_TIMEOUT };
        let pool = WorkerPool::new(spec, size);
        let fail = |e: WorkerError| ServerError::Config(format!("component worker '{}' failed to start: {e}", argv.join(" ")));
        pool.warm_up().await.map_err(fail)?;
        let listed = pool.call("list", serde_json::Map::new(), EDIT_TIMEOUT).await.map_err(fail)?;
        let comps = listed.get("components").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut n = 0;
        for c in comps {
            let Some(ty) = c.get("type").and_then(Value::as_str).filter(|t| !t.is_empty()) else {
                tracing::warn!(worker = %pool.name(), "a listed component has no type; skipped");
                continue;
            };
            let node = c.get("frontend_node").cloned().unwrap_or(Value::Null);
            let category = c.get("category").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("workers");
            let mut template = template_from_node(ty, &node, category);
            if let Some(d) = c.get("display_name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                template.display_name = d.to_owned();
            }
            if let Some(d) = c.get("description").and_then(Value::as_str) {
                template.description = d.to_owned();
            }
            if registry.canonical_name(ty).is_some() {
                tracing::warn!(worker = %pool.name(), "worker component '{ty}' replaces the registered component of the same name");
            }
            registry.register(WorkerComponent::new(pool.clone(), template, Target::Type(ty.to_owned()), timeout, false));
            n += 1;
        }
        tracing::info!(worker = %pool.name(), "component worker registered {n} components (pool of {size})");
        inner.external.push(pool);
    }
    if ws.python_components {
        let spec = match ws.python_worker.split_first() {
            Some((program, args)) => WorkerSpec { name: "python-custom".into(), program: program.clone(), args: args.to_vec(), hello_timeout: HELLO_TIMEOUT },
            None => python_worker_spec(&ws.python),
        };
        let shown = spec.program.clone();
        let pool = WorkerPool::new(spec, size);
        pool.warm_up().await.map_err(|e| ServerError::Config(format!("Python component worker ({shown}) failed to start: {e}{}", tail(&e))))?;
        let version = pool.hello_info().and_then(|h| h.get("version").and_then(Value::as_str).map(str::to_owned)).unwrap_or_else(|| "unknown".into());
        tracing::warn!("Python custom components are ENABLED (lfx {version}, pool of {size}): signed-in users can run arbitrary Python as this server's OS user");
        registry.set_fallback(Arc::new(PythonFallback::new(pool.clone(), timeout)));
        inner.python = Some(pool);
    }
    Ok(Workers(Arc::new(inner)))
}

fn tail(e: &WorkerError) -> String {
    let t = e.traceback().trim();
    if t.is_empty() {
        String::new()
    } else {
        format!("\n{t}")
    }
}

/// Refuse running a flow the caller does not own with a replacement graph from the request body while
/// Python components are on: the graph would run as the flow's owner with code the caller supplied.
pub fn guard_replacement_graph(st: &crate::AppState, caller: &str, owner: &str, has_body_graph: bool) -> ApiResult<()> {
    // Always refused: the run executes as the flow's owner (their stored variables and credentials),
    // so a caller-supplied graph on someone else's flow could read the owner's secrets. With Python
    // components on it would also run arbitrary code as the owner.
    let _ = st;
    if has_body_graph && caller != owner {
        return Err(ApiError::new(axum::http::StatusCode::FORBIDDEN, "running another user's flow with replacement graph data is not allowed"));
    }
    Ok(())
}
