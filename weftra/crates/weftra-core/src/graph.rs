//! The executable graph: vertices, validated edges, cycle detection and loop bodies.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use serde_json::Value;

use crate::component::Component;
use crate::error::{FlowError, Result};
use crate::registry::{ComponentRegistry, TOOL_OUTPUT_METHOD, TOOL_OUTPUT_NAME};
use crate::value::{first_matching_type, types_compatible};
use crate::wire::{EdgeDoc, FlowData, Maybe, NodeData, NodeDoc, NodeKind, OutputSpec, SourceHandle, TargetHandle};

/// Component types that make a vertex an *input* vertex.
pub const INPUT_TYPES: &[&str] = &["ChatInput", "Webhook", "TextInput"];
/// Component types that make a vertex an *output* vertex.
pub const OUTPUT_TYPES: &[&str] = &["ChatOutput", "DataOutput", "TextOutput"];

/// Index of a vertex in [`Graph::vertices`].
pub type VId = usize;

/// How a vertex executes.
#[derive(Clone)]
pub enum VertexKind {
    /// A registered native component.
    Native {
        /// Canonical registry name.
        canonical: String,
        /// The implementation.
        component: Arc<dyn Component>,
    },
    /// Unknown component type: keeps the node renderable and fails clearly when run (spec 10.4).
    Placeholder,
}

impl std::fmt::Debug for VertexKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VertexKind::Native { canonical, .. } => write!(f, "Native({canonical})"),
            VertexKind::Placeholder => write!(f, "Placeholder"),
        }
    }
}

/// An effective output of a vertex (from the node JSON; the file wins over the registry).
#[derive(Debug, Clone)]
pub struct VertexOutput {
    /// Output (handle) name.
    pub name: String,
    /// Name passed to `Component::run_output`.
    pub impl_name: String,
    /// Wire spec.
    pub spec: OutputSpec,
    /// Cache flag after cycle handling (always false for cycle vertices).
    pub cache: bool,
    /// Loop output.
    pub allows_loop: bool,
    /// The synthetic `component_as_tool` output.
    pub is_tool_output: bool,
}

/// A vertex.
#[derive(Debug, Clone)]
pub struct Vertex {
    /// Node id.
    pub id: String,
    /// Index in the graph.
    pub index: VId,
    /// Component type (`data.type`).
    pub component_type: String,
    /// Display name.
    pub display_name: String,
    /// The node data (template with tweaks applied).
    pub node: NodeData,
    /// Implementation.
    pub kind: VertexKind,
    /// Effective outputs.
    pub outputs: Vec<VertexOutput>,
    /// Frozen: cache the result.
    pub frozen: bool,
    /// Input vertex (ChatInput, TextInput, Webhook or forced).
    pub is_input: bool,
    /// Output vertex (ChatOutput, TextOutput, DataOutput or forced).
    pub is_output: bool,
    /// Has an `allows_loop` output.
    pub is_loop: bool,
    /// Tool mode switched on.
    pub tool_mode: bool,
    /// The template has a `session_id` field.
    pub has_session_id: bool,
    /// State vertex (`Listen`, `Notify`, `SharedState`): re-armed by `activate_state`.
    pub is_state: bool,
}

impl Vertex {
    /// Output by name.
    pub fn output(&self, name: &str) -> Option<&VertexOutput> {
        self.outputs.iter().find(|o| o.name == name)
    }
}

/// A validated edge.
#[derive(Debug, Clone)]
pub struct Edge {
    /// Opaque edge id (may be empty for synthetic edges).
    pub id: String,
    /// Source vertex.
    pub source: VId,
    /// Target vertex.
    pub target: VId,
    /// Source handle (authoritative).
    pub source_handle: SourceHandle,
    /// Target handle (authoritative).
    pub target_handle: TargetHandle,
    /// Name of the source output.
    pub source_output: String,
    /// Target field (or loop output name for loop handles).
    pub target_param: String,
    /// Source or target is in a cycle (Langflow `CycleEdge`).
    pub is_cycle: bool,
    /// The edge feeds a loop vertex's loop output name (the feedback edge).
    pub is_loop_feedback: bool,
    /// First compatible type.
    pub matched_type: Option<String>,
    /// Only legacy pipe handles were available.
    pub legacy: bool,
}

