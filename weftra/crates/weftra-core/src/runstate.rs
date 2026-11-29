//! Dynamic scheduling state of one run: runnable-vertices manager, INACTIVE/ACTIVE branch state and
//! persistent conditional exclusion (port of Langflow `RunnableVerticesManager` and the branch
//! control methods of `Graph`, spec 2.5 and 2.7).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::Value;

use crate::component::BranchAction;
use crate::graph::{Graph, VId};
use crate::value::{FlowValue, LfMessage};

/// What a vertex produced.
#[derive(Debug, Clone, Default)]
pub struct VertexResult {
    /// Output values by output name (what downstream edges read).
    pub outputs: IndexMap<String, FlowValue>,
    /// `{repr, raw, type}` per output.
    pub artifacts: IndexMap<String, Value>,
    /// Log entries by output name.
    pub logs: serde_json::Map<String, Value>,
    /// Display status set by the component.
    pub status: Option<Value>,
    /// Messages the component sent.
    pub messages: Vec<LfMessage>,
    /// True when restored from the frozen cache.
    pub used_frozen: bool,
    /// Build duration in seconds.
    pub duration: f64,
    /// The vertex was INACTIVE when scheduled: built with no value.
    pub inactive: bool,
}

/// Scheduling and result state of one run (or one loop iteration).
#[derive(Debug)]
pub struct RunState {
    graph: Arc<Graph>,
    /// Pending predecessors per vertex.
    pub run_predecessors: Vec<BTreeSet<VId>>,
    /// Vertices that may run.
    pub to_run: BTreeSet<VId>,
    /// Scheduled or running.
    pub being_run: BTreeSet<VId>,
    /// Completed at least once.
    pub ran_at_least_once: BTreeSet<VId>,
    /// INACTIVE state (short lived).
    pub inactive: BTreeSet<VId>,
    /// Which source stopped which vertices (ownership of INACTIVE marks).
    pub branch_sources: HashMap<VId, BTreeSet<VId>>,
    /// Persistently excluded vertices.
    pub cond_excluded: BTreeSet<VId>,
    /// Which source excluded which vertices.
    pub cond_sources: HashMap<VId, BTreeSet<VId>>,
    /// Built flag per vertex.
    pub built: Vec<bool>,
    /// Latest result per vertex.
    pub results: Vec<Option<Arc<VertexResult>>>,
    /// How many times each vertex has been scheduled.
    pub run_counts: Vec<usize>,
}

impl RunState {
    /// Fresh state for the vertices in `to_run`. Loop bodies of loop vertices in `to_run` are
    /// excluded from the outer schedule (the loop vertex runs them itself, once per item).
    pub fn new(graph: Arc<Graph>, to_run: BTreeSet<VId>) -> Self {
        let n = graph.vertices.len();
        let run_predecessors = (0..n).map(|v| graph.predecessors_set(v).into_iter().filter(|p| to_run.contains(p)).collect()).collect();
        let mut s = Self {
            graph,
            run_predecessors,
            to_run,
            being_run: BTreeSet::new(),
            ran_at_least_once: BTreeSet::new(),
            inactive: BTreeSet::new(),
            branch_sources: HashMap::new(),
            cond_excluded: BTreeSet::new(),
            cond_sources: HashMap::new(),
            built: vec![false; n],
            results: vec![None; n],
            run_counts: vec![0; n],
        };
        let loops: Vec<(VId, BTreeSet<VId>)> =
            s.graph.loops.iter().filter(|(v, _)| s.to_run.contains(v)).map(|(v, b)| (*v, b.outer_excluded.clone())).collect();
        for (l, excluded) in loops {
            s.replace_conditional_exclusions(l, excluded);
        }
        s
    }

    /// The graph.
    pub fn graph(&self) -> &Arc<Graph> {
        &self.graph
    }

    /// Mark the first layer as scheduled.
    pub fn seed(&mut self, first_layer: &[VId]) {
        for &v in first_layer {
            self.being_run.insert(v);
            self.run_counts[v] += 1;
        }
    }

    fn is_active(&self, v: VId) -> bool {
        !self.inactive.contains(&v)
    }

