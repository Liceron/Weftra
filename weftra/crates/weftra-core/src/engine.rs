//! The execution engine: dynamic dataflow scheduling on tokio, input resolution from edges,
//! conditional branching, loops (sub-run per item), frozen cache, build events and the `/run`
//! result shape.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::FutureExt;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::component::{BranchAction, BuildEffects, Component, ComponentContext, LoopRunner, NoVariables, SharedContext, VariableResolver};
use crate::error::{ComponentError, FlowError, Result};
use crate::events::{BuildEvent, EventSink, NullSink, OutputValue, ResultDataResponse, VertexBuildResponse};
use crate::graph::{BuildReport, Graph, VId, VertexKind};
use crate::hitl::{Checkpoint, CheckpointMode, PauseRequest, ResumeOutput, RunOutcome, StoredBranch, StoredValue, StoredVertex, CHECKPOINT_VERSION, MAX_PAUSES};
use crate::prepared::{PrepareSettings, PreparedCache, PreparedGraph};
use crate::registry::ComponentRegistry;
use crate::runstate::{RunState, VertexResult};
use crate::sort::{self, SortResult};
use crate::tweaks::{TweakReport, Tweaks};
use crate::util;
use crate::value::{Coercion, FlowValue, LfMessage, Secret};
use crate::wire::{FlowData, TemplateField};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Cache of vertex results (frozen vertices).
pub trait ResultCache: Send + Sync {
    /// Look up a result.
    fn get(&self, key: &str) -> Option<Arc<VertexResult>>;
    /// Store a result.
    fn set(&self, key: &str, value: Arc<VertexResult>);
}

/// In-memory [`ResultCache`].
#[derive(Debug, Default)]
pub struct InMemoryResultCache {
    map: Mutex<HashMap<String, Arc<VertexResult>>>,
}

impl InMemoryResultCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }
    /// Number of entries.
    pub fn len(&self) -> usize {
        lock(&self.map).len()
    }
    /// True when empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl ResultCache for InMemoryResultCache {
    fn get(&self, key: &str) -> Option<Arc<VertexResult>> {
        lock(&self.map).get(key).cloned()
    }
    fn set(&self, key: &str, value: Arc<VertexResult>) {
        lock(&self.map).insert(key.to_owned(), value);
    }
}

/// How failures are handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// `/run`: the first failing vertex aborts the run (`error` + `end` events, `Err` result).
    FailFast,
    /// Editor build: a failing vertex ends its own branch (`end_vertex.valid = false`), siblings continue.
    Continue,
}

/// Everything a run needs besides the graph.
#[derive(Clone)]
pub struct RunConfig {
    /// Flow id.
    pub flow_id: String,
    /// Chat session id (defaults to the flow id).
    pub session_id: String,
    /// Run id.
    pub run_id: String,
    /// Event sink.
    pub events: Arc<dyn EventSink>,
    /// Global variable resolver for `load_from_db` fields.
    pub variables: Arc<dyn VariableResolver>,
    /// Request-scoped variable overrides (checked before the resolver).
    pub request_variables: Arc<HashMap<String, String>>,
    /// Frozen-vertex result cache.
    pub cache: Arc<dyn ResultCache>,
    /// Cancellation.
    pub cancel: CancellationToken,
    /// Per-output timeout.
    pub component_timeout: Option<Duration>,
    /// Safety cap on how often a vertex may be scheduled in one run (runaway cycles).
    pub max_vertex_runs: usize,
    /// Failure handling.
    pub mode: RunMode,
    /// Graph-wide context shared by components.
    pub shared: Arc<SharedContext>,
    /// Per-vertex input overrides (`input_value`, `session_id`), winning over template values and edges.
    pub overrides: HashMap<VId, IndexMap<String, FlowValue>>,
    /// Scope prefix of cache keys (user / end-user).
    pub cache_scope: String,
    /// User the run belongs to (`ComponentContext::user_id`).
    pub user_id: Option<String>,
    /// Files attached to the run (`ComponentContext::files`).
    pub files: Arc<Vec<String>>,
    /// Per-run model override (`ComponentContext::model_override`).
    pub model_override: Option<String>,
    /// Human decisions by request id (`ComponentContext::decision`).
    pub decisions: Arc<HashMap<String, Value>>,
    /// Results restored from a checkpoint (resume): these vertices are not rebuilt and emit no events.
    pub(crate) restored: Arc<HashMap<VId, StoredVertex>>,
    /// Set when a sub-run hit an unsupported construct (human input inside a loop body).
    pub(crate) unsupported: Arc<Mutex<Option<String>>>,
    /// Pauses taken by this run before the current resume.
    pub(crate) pause_base: u32,
}

impl RunConfig {
    /// A config with defaults.
    pub fn new(flow_id: &str) -> Self {
        Self {
            flow_id: flow_id.into(),
            session_id: flow_id.into(),
            run_id: util::new_id(),
            events: Arc::new(NullSink),
            variables: Arc::new(NoVariables),
            request_variables: Arc::new(HashMap::new()),
            cache: Arc::new(InMemoryResultCache::new()),
            cancel: CancellationToken::new(),
            component_timeout: None,
            max_vertex_runs: 1000,
            mode: RunMode::FailFast,
            shared: Arc::new(SharedContext::default()),
            overrides: HashMap::new(),
            cache_scope: "unscoped".into(),
            user_id: None,
            files: Arc::new(Vec::new()),
            model_override: None,
            decisions: Arc::new(HashMap::new()),
            restored: Arc::new(HashMap::new()),
            unsupported: Arc::new(Mutex::new(None)),
            pause_base: 0,
        }
    }
}

/// A loop item injected into the edges fed by a loop output (stack for nested loops).
#[derive(Debug, Clone)]
pub struct ItemOverride {
    /// The loop vertex.
    pub loop_vertex: VId,
    /// The current item.
    pub value: FlowValue,
}

#[derive(Debug, Default)]
struct BuildOutcome {
    result: VertexResult,
    branch: Vec<BranchAction>,
    error: Option<ComponentError>,
    params: String,
    /// Restored from a checkpoint: no events.
    restored: bool,
}

/// Summary of one execution pass.
#[derive(Debug, Default)]
pub struct ExecOutcome {
    /// Failed vertices (only in [`RunMode::Continue`]; fail-fast returns `Err`).
    pub failures: Vec<(VId, ComponentError)>,
    /// Sum of the vertex build durations in seconds.
    pub build_duration: f64,
    /// The first human-input pause of the pass (the vertex and its request).
    pub paused: Option<(VId, PauseRequest)>,
    /// Completed vertices with their branch requests, in completion order.
    pub completed: Vec<(VId, Vec<BranchAction>)>,
}

/// Component types whose vertices are state vertices (Langflow `StateVertex`).
pub const STATE_TYPES: &[&str] = &["Listen", "Notify", "SharedState"];