/// Body of a loop vertex.
#[derive(Debug, Clone, Default)]
pub struct LoopBody {
    /// Loop output names (`allows_loop`).
    pub loop_outputs: Vec<String>,
    /// Edges leaving the loop outputs (item injection points).
    pub start_edges: Vec<usize>,
    /// The feedback edge: its source vertex is the end of the body.
    pub end_edge: Option<usize>,
    /// Body vertices: everything between item and feedback plus all their ancestors (excluding the loop).
    pub vertices: BTreeSet<VId>,
    /// Vertices the outer run must not schedule (descendants of the loop outputs, minus what `done` reaches).
    pub outer_excluded: BTreeSet<VId>,
}

/// Findings while building a graph (compatibility plan `ImportReport`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BuildReport {
    /// Vertices whose component type is unknown (`(vertex id, type)`).
    pub unknown_components: Vec<(String, String)>,
    /// Edges that failed type validation (only with `strict_edges = false`).
    pub invalid_edges: Vec<String>,
    /// Edges dropped because an endpoint output/field does not exist, or duplicates.
    pub dropped_edges: Vec<String>,
    /// Notes (note nodes skipped, outputs filled from the registry, ...).
    pub notes: Vec<String>,
    /// Template reconciliation findings (spec 10, 3.2), surfaced as `warning` build events.
    pub reconciled: Vec<crate::reconcile::ReconcileNote>,
}

/// Options for [`Graph::from_flow`].
#[derive(Debug, Clone)]
pub struct BuildOptions {
    /// Fail on edges that do not type-check (default). When false they are dropped and reported.
    pub strict_edges: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self { strict_edges: true }
    }
}

/// The executable graph (immutable once built; every run keeps its own state).
#[derive(Debug)]
pub struct Graph {
    /// Vertices in node order (note nodes are skipped).
    pub vertices: Vec<Vertex>,
    /// Edges after validation and duplicate removal (first-seen order; list inputs read this order).
    pub edges: Vec<Edge>,
    /// Id to index.
    pub index: HashMap<String, VId>,
    /// Predecessors per vertex, one entry per edge (duplicates count).
    pub pred: Vec<Vec<VId>>,
    /// Successors per vertex, one entry per edge (duplicates count).
    pub succ: Vec<Vec<VId>>,
    /// Incoming edge indices per vertex.
    pub incoming: Vec<Vec<usize>>,
    /// Outgoing edge indices per vertex.
    pub outgoing: Vec<Vec<usize>>,
    /// In-degree per vertex (one per edge).
    pub in_degree: Vec<i64>,
    /// Vertices in a strongly connected component of size > 1 (or with a self loop).
    pub cycle_vertices: BTreeSet<VId>,
    /// True when there is any cycle.
    pub is_cyclic: bool,
    /// Loop bodies keyed by the loop vertex.
    pub loops: HashMap<VId, LoopBody>,
    /// Build findings.
    pub report: BuildReport,
}

fn is_input_type(id: &str, ty: &str) -> bool {
    let prefix = id.split('-').next().unwrap_or("");
    INPUT_TYPES.contains(&prefix) || INPUT_TYPES.contains(&ty)
}

fn is_output_type(id: &str, ty: &str) -> bool {
    let prefix = id.split('-').next().unwrap_or("");
    OUTPUT_TYPES.contains(&prefix) || OUTPUT_TYPES.contains(&ty)
}

impl Graph {
    /// Build a graph from flow data and a registry (pipeline of spec 2.1 / 10.1).
    pub fn from_flow(data: &FlowData, registry: &ComponentRegistry, opts: &BuildOptions) -> Result<Graph> {
        Self::from_parts(data.nodes.clone(), &data.edges, registry, opts)
    }

    /// [`Graph::from_flow`] consuming the flow data: the node payloads move into the vertices instead
    /// of being copied.
    pub fn from_flow_owned(data: FlowData, registry: &ComponentRegistry, opts: &BuildOptions) -> Result<Graph> {
        Self::from_parts(data.nodes, &data.edges, registry, opts)
    }

