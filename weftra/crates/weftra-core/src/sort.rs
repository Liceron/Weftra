//! Layered topological sort and start/stop filtering (port of Langflow `graph/utils.py`).
//!
//! The layers only *seed* a run and feed the `vertices_sorted` event; actual scheduling is dynamic
//! (see [`crate::runstate`]). Iteration order inside the sort follows vertex index (flow node order)
//! where Python iterates unordered sets, so results are deterministic.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use crate::error::{FlowError, Result};
use crate::graph::{Graph, VId};

/// A vertex may appear again in later layers only this many times in cyclic graphs.
pub const MAX_CYCLE_APPEARANCES: usize = 2;
/// Priority list used to pick a start component (`webhook` first, then `chat`).
pub const PRIORITY_LIST_OF_INPUTS: &[&str] = &["webhook", "chat"];

/// Result of sorting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SortResult {
    /// All layers; `layers[0]` seeds the run.
    pub layers: Vec<Vec<VId>>,
    /// Union of all layers: the vertices that may run.
    pub to_run: BTreeSet<VId>,
}

impl SortResult {
    /// The first layer.
    pub fn first_layer(&self) -> &[VId] {
        self.layers.first().map(Vec::as_slice).unwrap_or(&[])
    }
}

/// First vertex (by id) whose lowercased id contains an entry of [`PRIORITY_LIST_OF_INPUTS`].
pub fn find_start_component_id<'a>(g: &'a Graph, candidates: impl IntoIterator<Item = &'a VId> + Clone) -> Option<VId> {
    for key in PRIORITY_LIST_OF_INPUTS {
        if let Some(&v) = candidates.clone().into_iter().find(|&&v| g.vertices[v].id.to_lowercase().contains(key)) {
            return Some(v);
        }
    }
    None
}

/// Vertices that can reach `v` (including `v`), restricted to `universe`.
pub fn filter_vertices_up_to(g: &Graph, universe: &BTreeSet<VId>, v: VId) -> BTreeSet<VId> {
    if !universe.contains(&v) {
        return BTreeSet::new();
    }
    let mut out = BTreeSet::from([v]);
    let mut q = VecDeque::from([v]);
    while let Some(c) = q.pop_front() {
        for &p in &g.pred[c] {
            if universe.contains(&p) && out.insert(p) {
                q.push_back(p);
            }
        }
    }
    out
}

/// Vertices reachable from `v` (including `v`), restricted to `universe`.
pub fn filter_vertices_from(g: &Graph, universe: &BTreeSet<VId>, v: VId) -> BTreeSet<VId> {
    if !universe.contains(&v) {
        return BTreeSet::new();
    }
    let mut out = BTreeSet::from([v]);
    let mut q = VecDeque::from([v]);
    while let Some(c) = q.pop_front() {
        for &s in &g.succ[c] {
            if universe.contains(&s) && out.insert(s) {
                q.push_back(s);
            }
        }
    }
    out
}

/// Kahn-by-layers with the cycle rules of Langflow's `layered_topological_sort`.
pub fn layered_topological_sort(g: &Graph, vertices: &BTreeSet<VId>, start: Option<VId>) -> Vec<Vec<VId>> {
    let is_cyclic = g.is_cyclic;
    let mut indeg: HashMap<VId, i64> = (0..g.vertices.len()).map(|v| (v, g.in_degree[v])).collect();
    let mut queue: VecDeque<VId> = VecDeque::new();
    if is_cyclic && indeg.values().all(|&d| d > 0) {
        let s = start
            .filter(|s| vertices.contains(s))
            .or_else(|| find_start_component_id(g, vertices.iter()))
            .or_else(|| vertices.iter().next().copied());
        if let Some(s) = s {
            queue.push_back(s);
            indeg.insert(s, 0);
        }
    } else {
        queue.extend(vertices.iter().copied().filter(|v| indeg[v] == 0));
    }
    let mut layers: Vec<Vec<VId>> = Vec::new();
    let mut visited: HashSet<VId> = HashSet::new();
    let mut cycle_counts: HashMap<VId, usize> = vertices.iter().map(|&v| (v, 0)).collect();
    let mut current = 0usize;

    if !queue.is_empty() {
        layers.push(vec![]);
        let mut first: HashSet<VId> = HashSet::new();
        let size = queue.len();
        for _ in 0..size {
            let v = queue.pop_front().expect("size checked");
            if first.insert(v) {
                visited.insert(v);
                *cycle_counts.entry(v).or_default() += 1;
                layers[current].push(v);
            }
            for &nb in &g.succ[v] {
                if !vertices.contains(&nb) {
                    continue;
                }
                let d = indeg.entry(nb).or_default();
                *d -= 1;
                let d = *d;
                if d == 0 {
                    queue.push_back(nb);
                } else if d > 0 {
                    for &p in &g.pred[nb] {
                        if !queue.contains(&p) && !first.contains(&p) && (indeg[&p] == 0 || g.cycle_vertices.contains(&p)) {
                            queue.push_back(p);
                        }
                    }
                }
            }
        }
        current += 1;
    }

    let mut guard = 0usize;
    let max_iterations = (g.vertices.len() + 1) * (g.edges.len() + 2) * (MAX_CYCLE_APPEARANCES + 1) + 16;
    while !queue.is_empty() {
        guard += 1;
        if guard > max_iterations {
            break;
        }
        layers.push(vec![]);
        let size = queue.len();
        for _ in 0..size {
            let v = queue.pop_front().expect("size checked");
            if !visited.contains(&v) || (is_cyclic && cycle_counts.get(&v).copied().unwrap_or(0) < MAX_CYCLE_APPEARANCES) {
                visited.insert(v);
                *cycle_counts.entry(v).or_default() += 1;
                layers[current].push(v);
            }
            for &nb in &g.succ[v] {
                if !vertices.contains(&nb) {
                    continue;
                }
                let d = indeg.entry(nb).or_default();
                *d -= 1;
                let d = *d;
                if d == 0 && !visited.contains(&nb) {
                    queue.push_back(nb);
                } else if d > 0 {
                    for &p in &g.pred[nb] {
                        if !queue.contains(&p) && (!visited.contains(&p) || (is_cyclic && cycle_counts.get(&p).copied().unwrap_or(0) < MAX_CYCLE_APPEARANCES)) {
                            queue.push_back(p);
                        }
                    }
                }
            }
        }
        current += 1;
    }
    layers.retain(|l| !l.is_empty());
    layers
}