/// Re-arm the state vertices whose `context_key` contains `name` (Langflow `activate_state_vertices`):
/// each one and its successors become runnable again, waiting only on predecessors inside that set.
/// Returns the state vertices to schedule now; those still running go to `busy` (re-run when done).
fn activate_state(g: &Graph, st: &mut RunState, caller: VId, name: &str, busy: &mut BTreeSet<VId>) -> Vec<VId> {
    let mut out = Vec::new();
    for u in 0..g.vertices.len() {
        let vx = &g.vertices[u];
        if u == caller || !vx.is_state || vx.display_name == g.vertices[caller].display_name {
            continue;
        }
        let key = vx.node.frontend().field("context_key").and_then(|f| f.value.get()).and_then(Value::as_str).unwrap_or("").to_owned();
        if key.is_empty() || !key.contains(name) {
            continue;
        }
        let mut set = g.descendants(u, None);
        set.insert(u);
        for &x in &set {
            st.inactive.remove(&x);
            st.to_run.insert(x);
            st.run_predecessors[x] = g.predecessors_set(x).into_iter().filter(|p| set.contains(p) && *p != x).collect();
        }
        if st.being_run.contains(&u) {
            busy.insert(u);
        } else if !out.contains(&u) {
            out.push(u);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Input resolution
// ---------------------------------------------------------------------------------------------

struct Resolved {
    inputs: IndexMap<String, FlowValue>,
    /// `(field, variable name, secret)` still to resolve.
    pending_vars: Vec<(String, String, bool)>,
}

fn literal_value(field: &TemplateField) -> Option<FlowValue> {
    if field.type_name() == "file" {
        if let Some(Value::String(p)) = field.file_path.get() {
            if !p.is_empty() {
                return Some(FlowValue::Text(p.clone()));
            }
        }
    }
    let v = field.value.get()?;
    Some(match v {
        Value::Null => return None,
        Value::String(s) => FlowValue::Text(s.clone()),
        Value::Bool(b) => FlowValue::Bool(*b),
        Value::Number(n) => FlowValue::Number(n.clone()),
        Value::Array(a) if field.is_list_field() => FlowValue::List(
            a.iter()
                .map(|x| match x {
                    Value::String(s) => FlowValue::Text(s.clone()),
                    other => FlowValue::Json(other.clone()),
                })
                .collect(),
        ),
        other => FlowValue::Json(other.clone()),
    })
}

fn coerce(name: &str, c: Coercion, v: FlowValue) -> std::result::Result<Option<FlowValue>, ComponentError> {
    if matches!(&v, FlowValue::Text(s) if s.is_empty()) && !matches!(c, Coercion::Text | Coercion::Passthrough | Coercion::MessageLike) {
        return Ok(None);
    }
    let r = match v {
        FlowValue::List(items) => {
            let mut out = Vec::new();
            for i in items {
                if let Some(x) = coerce(name, c, i)? {
                    out.push(x);
                }
            }
            return Ok(Some(FlowValue::List(out)));
        }
        other => c.apply(other),
    };
    r.map(Some).map_err(|e| ComponentError::InvalidInput { name: name.to_owned(), reason: e.to_string() })
}

fn resolve_inputs(g: &Graph, st: &RunState, v: VId, cfg: &RunConfig, items: &[Arc<ItemOverride>]) -> std::result::Result<Resolved, ComponentError> {
    let vertex = &g.vertices[v];
    let mut inputs: IndexMap<String, FlowValue> = IndexMap::new();
    let mut pending_vars = Vec::new();
    for (fname, field) in vertex.node.frontend().fields() {
        if fname == "code" {
            continue;
        }
        let coercion = Coercion::for_field(field);
        let edges: Vec<usize> = g.incoming[v].iter().copied().filter(|&e| g.edges[e].target_param == *fname && !g.edges[e].is_loop_feedback).collect();
        if !edges.is_empty() {
            let mut values: Vec<FlowValue> = Vec::new();
            for ei in edges {
                let e = &g.edges[ei];
                // loop item injection
                if let Some(it) = items.iter().rev().find(|it| it.loop_vertex == e.source && g.vertices[e.source].output(&e.source_output).is_some_and(|o| o.allows_loop)) {
                    values.push(it.value.clone());
                    continue;
                }
                let p = e.source;
                match st.results[p].as_ref().filter(|_| st.built[p]) {
                    Some(r) if !r.inactive => match r.outputs.get(&e.source_output) {
                        Some(val) => values.push(val.clone()),
                        None => {
                            // output was not computed (no consumer at the time) or is absent
                            return Err(ComponentError::build(format!(
                                "input '{fname}' of '{}' reads output '{}' of '{}', which produced no value",
                                vertex.id, e.source_output, g.vertices[p].id
                            )));
                        }
                    },
                    Some(_) => {}
                    None if st.cond_excluded.contains(&p) || st.inactive.contains(&p) || e.is_cycle => {}
                    None => {
                        return Err(ComponentError::build(format!(
                            "input '{fname}' of '{}' is fed by '{}' which has not been built",
                            vertex.id, g.vertices[p].id
                        )));
                    }
                }
            }
            if field.is_list_field() {
                // flatten one level; a list of tool lists becomes one tool list
                if !values.is_empty() && values.iter().all(|x| matches!(x, FlowValue::Tools(_))) {
                    let merged: Vec<_> = values
                        .into_iter()
                        .flat_map(|x| match x {
                            FlowValue::Tools(t) => t,
                            _ => vec![],
                        })
                        .collect();
                    inputs.insert(fname.clone(), FlowValue::Tools(merged));
                } else {
                    let flat: Vec<FlowValue> = values
                        .into_iter()
                        .flat_map(|x| match x {
                            FlowValue::List(l) => l,
                            other => vec![other],
                        })
                        .collect();
                    let coerced = coerce(fname, coercion, FlowValue::List(flat))?.unwrap_or(FlowValue::List(vec![]));
                    inputs.insert(fname.clone(), coerced);
                }
                continue;
            }
            if let Some(last) = values.pop() {
                if let Some(c) = coerce(fname, coercion, last)? {
                    inputs.insert(fname.clone(), c);
                }
                continue;
            }
            // every producer was excluded / not built: fall back to the template default
        }
        // literal
        let Some(lit) = literal_value(field) else {
            if field.is_list_field() {
                inputs.insert(fname.clone(), FlowValue::List(vec![]));
            }
            continue;
        };
        if let FlowValue::Text(s) = &lit {
            if !s.is_empty() && field.is_load_from_db() {
                pending_vars.push((fname.clone(), s.clone(), field.is_secret()));
                continue;
            }
            if !s.is_empty() && field.is_secret() {
                inputs.insert(fname.clone(), FlowValue::Secret(Secret::new(s.clone())));
                continue;
            }
        }
        if let Some(c) = coerce(fname, coercion, lit)? {
            inputs.insert(fname.clone(), c);
        }
    }
    if let Some(ov) = cfg.overrides.get(&v) {
        for (k, val) in ov {
            inputs.insert(k.clone(), val.clone());
        }
    }
    Ok(Resolved { inputs, pending_vars })
}

fn redacted_params(g: &Graph, v: VId, inputs: &IndexMap<String, FlowValue>) -> String {
    let fe = g.vertices[v].node.frontend();
    let mut m = Map::new();
    for (k, val) in inputs {
        let secret = fe.field(k).is_some_and(TemplateField::is_secret);
        let j = if secret { Value::String(crate::value::REDACTED.into()) } else { val.to_json() };
        m.insert(k.clone(), j);
    }
    let s = Value::Object(m).to_string();
    if s.chars().count() > 4000 { s.chars().take(4000).collect::<String>() + "..." } else { s }
}

// ---------------------------------------------------------------------------------------------
// Building one vertex
// ---------------------------------------------------------------------------------------------

struct Shared {
    graph: Arc<Graph>,
    cfg: Arc<RunConfig>,
    state: Arc<Mutex<RunState>>,
    items: Vec<Arc<ItemOverride>>,
}

fn timestamp() -> String {
    util::now_iso()
}

async fn run_one_output(
    component: &Arc<dyn Component>,
    impl_name: &str,
    ctx: &ComponentContext,
    timeout: Option<Duration>,
) -> std::result::Result<FlowValue, ComponentError> {
    let fut = component.run_output(impl_name, ctx);
    let guarded = AssertUnwindSafe(fut).catch_unwind();
    let waited = async {
        match timeout {
            Some(t) => match tokio::time::timeout(t, guarded).await {
                Ok(r) => r,
                Err(_) => Ok(Err(ComponentError::build(format!("output '{}' timed out after {:?}", ctx.current_output(), t)))),
            },
            None => guarded.await,
        }
    };
    let res = tokio::select! {
        r = waited => r,
        () = ctx.cancelled() => return Err(ComponentError::Cancelled),
    };
    match res {
        Ok(r) => r,
        Err(_) => Err(ComponentError::build("component panicked")),
    }
}

async fn build_inner(sh: &Shared, v: VId, out: &mut BuildOutcome) -> std::result::Result<(), ComponentError> {
    let g = &sh.graph;
    let cfg = &sh.cfg;
    let vertex = &g.vertices[v];
    let started = Instant::now();

    // frozen cache (loop vertices always rebuild)
    let key = format!("{}:flow:{}:{}", cfg.cache_scope, cfg.flow_id, vertex.id);
    if vertex.frozen && !vertex.is_loop {
        if let Some(hit) = cfg.cache.get(&key) {
            let mut r = (*hit).clone();
            r.used_frozen = true;
            out.result = r;
            return Ok(());
        }
    }

    let (resolved, prev_outputs) = {
        let st = lock(&sh.state);
        let r = resolve_inputs(g, &st, v, cfg, &sh.items)?;
        let prev = st.results[v].as_ref().map(|r| r.outputs.clone()).unwrap_or_default();
        (r, prev)
    };
    let Resolved { mut inputs, pending_vars } = resolved;
    let request_ctx = ComponentContext {
        vertex_id: vertex.id.clone(),
        component_type: vertex.component_type.clone(),
        display_name: vertex.display_name.clone(),
        flow_id: cfg.flow_id.clone(),
        session_id: cfg.session_id.clone(),
        run_id: cfg.run_id.clone(),
        inputs: Arc::new(IndexMap::new()),
        events: cfg.events.clone(),
        cancel: cfg.cancel.clone(),
        variables: cfg.variables.clone(),
        request_variables: cfg.request_variables.clone(),
        shared: cfg.shared.clone(),
        effects: Arc::new(Mutex::new(BuildEffects::default())),
        loop_runner: None,
        current_output: String::new(),
        noop_messages: false,
        user_id: cfg.user_id.clone(),
        decisions: cfg.decisions.clone(),
        files: cfg.files.clone(),
        model_override: cfg.model_override.clone(),
        connected_outputs: Some(Arc::new(g.edge_source_names(v).into_iter().map(str::to_owned).collect())),
    };
    for (field, var, secret) in pending_vars {
        match request_ctx.get_variable(&var).await {
            Some(val) => {
                inputs.insert(field, if secret { FlowValue::Secret(Secret::new(val)) } else { FlowValue::Text(val) });
            }
            // never print the value; the *name* of the variable is safe to report
            None => return Err(ComponentError::build(format!("variable '{var}' (field '{field}') was not found"))),
        }
    }
    if cfg.events.is_active() {
        // only `end_vertex` events carry the params
        out.params = redacted_params(g, v, &inputs);
    }

    let component = match &vertex.kind {
        VertexKind::Native { component, .. } => component.clone(),
        VertexKind::Placeholder => {
            let module = vertex.node.frontend().metadata_str("module").map(|m| format!(" (module {m})")).unwrap_or_default();
            return Err(ComponentError::Unavailable { component: vertex.component_type.clone(), module_hint: module });
        }
    };
    let loop_runner: Option<Arc<dyn LoopRunner>> = if vertex.is_loop {
        Some(Arc::new(EngineLoopRunner { graph: g.clone(), cfg: cfg.clone(), outer: sh.state.clone(), vertex: v, items: sh.items.clone() }))
    } else {
        None
    };
    let mut ctx = request_ctx;
    ctx.inputs = Arc::new(inputs);
    ctx.loop_runner = loop_runner;

    let edge_names = g.edge_source_names(v);
    let process_all = g.outgoing[v].is_empty();
    let mut result = VertexResult::default();
    for o in &vertex.outputs {
        if o.allows_loop {
            continue;
        }
        if !process_all && !edge_names.contains(o.name.as_str()) {
            continue;
        }
        if o.cache {
            if let Some(prev) = prev_outputs.get(&o.name) {
                result.outputs.insert(o.name.clone(), prev.clone());
                continue;
            }
        }
        ctx.check_cancelled()?;
        let octx = ctx.for_output(&o.name);
        let value = if o.is_tool_output {
            FlowValue::Tools(crate::tools::component_toolkit(component.clone(), &vertex.node, &ctx))
        } else {
            run_one_output(&component, &o.impl_name, &octx, cfg.component_timeout).await?
        };
        result.artifacts.insert(o.name.clone(), value.artifact());
        result.outputs.insert(o.name.clone(), value);
    }
    {
        let mut e = lock(&ctx.effects);
        out.branch = std::mem::take(&mut e.branch);
        result.logs = std::mem::take(&mut e.logs);
        result.status = e.status.take();
        result.messages = std::mem::take(&mut e.messages);
    }
    result.duration = started.elapsed().as_secs_f64();
    if vertex.frozen && !vertex.is_loop {
        cfg.cache.set(&key, Arc::new(result.clone()));
    }
    out.result = result;
    Ok(())
}

fn restored_outcome(stored: &StoredVertex) -> BuildOutcome {
    let mut r = VertexResult { status: stored.status.clone(), logs: stored.logs.clone(), messages: stored.messages.clone(), inactive: stored.inactive, ..VertexResult::default() };
    for (k, val) in &stored.outputs {
        let v = val.clone().into_value();
        r.artifacts.insert(k.clone(), v.artifact());
        r.outputs.insert(k.clone(), v);
    }
    BuildOutcome { result: r, branch: stored.branch.iter().map(StoredBranch::to_action).collect(), error: None, params: String::new(), restored: true }
}

async fn build_vertex(sh: Arc<Shared>, v: VId) -> BuildOutcome {
    if let Some(stored) = sh.cfg.restored.get(&v) {
        return restored_outcome(stored);
    }
    let vertex_id = sh.graph.vertices[v].id.clone();
    sh.cfg.events.send(BuildEvent::BuildStart { id: Some(vertex_id) });
    let started = Instant::now();
    let mut out = BuildOutcome::default();
    if lock(&sh.state).inactive.contains(&v) {
        out.result.inactive = true;
        return out;
    }
    let res = AssertUnwindSafe(build_inner(&sh, v, &mut out)).catch_unwind().await;
    match res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => out.error = Some(e),
        Err(_) => out.error = Some(ComponentError::build("component panicked")),
    }
    if out.result.duration == 0.0 {
        out.result.duration = started.elapsed().as_secs_f64();
    }
    out
}

fn vertex_response(g: &Graph, v: VId, r: &VertexResult, error: Option<&ComponentError>, params: &str, inactivated: Vec<String>, next: Vec<String>) -> VertexBuildResponse {
    let vertex = &g.vertices[v];
    let mut data = ResultDataResponse { used_frozen_result: r.used_frozen, ..ResultDataResponse::default() };
    data.timedelta = Some(r.duration);
    data.duration = Some(util::format_duration(r.duration));
    data.message = r.status.clone().unwrap_or_else(|| json!({}));
    match error {
        None => {
            for (name, val) in &r.outputs {
                let j = val.to_json();
                data.results.insert(name.clone(), j.clone());
                data.outputs.insert(name.clone(), OutputValue { message: j, kind: val.artifact_type().to_owned() });
            }
            for (k, a) in &r.artifacts {
                data.artifacts.insert(k.clone(), a.clone());
            }
            data.logs = r.logs.clone();
        }
        Some(e) => {
            let label = vertex.outputs.first().map(|o| o.name.clone()).unwrap_or_else(|| "output".into());
            data.outputs.insert(label, OutputValue { message: json!({"errorMessage": e.to_string(), "stackTrace": ""}), kind: "error".into() });
        }
    }
    VertexBuildResponse {
        id: vertex.id.clone(),
        valid: error.is_none(),
        params: match error {
            Some(e) => e.to_string(),
            None => params.to_owned(),
        },
        inactivated_vertices: inactivated,
        top_level_vertices: next.clone(),
        next_vertices_ids: next,
        timestamp: timestamp(),
        data,
    }
}

/// `end_vertex.output_meta` (Langflow `_output_meta_for_vertex`): `{component_id, display_name,
/// vertex_type, is_output, is_terminal, output_types}` plus `outputs` (`{name: {display_name, types}}`).
/// `is_terminal` = no outgoing edges.
fn output_meta(g: &Graph, v: VId) -> Value {
    let vertex = &g.vertices[v];
    let mut outs = Map::new();
    for o in &vertex.outputs {
        outs.insert(o.name.clone(), json!({"display_name": o.spec.display_name.as_str().unwrap_or(&o.name), "types": o.spec.types_slice()}));
    }
    let output_types: Vec<String> = vertex.outputs.first().map(|o| o.spec.types_slice().to_vec()).unwrap_or_default();
    json!({
        "component_id": vertex.id,
        "display_name": if vertex.display_name.is_empty() { &vertex.component_type } else { &vertex.display_name },
        "vertex_type": vertex.component_type,
        "is_output": vertex.is_output,
        "is_terminal": g.outgoing[v].is_empty(),
        "output_types": output_types,
        "outputs": outs,
    })
}

// ---------------------------------------------------------------------------------------------
// The scheduler
// ---------------------------------------------------------------------------------------------

pub(crate) async fn execute(
    graph: Arc<Graph>,
    cfg: Arc<RunConfig>,
    state: Arc<Mutex<RunState>>,
    first: Vec<VId>,
    items: Vec<Arc<ItemOverride>>,
) -> Result<ExecOutcome> {
    let sh = Arc::new(Shared { graph: graph.clone(), cfg: cfg.clone(), state: state.clone(), items });
    let mut set: JoinSet<(VId, BuildOutcome)> = JoinSet::new();
    let spawn = |set: &mut JoinSet<(VId, BuildOutcome)>, v: VId| {
        let sh = sh.clone();
        set.spawn(async move { (v, build_vertex(sh, v).await) });
    };
    for v in first {
        let skip = {
            let st = lock(&state);
            st.cond_excluded.contains(&v) || st.inactive.contains(&v)
        };
        if skip {
            lock(&state).being_run.remove(&v);
        } else {
            spawn(&mut set, v);
        }
    }
    let mut outcome = ExecOutcome::default();
    // state vertices activated while they were running: rebuilt once they finish
    let mut rearm: BTreeSet<VId> = BTreeSet::new();
    loop {
        let joined = tokio::select! {
            j = set.join_next() => j,
            () = cfg.cancel.cancelled() => {
                set.abort_all();
                cfg.events.send(BuildEvent::Cancelled { reason: "run cancelled".into() });
                return Err(FlowError::Cancelled);
            }
        };
        let Some(joined) = joined else { break };
        let (v, built) = joined.map_err(|e| FlowError::Internal(format!("vertex task failed: {e}")))?;
        outcome.build_duration += built.result.duration;
        let BuildOutcome { result, branch, error, params, restored } = built;
        let result = Arc::new(result);
        if matches!(error, Some(ComponentError::Cancelled)) || cfg.cancel.is_cancelled() {
            set.abort_all();
            cfg.events.send(BuildEvent::Cancelled { reason: "run cancelled".into() });
            return Err(FlowError::Cancelled);
        }
        // human input: stop scheduling, let in-flight siblings finish (spec 10, 3.3)
        if let Some(ComponentError::Paused(req)) = &error {
            if !sh.items.is_empty() {
                set.abort_all();
                let msg = "human input inside a loop body".to_owned();
                *lock(&cfg.unsupported) = Some(msg.clone());
                return Err(FlowError::Unsupported(msg));
            }
            if cfg.pause_base + 1 > MAX_PAUSES {
                set.abort_all();
                return Err(FlowError::Unsupported(format!("more than {MAX_PAUSES} human-input pauses in one run")));
            }
            lock(&state).being_run.remove(&v);
            if outcome.paused.is_none() {
                cfg.events.send(BuildEvent::HumanInputRequired(req.to_json()));
                outcome.paused = Some((v, (**req).clone()));
            }
            continue;
        }
        let mut next: Vec<VId> = Vec::new();
        let mut inactivated: Vec<VId> = Vec::new();
        {
            let mut st = lock(&state);
            match &error {
                None => {
                    st.set_result(v, result.clone());
                    st.apply_branch_actions(v, &branch);
                    next = st.complete(v);
                    if rearm.remove(&v) && !next.contains(&v) {
                        st.being_run.insert(v);
                        st.run_counts[v] += 1;
                        next.push(v);
                    }
                    for a in &branch {
                        if let BranchAction::ActivateState(name) = a {
                            for u in activate_state(&graph, &mut st, v, name, &mut rearm) {
                                if !next.contains(&u) {
                                    st.being_run.insert(u);
                                    st.run_counts[u] += 1;
                                    next.push(u);
                                }
                            }
                        }
                    }
                    inactivated = st.inactivated_vertices();
                    outcome.completed.push((v, branch.clone()));
                }
                Some(_) => {
                    st.ran_at_least_once.insert(v);
                    st.being_run.remove(&v);
                }
            }
            if let Some(&over) = next.iter().find(|&&n| st.run_counts[n] > cfg.max_vertex_runs) {
                drop(st);
                set.abort_all();
                return Err(FlowError::IterationLimit(graph.vertices[over].id.clone()));
            }
        }
        if !restored && cfg.events.is_active() {
            let ids = |vs: &[VId]| vs.iter().map(|&x| graph.vertices[x].id.clone()).collect::<Vec<_>>();
            let resp = vertex_response(&graph, v, &result, error.as_ref(), &params, ids(&inactivated), ids(&next));
            cfg.events.send(BuildEvent::EndVertex { build_data: Box::new(resp), output_meta: output_meta(&graph, v) });
        }
        if error.is_none() {
            lock(&state).reset_inactivated(v);
        }
        if outcome.paused.is_some() {
            // paused: completed siblings are recorded, nothing new is scheduled
            if let Some(e) = error {
                if cfg.mode == RunMode::FailFast {
                    set.abort_all();
                    return Err(FlowError::Vertex { vertex_id: graph.vertices[v].id.clone(), error: e });
                }
                outcome.failures.push((v, e));
            }
            let mut st = lock(&state);
            for n in next {
                st.being_run.remove(&n);
            }
            continue;
        }
        match error {
            Some(e) => match cfg.mode {
                RunMode::FailFast => {
                    set.abort_all();
                    let msg = e.to_string();
                    cfg.events.send(BuildEvent::Error(json!({"text": msg, "category": "error", "component_id": graph.vertices[v].id, "content_blocks": []})));
                    return Err(FlowError::Vertex { vertex_id: graph.vertices[v].id.clone(), error: e });
                }
                RunMode::Continue => outcome.failures.push((v, e)),
            },
            None => {
                for n in next {
                    spawn(&mut set, n);
                }
            }
        }
    }
    Ok(outcome)
}

/// Runs a loop vertex's body once per item in an isolated sub-run.
struct EngineLoopRunner {
    graph: Arc<Graph>,
    cfg: Arc<RunConfig>,
    outer: Arc<Mutex<RunState>>,
    vertex: VId,
    items: Vec<Arc<ItemOverride>>,
}

#[async_trait]
impl LoopRunner for EngineLoopRunner {
    async fn run_body(&self, items: Vec<FlowValue>) -> std::result::Result<Vec<FlowValue>, ComponentError> {
        let g = &self.graph;
        let Some(body) = g.loops.get(&self.vertex) else { return Ok(vec![]) };
        if body.vertices.is_empty() {
            return Ok(vec![]);
        }
        let end_edge = body.end_edge.map(|e| &g.edges[e]);
        let mut aggregated = Vec::with_capacity(items.len());
        let mut last_state: Option<Arc<Mutex<RunState>>> = None;
        for item in items {
            if self.cfg.cancel.is_cancelled() {
                return Err(ComponentError::Cancelled);
            }
            let mut sub = RunState::new(g.clone(), body.vertices.clone());
            {
                let outer = lock(&self.outer);
                for v in 0..g.vertices.len() {
                    if !body.vertices.contains(&v) {
                        sub.built[v] = outer.built[v];
                        sub.results[v] = outer.results[v].clone();
                    }
                }
            }
            let first: Vec<VId> = body.vertices.iter().copied().filter(|&v| sub.is_runnable(v)).collect();
            sub.seed(&first);
            let state = Arc::new(Mutex::new(sub));
            let mut stack = self.items.clone();
            stack.push(Arc::new(ItemOverride { loop_vertex: self.vertex, value: item }));
            let mut sub_cfg = (*self.cfg).clone();
            sub_cfg.mode = RunMode::FailFast;
            let res = execute(g.clone(), Arc::new(sub_cfg), state.clone(), first, stack).await;
            if let Err(e) = res {
                return Err(match e {
                    FlowError::Cancelled => ComponentError::Cancelled,
                    other => ComponentError::build(format!("Error in loop iteration: {other}")),
                });
            }
            let st = lock(&state);
            let value = end_edge
                .and_then(|e| st.results[e.source].as_ref().and_then(|r| r.outputs.get(&e.source_output).or_else(|| r.outputs.values().next())))
                .cloned()
                .unwrap_or(FlowValue::Null);
            aggregated.push(value);
            drop(st);
            last_state = Some(state);
        }
        if let Some(ls) = last_state {
            let ls = lock(&ls);
            let mut outer = lock(&self.outer);
            for &v in &body.vertices {
                if let Some(r) = &ls.results[v] {
                    outer.set_result(v, r.clone());
                }
            }
        }
        Ok(aggregated)
    }
}

// ---------------------------------------------------------------------------------------------
// Public API: requests, responses, FlowEngine
// ---------------------------------------------------------------------------------------------

/// A run/build request (the `SimplifiedAPIRequest` of `/api/v1/run` plus build options).
#[derive(Clone)]
pub struct RunRequest {
    /// Flow id (defaults to a fresh uuid).
    pub flow_id: Option<String>,
    /// Text injected into the input vertices.
    pub input_value: Option<String>,
    /// `chat|text|json|any`.
    pub input_type: String,
    /// `chat|text|json|any|debug`.
    pub output_type: String,
    /// Restrict results to this output vertex.
    pub output_component: Option<String>,
    /// Restrict input injection to these vertices (ids or display names).
    pub input_components: Vec<String>,
    /// Chat session (defaults to the flow id).
    pub session_id: Option<String>,
    /// Tweaks.
    pub tweaks: Tweaks,
    /// Run from this vertex (plus its ancestors).
    pub start_component_id: Option<String>,
    /// Run up to this vertex.
    pub stop_component_id: Option<String>,
    /// Request-scoped variables.
    pub request_variables: HashMap<String, String>,
    /// Event sink.
    pub events: Arc<dyn EventSink>,
    /// Cancellation.
    pub cancel: CancellationToken,
    /// Authenticated user the run belongs to (`ComponentContext::user_id`; `None` in standalone runs).
    pub user_id: Option<String>,
    /// Run id (defaults to a fresh uuid; the server passes its job id so request ids match its jobs).
    pub run_id: Option<String>,
    /// Files attached to the chat input (v1 per-flow paths or v2 file ids), read by `ChatInput`.
    pub files: Vec<String>,
    /// Force every model / embedding component through this model-registry provider (`fake` in demos and
    /// tests), regardless of the stored provider; `api_key` becomes optional while it is set.
    pub model_override: Option<String>,
}

impl Default for RunRequest {
    fn default() -> Self {
        Self {
            flow_id: None,
            input_value: None,
            input_type: "chat".into(),
            output_type: "chat".into(),
            output_component: None,
            input_components: vec![],
            session_id: None,
            tweaks: Tweaks::new(),
            start_component_id: None,
            stop_component_id: None,
            request_variables: HashMap::new(),
            events: Arc::new(NullSink),
            cancel: CancellationToken::new(),
            user_id: None,
            run_id: None,
            files: vec![],
            model_override: None,
        }
    }
}

impl RunRequest {
    /// A request with an input text.
    pub fn with_input(text: &str) -> Self {
        Self { input_value: Some(text.to_owned()), ..Self::default() }
    }
}

/// `ChatOutputResponse` entry of `ResultData.messages`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatOutputResponse {
    /// Message text.
    pub message: String,
    /// Sender.
    pub sender: Option<String>,
    /// Sender name.
    pub sender_name: Option<String>,
    /// Session.
    pub session_id: Option<String>,
    /// Stream URL (always null here).
    pub stream_url: Option<String>,
    /// Producing component.
    pub component_id: String,
    /// Files.
    pub files: Vec<Value>,
    /// `text`.
    #[serde(rename = "type")]
    pub kind: String,
}

/// `ResultData` of `/run`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultData {
    /// Serialised outputs by name.
    pub results: Map<String, Value>,
    /// Artifacts by name.
    pub artifacts: Map<String, Value>,
    /// Displayed outputs.
    pub outputs: BTreeMap<String, OutputValue>,
    /// Logs.
    pub logs: Map<String, Value>,
    /// Chat messages produced.
    pub messages: Vec<ChatOutputResponse>,
    /// Seconds.
    pub timedelta: Option<f64>,
    /// Human readable duration.
    pub duration: Option<String>,
    /// Component display name.
    pub component_display_name: String,
    /// Component id.
    pub component_id: String,
    /// Frozen cache used.
    pub used_frozen_result: bool,
    /// Token usage.
    #[serde(default)]
    pub token_usage: Option<Value>,
}