    fn from_parts(nodes: Vec<NodeDoc>, data_edges: &[EdgeDoc], registry: &ComponentRegistry, opts: &BuildOptions) -> Result<Graph> {
        let mut report = BuildReport::default();
        let mut vertices: Vec<Vertex> = Vec::new();
        let mut index: HashMap<String, VId> = HashMap::new();
        let skipped: HashSet<String> = nodes.iter().filter(|n| n.kind() != NodeKind::Generic).map(|n| n.id.clone()).collect();

        for node in nodes {
            if node.kind() != NodeKind::Generic {
                report.notes.push(format!("node {} ({:?}) skipped: not a component node", node.id, node.kind()));
                continue;
            }
            if index.contains_key(&node.id) {
                return Err(FlowError::Graph(format!("duplicate node id '{}'", node.id)));
            }
            let ty = node.component_type();
            let fe = node.data.frontend();
            let resolved = registry.resolve_for_node(&node.id, &node.data);
            let template = resolved.as_ref().and_then(|(n, _)| registry.template(n));
            let kind = match &resolved {
                Some((canonical, component)) => VertexKind::Native { canonical: canonical.clone(), component: component.clone() },
                None => {
                    report.unknown_components.push((node.id.clone(), ty.clone()));
                    VertexKind::Placeholder
                }
            };
            // Outputs defined by the node JSON win; fall back to the registry when the file has none.
            let mut specs: Vec<OutputSpec> = fe.outputs().to_vec();
            if specs.is_empty() {
                if let Some(t) = template {
                    specs = t.outputs.iter().map(|o| o.to_output_spec()).collect();
                    report.notes.push(format!("vertex {} had no outputs; filled from the registry", node.id));
                }
            }
            let outputs: Vec<VertexOutput> = specs
                .into_iter()
                .map(|spec| {
                    let name = spec.name_str().to_owned();
                    let is_tool = name == TOOL_OUTPUT_NAME || spec.method_str() == TOOL_OUTPUT_METHOD;
                    // components with dynamic outputs receive the node's own output name
                    let impl_name = template
                        .filter(|t| !t.dynamic_outputs)
                        .and_then(|t| t.output_named(&name).or_else(|| t.outputs.iter().find(|o| !spec.method_str().is_empty() && o.method == spec.method_str())))
                        .map(|o| o.name.clone())
                        .unwrap_or_else(|| name.clone());
                    VertexOutput { cache: spec.caches(), allows_loop: spec.is_loop_output(), name, impl_name, spec, is_tool_output: is_tool }
                })
                .collect();
            let display_name = node.display_name().map(str::to_owned).unwrap_or_else(|| ty.clone());
            let is_state = crate::engine::STATE_TYPES.contains(&ty.as_str()) || crate::engine::STATE_TYPES.contains(&node.id.split('-').next().unwrap_or(""));
            let is_input = is_input_type(&node.id, &ty) || fe.is_input.is_true();
            let is_output = is_output_type(&node.id, &ty) || fe.is_output.is_true();
            let frozen = fe.is_frozen();
            let tool_mode = fe.tool_mode.is_true();
            let has_session_id = fe.field("session_id").is_some();
            let idx = vertices.len();
            index.insert(node.id.clone(), idx);
            let mut node_data = node.data;
            node_data.id = node.id.clone().into();
            vertices.push(Vertex {
                id: node.id,
                index: idx,
                component_type: ty,
                display_name,
                frozen,
                is_input,
                is_output,
                is_loop: outputs.iter().any(|o| o.allows_loop),
                tool_mode,
                has_session_id,
                is_state,

                node: node_data,
                kind,
                outputs,
            });
        }

        // ---- edges ----
        let mut edges: Vec<Edge> = Vec::new();
        let mut seen: HashSet<(VId, VId, String, String)> = HashSet::new();
        for e in data_edges {
            let label = format!("{} -> {}", e.source, e.target);
            let (Some(&s), Some(&t)) = (index.get(&e.source), index.get(&e.target)) else {
                let skipped_note = skipped.contains(&e.source) || skipped.contains(&e.target);
                if skipped_note {
                    report.dropped_edges.push(format!("{label}: endpoint is not a component node"));
                    continue;
                }
                return Err(FlowError::Graph(format!("edge {label} references a node that does not exist")));
            };
            let resolved = e.resolve()?;
            let source_output = resolved.source.name_str().to_owned();
            let target_param = resolved.target.param().to_owned();
            let is_loop_handle = resolved.target.is_loop();
            // output must exist on the source vertex (legacy handles carry no output name)
            if !resolved.legacy && !vertices[s].outputs.is_empty() && vertices[s].output(&source_output).is_none() {
                report.dropped_edges.push(format!("{label}: source vertex has no output '{source_output}'"));
                continue;
            }
            let target_has_param = vertices[t].node.frontend().field(&target_param).is_some()
                || (is_loop_handle && vertices[t].output(&target_param).is_some())
                || vertices[t].node.frontend().template().is_empty();
            if !target_has_param && !resolved.legacy {
                report.dropped_edges.push(format!("{label}: target vertex has no field '{target_param}'"));
                continue;
            }
            // ---- validation (spec 2.3)
            let matched = if resolved.legacy {
                None
            } else {
                match validate_edge(&vertices[s], &vertices[t], &resolved.source, &resolved.target, &source_output, &target_param) {
                    Ok(m) => m,
                    Err(()) => {
                        if opts.strict_edges {
                            return Err(FlowError::InvalidEdge { source_id: e.source.clone(), target_id: e.target.clone() });
                        }
                        report.invalid_edges.push(label);
                        continue;
                    }
                }
            };
            if !seen.insert((s, t, source_output.clone(), target_param.clone())) {
                report.dropped_edges.push(format!("{label}: duplicate edge"));
                continue;
            }
            edges.push(Edge {
                id: e.id.as_str().unwrap_or("").to_owned(),
                source: s,
                target: t,
                source_handle: resolved.source,
                target_handle: resolved.target,
                source_output,
                is_loop_feedback: is_loop_handle || vertices[t].outputs.iter().any(|o| o.allows_loop && o.name == target_param),
                target_param,
                is_cycle: false,
                matched_type: matched,
                legacy: resolved.legacy,
            });
        }

        let n = vertices.len();
        let mut g = Graph {
            vertices,
            edges,
            index,
            pred: vec![vec![]; n],
            succ: vec![vec![]; n],
            incoming: vec![vec![]; n],
            outgoing: vec![vec![]; n],
            in_degree: vec![0; n],
            cycle_vertices: BTreeSet::new(),
            is_cyclic: false,
            loops: HashMap::new(),
            report,
        };
        g.finish_construction();
        g.check_single_chat_input()?;
        Ok(g)
    }