fn sort_layer_by_dependency(g: &Graph, layer: &[VId]) -> Vec<VId> {
    let index_map: HashMap<VId, usize> = layer.iter().enumerate().map(|(i, &v)| (v, i)).collect();
    let mut cache: HashMap<VId, usize> = HashMap::new();
    fn max_dep(g: &Graph, v: VId, idx: &HashMap<VId, usize>, cache: &mut HashMap<VId, usize>, processing: &mut HashSet<VId>) -> usize {
        if let Some(&c) = cache.get(&v) {
            return c;
        }
        if processing.contains(&v) {
            return idx[&v];
        }
        processing.insert(v);
        let mut m = idx[&v];
        for &s in &g.succ[v] {
            if idx.contains_key(&s) {
                m = m.max(max_dep(g, s, idx, cache, processing));
            }
        }
        processing.remove(&v);
        cache.insert(v, m);
        m
    }
    let mut keyed: Vec<(usize, VId)> = layer
        .iter()
        .map(|&v| {
            let mut processing = HashSet::new();
            (max_dep(g, v, &index_map, &mut cache, &mut processing), v)
        })
        .collect();
    // Python's sorted(reverse=True) is stable with respect to the original order for equal keys.
    keyed.sort_by_key(|k| std::cmp::Reverse(k.0));
    keyed.into_iter().map(|(_, v)| v).collect()
}

fn sort_chat_inputs_first(g: &Graph, layers: Vec<Vec<VId>>) -> Result<Vec<Vec<VId>>> {
    let mut chat: Option<VId> = None;
    let mut chat_layer = 0usize;
    for (li, layer) in layers.iter().enumerate() {
        for &v in layer {
            let has_chat = g.vertices[v].id.contains("ChatInput");
            if has_chat && !g.pred[v].is_empty() {
                return Ok(layers);
            }
            if has_chat {
                if chat.is_some() {
                    return Err(FlowError::MultipleChatInputs);
                }
                chat = Some(v);
                chat_layer = li;
            }
        }
    }
    let Some(chat) = chat else { return Ok(layers) };
    if chat_layer == 0 {
        if layers[0].len() == 1 {
            return Ok(layers);
        }
        let mut layers = layers;
        layers[0].retain(|&v| v != chat);
        let mut out = vec![vec![chat]];
        out.extend(layers);
        return Ok(out);
    }
    let mut out = vec![vec![chat]];
    for l in layers {
        let l: Vec<VId> = l.into_iter().filter(|&v| v != chat).collect();
        if !l.is_empty() {
            out.push(l);
        }
    }
    Ok(out)
}

/// Sort the graph (spec 2.5): start/stop filtering, layers, chat-input-first, dependency order and
/// orphan-tool removal. `stop` and `start` are mutually exclusive.
pub fn sort_vertices(g: &Graph, stop: Option<VId>, start: Option<VId>) -> Result<SortResult> {
    if stop.is_some() && start.is_some() {
        return Err(FlowError::Request("You can only provide one of stop_component_id or start_component_id".into()));
    }
    let (mut stop, mut start) = (stop, start);
    if let Some(s) = stop {
        if g.cycle_vertices.contains(&s) {
            start = Some(s);
            stop = None;
        }
    }
    let explicit = start.or(stop);
    let mut universe: BTreeSet<VId> = (0..g.vertices.len()).collect();
    if let Some(s) = stop {
        universe = filter_vertices_up_to(g, &universe, s);
    }
    if let Some(s) = start {
        let reachable = filter_vertices_from(g, &universe, s);
        let mut connected = BTreeSet::new();
        for v in reachable {
            connected.extend(filter_vertices_up_to(g, &universe, v));
        }
        universe = connected;
    }
    let mut layers = layered_topological_sort(g, &universe, start);
    if let Some(s) = stop {
        if layers.len() > 1 {
            let last = layers.len() - 1;
            if !layers[last].contains(&s) {
                layers[last].push(s);
            }
        }
    }
    if start.is_none() {
        layers = sort_chat_inputs_first(g, layers)?;
    }
    layers = layers.iter().map(|l| sort_layer_by_dependency(g, l)).collect();
    // orphan tool vertices (tool mode, no consumer) are removed unless explicitly targeted
    let orphans: HashSet<VId> =
        g.vertices.iter().filter(|v| v.tool_mode && g.outgoing[v.index].is_empty() && Some(v.index) != explicit).map(|v| v.index).collect();
    if !orphans.is_empty() {
        for l in &mut layers {
            l.retain(|v| !orphans.contains(v));
        }
        layers.retain(|l| !l.is_empty());
    }
    let to_run = layers.iter().flatten().copied().collect();
    Ok(SortResult { layers, to_run })
}