/// One entry of `RunResponse.outputs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunOutputs {
    /// The inputs that were applied.
    pub inputs: Value,
    /// Results of the output vertices.
    pub outputs: Vec<ResultData>,
}

/// Response of `/api/v1/run`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunResponse {
    /// Session used.
    pub session_id: String,
    /// Results.
    pub outputs: Vec<RunOutputs>,
}

impl RunResponse {
    /// All chat/text produced by the output vertices, joined by newlines (flow-as-tool result).
    pub fn text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for ro in &self.outputs {
            for rd in &ro.outputs {
                if rd.messages.is_empty() {
                    for v in rd.results.values() {
                        let t = match v {
                            Value::String(s) => s.clone(),
                            Value::Object(o) => o.get("text").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| v.to_string()),
                            other => other.to_string(),
                        };
                        if !parts.contains(&t) {
                            parts.push(t);
                        }
                    }
                } else {
                    for m in &rd.messages {
                        if !parts.contains(&m.message) {
                            parts.push(m.message.clone());
                        }
                    }
                }
            }
        }
        parts.join("\n")
    }
}

/// Result of an editor build.
#[derive(Debug)]
pub struct BuildSummary {
    /// Sum of vertex build durations.
    pub build_duration: f64,
    /// Failed vertices `(id, message)`.
    pub failed: Vec<(String, String)>,
    /// Results of every built vertex, in build order of the graph.
    pub vertex_results: IndexMap<String, Arc<VertexResult>>,
    /// Vertices inactive or excluded at the end.
    pub inactivated: Vec<String>,
    /// Build findings.
    pub report: BuildReport,
    /// Tweak findings.
    pub tweaks: TweakReport,
}