    fn check_single_chat_input(&self) -> Result<()> {
        // Langflow only rejects when sorting without a start component; see sort::get_sorted_vertices.
        Ok(())
    }

    fn finish_construction(&mut self) {
        self.rebuild_adjacency();
        let cycles = find_cycle_vertices(self.vertices.len(), &self.edges);
        self.cycle_vertices = cycles;
        self.is_cyclic = !self.cycle_vertices.is_empty();
        for e in &mut self.edges {
            e.is_cycle = self.cycle_vertices.contains(&e.source) || self.cycle_vertices.contains(&e.target);
        }
        // all outputs of cycle vertices get cache = false
        for &v in &self.cycle_vertices {
            for o in &mut self.vertices[v].outputs {
                o.cache = false;
            }
        }
        // Notify / Listen re-run vertices within a run: no output reuse, no frozen results
        // (Langflow `_set_cache_if_listen_notify_components`)
        if self.vertices.iter().any(|v| v.is_state) {
            for v in &mut self.vertices {
                v.frozen = false;
                for o in &mut v.outputs {
                    o.cache = false;
                }
            }
        }
        self.compute_loops();
    }

    fn rebuild_adjacency(&mut self) {
        let n = self.vertices.len();
        self.pred = vec![vec![]; n];
        self.succ = vec![vec![]; n];
        self.incoming = vec![vec![]; n];
        self.outgoing = vec![vec![]; n];
        self.in_degree = vec![0; n];
        for (i, e) in self.edges.iter().enumerate() {
            self.pred[e.target].push(e.source);
            self.succ[e.source].push(e.target);
            self.incoming[e.target].push(i);
            self.outgoing[e.source].push(i);
            self.in_degree[e.target] += 1;
        }
    }

    /// Vertex index by id.
    pub fn vertex_index(&self, id: &str) -> Result<VId> {
        self.index.get(id).copied().ok_or_else(|| FlowError::VertexNotFound(id.to_owned()))
    }

    /// Vertex by id.
    pub fn vertex(&self, id: &str) -> Option<&Vertex> {
        self.index.get(id).map(|&i| &self.vertices[i])
    }