    fn predecessors_fulfilled(&self, v: VId) -> bool {
        let pending = &self.run_predecessors[v];
        if pending.is_empty() {
            return true;
        }
        let g = &self.graph;
        if g.cycle_vertices.contains(&v) {
            if self.ran_at_least_once.contains(&v) {
                // strict: wait until nothing is pending or running (pending non-empty here)
                return false;
            }
            return g.vertices[v].is_loop && pending.iter().all(|p| g.cycle_vertices.contains(p));
        }
        false
    }

    /// Langflow `Graph.is_vertex_runnable` + `RunnableVerticesManager.is_vertex_runnable`.
    pub fn is_runnable(&self, v: VId) -> bool {
        if self.cond_excluded.contains(&v) || !self.is_active(v) {
            return false;
        }
        if self.being_run.contains(&v) || !self.to_run.contains(&v) {
            return false;
        }
        self.predecessors_fulfilled(v)
    }

    fn find_runnable_predecessors_for_successor(&self, v: VId) -> Vec<VId> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        fn walk(s: &RunState, p: VId, visited: &mut HashSet<VId>, out: &mut Vec<VId>) {
            if !visited.insert(p) {
                return;
            }
            if s.is_runnable(p) {
                out.push(p);
            } else {
                for &pp in &s.run_predecessors[p] {
                    walk(s, pp, visited, out);
                }
            }
        }
        for &p in &self.run_predecessors[v] {
            walk(self, p, &mut visited, &mut out);
        }
        out
    }

    fn find_next_runnable(&self, successors: &[VId]) -> Vec<VId> {
        let mut next: BTreeSet<VId> = BTreeSet::new();
        for &s in successors {
            if self.is_runnable(s) {
                next.insert(s);
            } else {
                next.extend(self.find_runnable_predecessors_for_successor(s));
            }
        }
        next.into_iter().collect()
    }

    fn remove_from_predecessors(&mut self, v: VId) {
        for s in self.graph.successors_sorted(v) {
            self.run_predecessors[s].remove(&v);
        }
    }

    /// `get_next_runnable_vertices`: record completion, release successors and return what to schedule next
    /// (already marked as being run).
    pub fn complete(&mut self, v: VId) -> Vec<VId> {
        self.ran_at_least_once.insert(v);
        self.being_run.remove(&v);
        self.remove_from_predecessors(v);
        let succ = self.graph.successors_sorted(v);
        let mut next = self.find_next_runnable(&succ);
        next.retain(|&n| n != v);
        for &n in &next {
            self.being_run.insert(n);
            self.run_counts[n] += 1;
        }
        next
    }

    // ---- branch control --------------------------------------------------------------------

    fn mark_vertex(&mut self, v: VId, inactive: bool) {
        if inactive {
            self.inactive.insert(v);
            self.remove_from_predecessors(v);
        } else {
            self.inactive.remove(&v);
        }
    }

    fn mark_branch_rec(&mut self, v: VId, inactive: bool, visited: &mut Option<BTreeSet<VId>>, output: Option<&str>, protected: &BTreeSet<VId>) {
        if visited.is_some() {
            if inactive && protected.contains(&v) {
                return;
            }
            self.mark_vertex(v, inactive);
        }
        let set = visited.get_or_insert_with(BTreeSet::new);
        if set.contains(&v) {
            return;
        }
        set.insert(v);
        let children: Vec<VId> = match output {
            Some(o) => {
                let g = &self.graph;
                let kids: BTreeSet<VId> = g.outgoing[v].iter().map(|&e| &g.edges[e]).filter(|e| e.source_output == o).map(|e| e.target).collect();
                kids.into_iter().collect()
            }
            None => self.graph.successors_sorted(v),
        };
        for c in children {
            self.mark_branch_rec(c, inactive, visited, None, protected);
        }
    }

    /// `mark_branch(vertex, INACTIVE|ACTIVE, output)`.
    pub fn mark_branch(&mut self, source: VId, inactive: bool, output: Option<&str>) {
        let protected = match (inactive, output) {
            (true, Some(o)) => self.graph.reachable_from_other_outputs(source, &HashSet::from([o.to_owned()])),
            _ => BTreeSet::new(),
        };
        let mut visited: Option<BTreeSet<VId>> = None;
        self.mark_branch_rec(source, inactive, &mut visited, output, &protected);
        let visited = visited.unwrap_or_default();
        let branch: BTreeSet<VId> = visited.iter().copied().filter(|&x| x != source).collect();
        // ownership tracking
        if inactive {
            let stopped: BTreeSet<VId> = branch.intersection(&self.inactive).copied().collect();
            if !stopped.is_empty() {
                self.branch_sources.entry(source).or_default().extend(stopped);
            }
        } else {
            let mut remaining = self.branch_sources.remove(&source).unwrap_or_default();
            remaining.retain(|x| !branch.contains(x));
            if !remaining.is_empty() {
                self.branch_sources.insert(source, remaining);
            }
            let held = self.held_inactivations();
            for h in branch.intersection(&held).copied().collect::<Vec<_>>() {
                self.mark_vertex(h, true);
            }
        }
        // rebuild run_predecessors for the visited vertices
        let ran = self.ran_at_least_once.clone();
        for &k in &visited {
            let mut preds = self.graph.predecessors_set(k);
            preds.retain(|p| self.to_run.contains(p));
            if self.graph.cycle_vertices.contains(&source) {
                preds.retain(|p| self.graph.cycle_vertices.contains(p) && ran.contains(p));
            }
            self.run_predecessors[k] = preds;
        }
    }

    fn held_inactivations(&self) -> BTreeSet<VId> {
        self.branch_sources.values().flatten().copied().collect()
    }

    /// `reset_inactivated_vertices(source)`: release only the stops `source` made.
    pub fn reset_inactivated(&mut self, source: VId) {
        self.branch_sources.remove(&source);
        let held = self.held_inactivations();
        let release: Vec<VId> = self.inactive.difference(&held).copied().collect();
        for v in release {
            self.mark_vertex(v, false);
        }
    }

    fn replace_conditional_exclusions(&mut self, source: VId, excluded: BTreeSet<VId>) {
        if let Some(prev) = self.cond_sources.remove(&source) {
            for p in prev {
                self.cond_excluded.remove(&p);
            }
            // another source may still own some of them
            let others: BTreeSet<VId> = self.cond_sources.values().flatten().copied().collect();
            self.cond_excluded.extend(others);
        }
        // Documented extension: an excluded vertex never completes, so it is settled out of its
        // successors' pending predecessors (Langflow relies on its router also calling `stop`).
        for &x in &excluded {
            self.remove_from_predecessors(x);
        }
        self.cond_excluded.extend(excluded.iter().copied());
        if !excluded.is_empty() {
            self.cond_sources.insert(source, excluded);
        }
    }

    /// `exclude_branches_conditionally(source, outputs)`.
    pub fn exclude_branches_conditionally(&mut self, source: VId, outputs: &[String]) {
        let names: HashSet<String> = outputs.iter().cloned().collect();
        let mut excluded: BTreeSet<VId> = BTreeSet::new();
        for o in outputs {
            excluded.extend(self.graph.descendants(source, Some(&HashSet::from([o.clone()]))));
        }
        for p in self.graph.reachable_from_other_outputs(source, &names) {
            excluded.remove(&p);
        }
        self.replace_conditional_exclusions(source, excluded);
    }

    /// Apply the branch requests a vertex recorded while building.
    pub fn apply_branch_actions(&mut self, source: VId, actions: &[BranchAction]) {
        for a in actions {
            match a {
                BranchAction::Stop(o) => self.mark_branch(source, true, Some(o)),
                BranchAction::Start(o) => self.mark_branch(source, false, Some(o)),
                BranchAction::Exclude(os) => self.exclude_branches_conditionally(source, os),
                BranchAction::ClearExclusions => self.replace_conditional_exclusions(source, BTreeSet::new()),
                // applied by the engine (it needs the vertices' templates)
                BranchAction::ActivateState(_) => {}
            }
        }
    }

    /// Inactive vertices UNION conditionally excluded vertices, sorted by index.
    pub fn inactivated_vertices(&self) -> Vec<VId> {
        self.inactive.union(&self.cond_excluded).copied().collect()
    }

    /// Record a vertex result.
    pub fn set_result(&mut self, v: VId, r: Arc<VertexResult>) {
        self.built[v] = true;
        self.results[v] = Some(r);
    }
}