/// Entry point: builds graphs from flow data and runs them.
pub struct FlowEngine {
    /// Component registry.
    pub registry: Arc<ComponentRegistry>,
    /// Global variable resolver.
    pub variables: Arc<dyn VariableResolver>,
    /// Frozen-vertex cache shared across runs.
    pub cache: Arc<dyn ResultCache>,
    /// Per-output timeout.
    pub component_timeout: Option<Duration>,
    /// Maximum schedules of a single vertex per run.
    pub max_vertex_runs: usize,
    /// Fail graph construction on invalid edges.
    pub strict_edges: bool,
    /// Reconcile imported nodes with the registry templates before building (spec 10, 3.2).
    pub reconcile: bool,
    /// Per-flow prepared state (expanded, reconciled flow data and the untweaked graph) reused across
    /// runs of the same flow. Engines over the same registry may share one cache.
    pub prepared: Arc<PreparedCache>,
}

struct Prepared {
    graph: Arc<Graph>,
    sort: SortResult,
    cfg: RunConfig,
    tweaks: TweakReport,
}

impl FlowEngine {
    /// An engine over a registry.
    pub fn new(registry: Arc<ComponentRegistry>) -> Self {
        Self {
            registry,
            variables: Arc::new(NoVariables),
            cache: Arc::new(InMemoryResultCache::new()),
            component_timeout: None,
            max_vertex_runs: 1000,
            strict_edges: true,
            reconcile: true,
            prepared: Arc::new(PreparedCache::default()),
        }
    }
    /// Use a variable resolver.
    pub fn with_variables(mut self, v: Arc<dyn VariableResolver>) -> Self {
        self.variables = v;
        self
    }
    /// Use a shared result cache.
    pub fn with_cache(mut self, c: Arc<dyn ResultCache>) -> Self {
        self.cache = c;
        self
    }
    /// Use a prepared-state cache (for example one shared with other engines over the same registry).
    pub fn with_prepared_cache(mut self, c: Arc<PreparedCache>) -> Self {
        self.prepared = c;
        self
    }