    /// Distinct successors of a vertex, sorted by index.
    pub fn successors_sorted(&self, v: VId) -> Vec<VId> {
        let set: BTreeSet<VId> = self.succ[v].iter().copied().collect();
        set.into_iter().collect()
    }

    /// Distinct predecessors of a vertex.
    pub fn predecessors_set(&self, v: VId) -> BTreeSet<VId> {
        self.pred[v].iter().copied().collect()
    }

    /// Names of the outputs of `v` that have an outgoing edge.
    pub fn edge_source_names(&self, v: VId) -> HashSet<&str> {
        self.outgoing[v].iter().map(|&e| self.edges[e].source_output.as_str()).collect()
    }

    /// All ancestors of `v` (excluding `v` unless reachable through a cycle), optionally stopping at `exclude`.
    pub fn ancestors(&self, v: VId, exclude: Option<VId>) -> BTreeSet<VId> {
        let mut seen = BTreeSet::new();
        let mut q: VecDeque<VId> = self.pred[v].iter().copied().collect();
        while let Some(x) = q.pop_front() {
            if Some(x) == exclude || !seen.insert(x) {
                continue;
            }
            q.extend(self.pred[x].iter().copied());
        }
        seen
    }

    /// Descendants reachable from `v`; with `outputs` set, the first hop only follows edges of those outputs.
    pub fn descendants(&self, v: VId, outputs: Option<&HashSet<String>>) -> BTreeSet<VId> {
        let mut visited: BTreeSet<VId> = BTreeSet::from([v]);
        let mut stack: Vec<VId> = Vec::new();
        for &ei in &self.outgoing[v] {
            let e = &self.edges[ei];
            if outputs.is_some_and(|o| !o.contains(&e.source_output)) {
                continue;
            }
            if visited.insert(e.target) {
                stack.push(e.target);
            }
        }
        while let Some(x) = stack.pop() {
            for &t in &self.succ[x] {
                if visited.insert(t) {
                    stack.push(t);
                }
            }
        }
        visited.remove(&v);
        visited
    }

    /// Vertices reachable from the outputs of `v` other than `output_names` (Langflow
    /// `_get_vertices_reachable_from_other_outputs`).
    pub fn reachable_from_other_outputs(&self, v: VId, output_names: &HashSet<String>) -> BTreeSet<VId> {
        let others: HashSet<String> = self.outgoing[v]
            .iter()
            .map(|&e| self.edges[e].source_output.clone())
            .filter(|n| !output_names.contains(n) && !n.is_empty())
            .collect();
        if others.is_empty() { BTreeSet::new() } else { self.descendants(v, Some(&others)) }
    }

    fn compute_loops(&mut self) {
        let mut loops = HashMap::new();
        for v in 0..self.vertices.len() {
            if !self.vertices[v].is_loop {
                continue;
            }
            let loop_outputs: Vec<String> = self.vertices[v].outputs.iter().filter(|o| o.allows_loop).map(|o| o.name.clone()).collect();
            let start_edges: Vec<usize> = self.outgoing[v].iter().copied().filter(|&e| loop_outputs.contains(&self.edges[e].source_output)).collect();
            let end_edge = self.incoming[v].iter().copied().find(|&e| self.edges[e].is_loop_feedback);
            let mut body = LoopBody { loop_outputs: loop_outputs.clone(), start_edges: start_edges.clone(), end_edge, ..LoopBody::default() };
            if let (false, Some(end_e)) = (start_edges.is_empty(), end_edge) {
                let end_vertex = self.edges[end_e].source;
                let mut q: VecDeque<VId> = start_edges.iter().map(|&e| self.edges[e].target).collect();
                let mut visited: HashSet<VId> = HashSet::new();
                let mut verts: BTreeSet<VId> = BTreeSet::new();
                while let Some(cur) = q.pop_front() {
                    if cur == v || !visited.insert(cur) {
                        continue;
                    }
                    verts.insert(cur);
                    if cur == end_vertex {
                        continue;
                    }
                    q.extend(self.succ[cur].iter().copied());
                }
                let direct: Vec<VId> = verts.iter().copied().collect();
                for b in direct {
                    verts.extend(self.ancestors(b, Some(v)));
                }
                verts.remove(&v);
                body.vertices = verts;
                // outer exclusion: descendants through the loop outputs minus what the other outputs reach
                let names: HashSet<String> = loop_outputs.iter().cloned().collect();
                let mut excl = self.descendants(v, Some(&names));
                for p in self.reachable_from_other_outputs(v, &names) {
                    excl.remove(&p);
                }
                excl.remove(&v);
                body.outer_excluded = excl;
            }
            loops.insert(v, body);
        }
        self.loops = loops;
    }
}

/// Edge validation of spec 2.3: handle types, then the vertices' actual templates.
/// Returns the matched type (`None` for loop edges whose types are only checked structurally).
fn validate_edge(
    src: &Vertex,
    tgt: &Vertex,
    sh: &SourceHandle,
    th: &TargetHandle,
    source_output: &str,
    target_param: &str,
) -> std::result::Result<Option<String>, ()> {
    // ---- handles
    let legacy_src = sh.base_classes.is_value();
    let handles_ok = if legacy_src {
        let bc = sh.base_classes.as_slice();
        let it = th.input_types.as_slice();
        types_compatible(bc, it) || th.ty.get().is_some_and(|t| types_compatible(bc, std::slice::from_ref(t)))
    } else {
        let out = sh.output_types.as_slice();
        if th.is_loop() {
            !out.is_empty() && (th.accepted_types().is_none_or(<[String]>::is_empty) || types_compatible(out, th.accepted_types().unwrap_or(&[])))
        } else {
            match (&th.input_types, th.ty.get()) {
                (crate::wire::Maybe::Value(it), ty) => types_compatible(out, it) || ty.is_some_and(|t| types_compatible(out, std::slice::from_ref(t))),
                (_, Some(t)) => types_compatible(out, std::slice::from_ref(t)),
                (_, None) => !out.is_empty(),
            }
        }
    };
    if !handles_ok {
        return Err(());
    }
    // ---- vertices
    let source_types: Vec<String> = match src.output(source_output) {
        Some(o) if !o.spec.types_slice().is_empty() => o.spec.types_slice().to_vec(),
        _ => sh.output_types.as_slice().to_vec(),
    };
    if th.is_loop() {
        let accepted = th.accepted_types().unwrap_or(&[]);
        return if accepted.is_empty() || types_compatible(&source_types, accepted) { Ok(first_matching_type(&source_types, accepted)) } else { Err(()) };
    }
    let mut target_types: Vec<String> = Vec::new();
    for (_, f) in tgt.node.frontend().fields() {
        target_types.push(f.type_name().to_owned());
        target_types.extend(f.input_types_slice().iter().cloned());
    }
    // Langflow compares against every template field; the edge's own field is the meaningful one, so
    // prefer it, then fall back to the all-fields rule (mirrors `required_inputs + optional_inputs`).
    let own: Vec<String> = tgt
        .node
        .frontend()
        .field(target_param)
        .map(|f| f.input_types_slice().iter().cloned().chain(std::iter::once(f.type_name().to_owned())).collect())
        .unwrap_or_default();
    if let Some(m) = first_matching_type(&source_types, &own) {
        return Ok(Some(m));
    }
    if target_types.is_empty() {
        // Placeholder-like node with no template: nothing to validate against.
        return Ok(None);
    }
    first_matching_type(&source_types, &target_types).map(Some).ok_or(())
}

// ---------------------------------------------------------------------------------------------
// Group nodes (spec 10, 3.1)
// ---------------------------------------------------------------------------------------------

/// True when the node is a Langflow group node (`data.node.flow` present).
pub fn is_group_node(n: &NodeDoc) -> bool {
    n.data.frontend().extra.get("flow").is_some_and(|f| f.is_object())
}

/// Replace every group node (`data.node.flow` present) by its inner nodes (Langflow `process_flow` /
/// `ungroup_node`): outer edges into the group are re-targeted through the group template's
/// `proxy = {id, field}` (carried on the edge's target handle), outer edges out of the group are
/// re-sourced through the group output's `proxy = {id, name}` (else an `<inner id>_<output>` handle name,
/// else the inner node without outgoing edges), inner edges are kept, proxied group field values are
/// written into the inner fields (keeping the inner `show` / `advanced` / `display_name`) and the
/// group's `frozen` flag is copied to the inner nodes. Nested groups are expanded after their parent
/// (edges re-targeted to an inner group carry that group's field proxy). Inner node ids are kept, so
/// tweaks addressed to them still apply. Returns the number of groups expanded.
pub fn ungroup(data: &mut FlowData) -> Result<usize> {
    let mut count = 0;
    while let Some(pos) = data.nodes.iter().position(is_group_node) {
        let group = data.nodes.remove(pos);
        count += expand_group(data, pos, group)?;
    }
    Ok(count)
}