    fn prepare_graph(&self, data: &FlowData, tweaks: &Tweaks) -> Result<PreparedGraph> {
        let settings = PrepareSettings { registry: &self.registry, reconcile: self.reconcile, strict_edges: self.strict_edges };
        self.prepared.prepare(data, tweaks, &settings)
    }

    /// Expand groups, reconcile, apply tweaks and build the graph. The tweak-free part is cached per
    /// flow in [`FlowEngine::prepared`]; the graph of a run without tweaks is shared with other runs.
    pub fn build_graph(&self, data: &FlowData, tweaks: &Tweaks) -> Result<(Arc<Graph>, TweakReport)> {
        let p = self.prepare_graph(data, tweaks)?;
        Ok((p.graph, p.tweaks))
    }

    fn prepare(&self, data: &FlowData, req: &RunRequest, mode: RunMode) -> Result<Prepared> {
        let prepared = self.prepare_graph(data, &req.tweaks)?;
        let graph = prepared.graph.clone();
        let start = match &req.start_component_id {
            Some(id) => Some(graph.vertex_index(id)?),
            None => None,
        };
        let stop = match &req.stop_component_id {
            Some(id) => Some(graph.vertex_index(id)?),
            None => None,
        };
        // `/run` starts from the input component (webhook first, then chat); the editor build does not.
        let start = start.or_else(|| {
            if mode == RunMode::FailFast && stop.is_none() {
                let inputs: Vec<VId> = graph.vertices.iter().filter(|v| v.is_input).map(|v| v.index).collect();
                sort::find_start_component_id(&graph, inputs.iter())
            } else {
                None
            }
        });
        let sort = prepared.sort(stop, start)?;
        let tweak_report = prepared.tweaks;
        let flow_id = req.flow_id.clone().unwrap_or_else(util::new_id);
        let mut cfg = RunConfig::new(&flow_id);
        cfg.session_id = req.session_id.clone().unwrap_or_else(|| flow_id.clone());
        cfg.events = req.events.clone();
        cfg.variables = self.variables.clone();
        cfg.request_variables = Arc::new(req.request_variables.clone());
        cfg.cache = self.cache.clone();
        cfg.cancel = req.cancel.clone();
        cfg.component_timeout = self.component_timeout;
        cfg.max_vertex_runs = self.max_vertex_runs;
        cfg.mode = mode;
        if let Some(r) = &req.run_id {
            cfg.run_id = r.clone();
        }
        cfg.user_id = req.user_id.clone();
        cfg.files = Arc::new(req.files.clone());
        cfg.model_override = req.model_override.clone();
        // input injection (`_set_inputs`) and session injection
        for v in &graph.vertices {
            let fe = v.node.frontend();
            if v.is_input {
                if let Some(text) = &req.input_value {
                    let listed = req.input_components.is_empty() || req.input_components.iter().any(|c| *c == v.id || *c == v.display_name);
                    let type_ok = req.input_type == "any" || v.id.to_lowercase().contains(&req.input_type.to_lowercase());
                    if listed && type_ok && fe.field("input_value").is_some() {
                        cfg.overrides.entry(v.index).or_default().insert("input_value".into(), FlowValue::Text(text.clone()));
                    }
                }
            }
            if v.has_session_id {
                let blank = fe.field("session_id").is_some_and(|f| matches!(f.value.get(), None | Some(Value::Null)) || f.value.get().and_then(Value::as_str) == Some(""));
                let fed = graph.incoming[v.index].iter().any(|&e| graph.edges[e].target_param == "session_id");
                if blank && !fed {
                    cfg.overrides.entry(v.index).or_default().insert("session_id".into(), FlowValue::Text(cfg.session_id.clone()));
                }
            }
        }
        Ok(Prepared { graph, sort, cfg, tweaks: tweak_report })
    }

    async fn drive(&self, p: &Prepared) -> (Arc<Mutex<RunState>>, Result<ExecOutcome>) {
        let ids = |vs: &mut dyn Iterator<Item = &VId>| vs.map(|&v| p.graph.vertices[v].id.clone()).collect::<Vec<_>>();
        p.cfg.events.send(BuildEvent::VerticesSorted { ids: ids(&mut p.sort.first_layer().iter()), to_run: ids(&mut p.sort.to_run.iter()) });
        p.cfg.events.send(BuildEvent::BuildStart { id: None });
        for n in &p.graph.report.reconciled {
            p.cfg.events.send(BuildEvent::Warning { message: format!("{}: {}", n.node_id, n.message) });
        }
        let mut state = RunState::new(p.graph.clone(), p.sort.to_run.clone());
        state.seed(p.sort.first_layer());
        let state = Arc::new(Mutex::new(state));
        let mut res = execute(p.graph.clone(), Arc::new(p.cfg.clone()), state.clone(), p.sort.first_layer().to_vec(), vec![]).await;
        if res.is_err() {
            if let Some(msg) = lock(&p.cfg.unsupported).take() {
                res = Err(FlowError::Unsupported(msg));
            }
        }
        match &res {
            // a pause is not the end of the run: the stream ends with `human_input_required`
            Ok(o) if o.paused.is_some() => {}
            Ok(o) => p.cfg.events.send(BuildEvent::End { build_duration: Some(o.build_duration) }),
            Err(_) => p.cfg.events.send(BuildEvent::End { build_duration: None }),
        }
        (state, res)
    }