fn expand_group(data: &mut FlowData, pos: usize, group: NodeDoc) -> Result<usize> {
    let gid = group.id.clone();
    let fe = group.data.frontend();
    let flow_v = fe.extra.get("flow").cloned().unwrap_or(Value::Null);
    let inner_v = flow_v.get("data").cloned().ok_or_else(|| FlowError::Graph(format!("group node '{gid}' has no flow.data")))?;
    let mut inner: FlowData = serde_json::from_value(inner_v).map_err(|e| FlowError::Graph(format!("group node '{gid}': {e}")))?;
    let frozen = fe.is_frozen();
    for n in &mut inner.nodes {
        n.extra.insert("parent_node_id".into(), Value::String(gid.clone()));
        if n.kind() == NodeKind::Generic {
            n.data.frontend_mut().frozen = frozen.into();
        }
    }
    // proxied template values flow into the inner fields
    for (_, gf) in fe.fields() {
        let Some(proxy) = gf.proxy.get() else { continue };
        let (Some(pid), Some(pfield)) = (proxy.get("id").and_then(Value::as_str), proxy.get("field").and_then(Value::as_str)) else { continue };
        let Some(node) = inner.nodes.iter_mut().find(|n| n.id == pid) else { continue };
        let Some(child) = node.data.frontend_mut().field_mut(pfield) else { continue };
        let mut merged = gf.clone();
        if child.type_name() == "code" {
            merged.ty = "code".to_owned().into();
        }
        merged.show = child.show.clone();
        merged.advanced = child.advanced.clone();
        merged.display_name = child.display_name.as_str().map(str::to_owned).or_else(|| child.name.as_str().map(str::to_owned)).into();
        if !merged.input_type.is_value() {
            merged.input_type = child.input_type.clone();
        }
        if !merged.name.is_value() {
            merged.name = child.name.clone();
        }
        // a nested group keeps its own proxy, so the value travels on when it is expanded
        merged.proxy = if child.proxy.is_value() { child.proxy.clone() } else { Maybe::Absent };
        *child = merged;
    }
    let group_outputs: Vec<crate::wire::OutputSpec> = fe.outputs().to_vec();
    let inner_sources: HashSet<String> = inner.edges.iter().map(|e| e.source.clone()).collect();
    let last_inner = inner.nodes.iter().find(|n| n.kind() == NodeKind::Generic && !inner_sources.contains(&n.id)).map(|n| n.id.clone());
    let mut new_edges: Vec<EdgeDoc> = Vec::with_capacity(data.edges.len() + inner.edges.len());
    for mut e in std::mem::take(&mut data.edges) {
        if e.source != gid && e.target != gid {
            new_edges.push(e);
            continue;
        }
        let r = e.resolve()?;
        let (mut sh, mut th) = (r.source, r.target);
        if e.target == gid {
            let proxy = th.proxy.get().cloned().ok_or_else(|| FlowError::Graph(format!("edge {} -> {}: target handle has no proxy", e.source, e.target)))?;
            let pid = proxy.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
            let pfield = proxy.get("field").and_then(Value::as_str).unwrap_or_default().to_owned();
            let Some(target_node) = inner.nodes.iter().find(|n| n.id == pid).filter(|_| !pfield.is_empty()) else {
                return Err(FlowError::Graph(format!("group '{gid}': proxy of edge from '{}' references a missing inner node", e.source)));
            };
            // the proxied node may itself be a group: carry its field proxy for the next expansion
            let nested = if is_group_node(target_node) { target_node.data.frontend().field(&pfield).map(|f| f.proxy.clone()).unwrap_or_default() } else { Maybe::Absent };
            th = TargetHandle { field_name: Maybe::Value(pfield), id: Maybe::Value(pid.clone()), input_types: th.input_types.clone(), ty: th.ty.clone(), proxy: nested, ..TargetHandle::default() };
            e.target = pid;
        }
        if e.source == gid {
            let name = sh.name_str().to_owned();
            let proxy = group_outputs.iter().find(|o| o.name_str() == name).and_then(|o| o.extra.get("proxy").cloned());
            let (pid, pname) = match proxy {
                Some(p) => (
                    p.get("id").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    p.get("name").or_else(|| p.get("field")).and_then(Value::as_str).unwrap_or_default().to_owned(),
                ),
                None => {
                    let mut ids: Vec<&NodeDoc> = inner.nodes.iter().collect();
                    ids.sort_by_key(|n| std::cmp::Reverse(n.id.len()));
                    match ids.iter().find(|n| name.starts_with(&format!("{}_", n.id))) {
                        Some(n) => (n.id.clone(), name[n.id.len() + 1..].to_owned()),
                        None => (last_inner.clone().ok_or_else(|| FlowError::Graph(format!("group '{gid}': cannot resolve the output source node")))?, name.clone()),
                    }
                }
            };
            let node = inner.nodes.iter().find(|n| n.id == pid).ok_or_else(|| FlowError::Graph(format!("group output proxy references missing node {pid}")))?;
            sh.id = Maybe::Value(pid.clone());
            sh.name = Maybe::Value(pname.clone());
            sh.data_type = Maybe::Value(node.component_type());
            if sh.output_types.as_slice().is_empty() {
                if let Some(o) = node.data.frontend().outputs().iter().find(|o| o.name_str() == pname) {
                    sh.output_types = o.types.clone();
                }
            }
            e.source = pid;
        }
        e.source_handle = Maybe::Value(crate::handle::encode_source_handle(&sh, crate::handle::HandleStyle::Compact));
        e.target_handle = Maybe::Value(crate::handle::encode_target_handle(&th, crate::handle::HandleStyle::Compact));
        let mut d = e.data.get().cloned().unwrap_or_default();
        d.source_handle = Maybe::Value(sh);
        d.target_handle = Maybe::Value(th);
        e.data = Maybe::Value(d);
        new_edges.push(e);
    }
    new_edges.extend(inner.edges);
    data.edges = new_edges;
    let at = pos.min(data.nodes.len());
    data.nodes.splice(at..at, inner.nodes);
    Ok(1)
}

/// Strongly connected components of size > 1, or with a self loop (Tarjan).
pub fn find_cycle_vertices(n: usize, edges: &[Edge]) -> BTreeSet<VId> {
    let mut adj: Vec<Vec<VId>> = vec![vec![]; n];
    let mut self_loop = vec![false; n];
    for e in edges {
        adj[e.source].push(e.target);
        if e.source == e.target {
            self_loop[e.source] = true;
        }
    }
    struct St<'a> {
        adj: &'a [Vec<VId>],
        idx: Vec<Option<usize>>,
        low: Vec<usize>,
        on: Vec<bool>,
        stack: Vec<VId>,
        counter: usize,
        sccs: Vec<Vec<VId>>,
    }
    fn strong(s: &mut St<'_>, v: VId) {
        s.idx[v] = Some(s.counter);
        s.low[v] = s.counter;
        s.counter += 1;
        s.stack.push(v);
        s.on[v] = true;
        for i in 0..s.adj[v].len() {
            let w = s.adj[v][i];
            match s.idx[w] {
                None => {
                    strong(s, w);
                    s.low[v] = s.low[v].min(s.low[w]);
                }
                Some(iw) if s.on[w] => s.low[v] = s.low[v].min(iw),
                _ => {}
            }
        }
        if Some(s.low[v]) == s.idx[v] {
            let mut comp = vec![];
            while let Some(w) = s.stack.pop() {
                s.on[w] = false;
                comp.push(w);
                if w == v {
                    break;
                }
            }
            s.sccs.push(comp);
        }
    }
    let mut st = St { adj: &adj, idx: vec![None; n], low: vec![0; n], on: vec![false; n], stack: vec![], counter: 0, sccs: vec![] };
    for v in 0..n {
        if st.idx[v].is_none() {
            strong(&mut st, v);
        }
    }
    let mut out = BTreeSet::new();
    for c in st.sccs {
        if c.len() > 1 || (c.len() == 1 && self_loop[c[0]]) {
            out.extend(c);
        }
    }
    out
}