    fn run_response(p: &Prepared, st: &RunState, req: &RunRequest) -> Result<RunResponse> {
        let g = &p.graph;
        let wanted: Vec<VId> = match &req.output_component {
            Some(id) => vec![g.vertex_index(id)?],
            None => g
                .vertices
                .iter()
                .filter(|v| req.output_type == "debug" || (v.is_output && (req.output_type == "any" || v.id.to_lowercase().contains(&req.output_type.to_lowercase()))))
                .map(|v| v.index)
                .collect(),
        };
        let mut outputs = Vec::new();
        for v in wanted {
            let Some(r) = st.results[v].as_ref().filter(|_| st.built[v]) else { continue };
            if r.inactive {
                continue;
            }
            outputs.push(result_data(g, v, r, &p.cfg.session_id));
        }
        let inputs = json!({"input_value": req.input_value.clone().unwrap_or_default()});
        Ok(RunResponse { session_id: p.cfg.session_id.clone(), outputs: vec![RunOutputs { inputs, outputs }] })
    }

    fn build_summary(p: Prepared, st: &RunState, outcome: &ExecOutcome) -> BuildSummary {
        let g = &p.graph;
        let mut vertex_results = IndexMap::new();
        for v in &g.vertices {
            if let Some(r) = st.results[v.index].as_ref().filter(|_| st.built[v.index]) {
                vertex_results.insert(v.id.clone(), r.clone());
            }
        }
        BuildSummary {
            build_duration: outcome.build_duration,
            failed: outcome.failures.iter().map(|(v, e)| (g.vertices[*v].id.clone(), e.to_string())).collect(),
            vertex_results,
            inactivated: st.inactivated_vertices().iter().map(|&v| g.vertices[v].id.clone()).collect(),
            report: g.report.clone(),
            tweaks: p.tweaks,
        }
    }

    /// The serialisable state of a paused pass.
    fn checkpoint(p: &Prepared, st: &RunState, outcome: &ExecOutcome, mode: CheckpointMode) -> Option<(Box<Checkpoint>, PauseRequest)> {
        let (pv, request) = outcome.paused.clone()?;
        let g = &p.graph;
        let mut counts: HashMap<VId, usize> = HashMap::new();
        for (v, _) in &outcome.completed {
            *counts.entry(*v).or_default() += 1;
        }
        let mut completed = Vec::new();
        let mut rerun = Vec::new();
        for (v, branch) in &outcome.completed {
            let id = g.vertices[*v].id.clone();
            let Some(r) = st.results[*v].as_ref() else { continue };
            // vertices that ran more than once (cycles, state re-runs) are rebuilt on resume
            if counts[v] > 1 || g.cycle_vertices.contains(v) {
                if !rerun.contains(&id) {
                    rerun.push(id);
                }
                continue;
            }
            let outputs: Option<IndexMap<String, StoredValue>> = r.outputs.iter().map(|(k, val)| StoredValue::from_value(val).map(|s| (k.clone(), s))).collect();
            match outputs {
                Some(outputs) => completed.push(StoredVertex {
                    id,
                    outputs,
                    branch: branch.iter().map(StoredBranch::from_action).collect(),
                    status: r.status.clone(),
                    logs: r.logs.clone(),
                    messages: r.messages.clone(),
                    inactive: r.inactive,
                }),
                None => rerun.push(id),
            }
        }
        let pending = st.to_run.iter().filter(|&&v| !st.built[v]).map(|&v| g.vertices[v].id.clone()).collect();
        let excluded = st.cond_excluded.iter().map(|&v| g.vertices[v].id.clone()).collect();
        let cp = Checkpoint {
            v: CHECKPOINT_VERSION,
            run_id: p.cfg.run_id.clone(),
            flow_id: p.cfg.flow_id.clone(),
            session_id: p.cfg.session_id.clone(),
            mode,
            completed,
            rerun,
            pending,
            excluded,
            ctx: p.cfg.shared.snapshot().into_iter().collect(),
            paused_vertex: g.vertices[pv].id.clone(),
            pause_count: p.cfg.pause_base + 1,
            request: request.clone(),
            decisions: p.cfg.decisions.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        };
        Some((Box::new(cp), request))
    }

    async fn finish_run(&self, p: Prepared, req: &RunRequest) -> Result<RunOutcome<RunResponse>> {
        let (state, res) = self.drive(&p).await;
        let outcome = res?;
        let st = lock(&state);
        if let Some((checkpoint, request)) = Self::checkpoint(&p, &st, &outcome, CheckpointMode::Run) {
            return Ok(RunOutcome::Paused { checkpoint, request });
        }
        Ok(RunOutcome::Completed(Self::run_response(&p, &st, req)?))
    }

    async fn finish_build(&self, p: Prepared) -> Result<RunOutcome<BuildSummary>> {
        let (state, res) = self.drive(&p).await;
        let outcome = res?;
        let st = lock(&state);
        if let Some((checkpoint, request)) = Self::checkpoint(&p, &st, &outcome, CheckpointMode::Build) {
            return Ok(RunOutcome::Paused { checkpoint, request });
        }
        Ok(RunOutcome::Completed(Self::build_summary(p, &st, &outcome)))
    }

    /// `/api/v1/run`: fail-fast execution returning the run response. A human-input pause is returned as
    /// [`FlowError::Paused`] (use [`FlowEngine::run_resumable`] to get a checkpoint).
    pub async fn run(&self, data: &FlowData, req: RunRequest) -> Result<RunResponse> {
        match self.run_resumable(data, req).await? {
            RunOutcome::Completed(r) => Ok(r),
            RunOutcome::Paused { request, .. } => Err(FlowError::Paused(Box::new(request))),
        }
    }

    /// Editor build: emits the full event stream to `req.events`; failing vertices end their own branch only.
    pub async fn build(&self, data: &FlowData, req: RunRequest) -> Result<BuildSummary> {
        match self.build_resumable(data, req).await? {
            RunOutcome::Completed(r) => Ok(r),
            RunOutcome::Paused { request, .. } => Err(FlowError::Paused(Box::new(request))),
        }
    }
    /// Like [`FlowEngine::run`], but a human-input pause returns [`RunOutcome::Paused`] with a checkpoint
    /// instead of [`FlowError::Paused`].
    pub async fn run_resumable(&self, data: &FlowData, req: RunRequest) -> Result<RunOutcome<RunResponse>> {
        let p = self.prepare(data, &req, RunMode::FailFast)?;
        self.finish_run(p, &req).await
    }

    /// Like [`FlowEngine::build`], but a human-input pause returns [`RunOutcome::Paused`].
    pub async fn build_resumable(&self, data: &FlowData, req: RunRequest) -> Result<RunOutcome<BuildSummary>> {
        let p = self.prepare(data, &req, RunMode::Continue)?;
        self.finish_build(p).await
    }

    /// Resume a paused run: restores the checkpoint's state over `data` (the same flow), injects
    /// `decisions` (`request_id -> {action_id, ...}`), re-runs the paused vertex and continues. `req`
    /// supplies the event sink, cancellation, variables and tweaks; flow, session and run ids come from the
    /// checkpoint. May pause again (at most [`crate::hitl::MAX_PAUSES`] times per run).
    pub async fn resume(&self, data: &FlowData, checkpoint: Checkpoint, decisions: HashMap<String, Value>, mut req: RunRequest) -> Result<RunOutcome<ResumeOutput>> {
        if checkpoint.v != CHECKPOINT_VERSION {
            return Err(FlowError::Request(format!("unsupported checkpoint version {}", checkpoint.v)));
        }
        req.flow_id = Some(checkpoint.flow_id.clone());
        req.session_id = Some(checkpoint.session_id.clone());
        req.run_id = Some(checkpoint.run_id.clone());
        let mode = match checkpoint.mode {
            CheckpointMode::Run => RunMode::FailFast,
            CheckpointMode::Build => RunMode::Continue,
        };
        let mut p = self.prepare(data, &req, mode)?;
        let mut all: HashMap<String, Value> = checkpoint.decisions.into_iter().collect();
        all.extend(decisions);
        p.cfg.decisions = Arc::new(all);
        let shared = SharedContext::default();
        for (k, v) in checkpoint.ctx {
            shared.set(&k, v);
        }
        p.cfg.shared = Arc::new(shared);
        let mut restored = HashMap::new();
        for sv in checkpoint.completed {
            if sv.id == checkpoint.paused_vertex {
                continue;
            }
            if let Some(&i) = p.graph.index.get(&sv.id) {
                restored.insert(i, sv);
            }
        }
        p.cfg.restored = Arc::new(restored);
        p.cfg.pause_base = checkpoint.pause_count;
        Ok(match mode {
            RunMode::FailFast => match self.finish_run(p, &req).await? {
                RunOutcome::Completed(r) => RunOutcome::Completed(ResumeOutput::Run(r)),
                RunOutcome::Paused { checkpoint, request } => RunOutcome::Paused { checkpoint, request },
            },
            RunMode::Continue => match self.finish_build(p).await? {
                RunOutcome::Completed(r) => RunOutcome::Completed(ResumeOutput::Build(r)),
                RunOutcome::Paused { checkpoint, request } => RunOutcome::Paused { checkpoint, request },
            },
        })
    }
}

fn result_data(g: &Graph, v: VId, r: &VertexResult, session: &str) -> ResultData {
    let vertex = &g.vertices[v];
    let mut results = Map::new();
    let mut outputs = BTreeMap::new();
    let mut artifacts = Map::new();
    for (name, val) in &r.outputs {
        let j = val.to_json();
        results.insert(name.clone(), j.clone());
        outputs.insert(name.clone(), OutputValue { message: j, kind: val.artifact_type().to_owned() });
    }
    for (k, a) in &r.artifacts {
        artifacts.insert(k.clone(), a.clone());
    }
    let source: Vec<LfMessage> = if r.messages.is_empty() {
        r.outputs
            .values()
            .filter_map(|x| match x {
                FlowValue::Message(m) => Some(m.clone()),
                _ => None,
            })
            .collect()
    } else {
        r.messages.clone()
    };
    let messages = source
        .into_iter()
        .map(|m| ChatOutputResponse {
            message: m.text.clone(),
            sender: m.sender.clone(),
            sender_name: m.sender_name.clone(),
            session_id: m.session_id.clone().or_else(|| Some(session.to_owned())),
            stream_url: None,
            component_id: vertex.id.clone(),
            files: m.files.clone(),
            kind: "text".into(),
        })
        .collect();
    ResultData {
        results,
        artifacts,
        outputs,
        logs: r.logs.clone(),
        messages,
        timedelta: Some(r.duration),
        duration: Some(util::format_duration(r.duration)),
        component_display_name: vertex.display_name.clone(),
        component_id: vertex.id.clone(),
        used_frozen_result: r.used_frozen,
        token_usage: None,
    }
}
