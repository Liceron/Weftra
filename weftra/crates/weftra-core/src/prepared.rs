//! Per-flow prepared state shared across runs.
//!
//! Preparing a run does the same work every time for the same flow: copy the flow data, expand group
//! nodes, reconcile every node with its registry template, build and validate the graph, and sort it.
//! [`PreparedCache`] keeps the result of that tweak-free work per flow, so repeated runs of a flow
//! skip it.
//!
//! * **Key:** the flow content. A cheap fingerprint (node and edge counts, node ids, edge endpoints)
//!   selects candidates, and a full `==` against the stored copy of the flow data confirms the hit. A
//!   changed flow, including one mutated in place between runs, never hits a stale entry. The
//!   registry instance and the engine's `reconcile` / `strict_edges` flags are part of the key.
//! * **Contents:** only tweak-free artefacts: the expanded and reconciled flow data, the reconcile
//!   notes, the untweaked [`Graph`] (built by the first run without tweaks; immutable, every run
//!   keeps its own [`crate::runstate::RunState`]) and its sort results. Tweaks are applied per run
//!   to a copy of the cached flow data and never reach the cache. Per-run inputs live in
//!   [`crate::engine::RunConfig`] and never touch the graph.
//! * **Bound:** at most [`PreparedCache::capacity`] flows, least recently used first out. Errors are
//!   never cached: a flow whose groups cannot be expanded gets no entry, and a graph that fails to
//!   build is rebuilt (and fails again) on the next run.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::Result;
use crate::graph::{BuildOptions, Graph, VId};
use crate::reconcile::ReconcileNote;
use crate::registry::ComponentRegistry;
use crate::sort::{self, SortResult};
use crate::tweaks::{apply_tweaks, TweakReport, Tweaks};
use crate::wire::FlowData;

/// Default number of flows a [`PreparedCache`] keeps.
pub const DEFAULT_PREPARED_CAPACITY: usize = 16;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `(stop, start)` of a sort.
type SortKey = (Option<VId>, Option<VId>);

/// Settings a preparation depends on besides the flow data.
#[derive(Clone)]
pub(crate) struct PrepareSettings<'a> {
    pub registry: &'a Arc<ComponentRegistry>,
    pub reconcile: bool,
    pub strict_edges: bool,
}

impl PrepareSettings<'_> {
    fn options(&self) -> BuildOptions {
        BuildOptions { strict_edges: self.strict_edges }
    }
}

/// Cheap pre-filter of a flow: equal flows always have equal fingerprints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    nodes: usize,
    edges: usize,
    hash: u64,
}

impl Fingerprint {
    fn of(data: &FlowData) -> Self {
        let mut h = DefaultHasher::new();
        for n in &data.nodes {
            n.id.hash(&mut h);
        }
        for e in &data.edges {
            e.source.hash(&mut h);
            e.target.hash(&mut h);
        }
        Self { nodes: data.nodes.len(), edges: data.edges.len(), hash: h.finish() }
    }
}

/// The tweak-free preparation of one flow.
struct PreparedFlow {
    fingerprint: Fingerprint,
    registry: Arc<ComponentRegistry>,
    reconcile: bool,
    strict_edges: bool,
    /// The flow data as given by the caller (the key, compared with `==`).
    source: FlowData,
    /// `source` with group nodes expanded and nodes reconciled: the input of the tweak path.
    base: FlowData,
    /// Reconcile findings of `base`.
    notes: Vec<ReconcileNote>,
    /// The graph of `base` without tweaks, built by the first tweak-free run (a run with tweaks
    /// builds only its own graph, as an uncached preparation would; failed builds are not kept).
    graph: Mutex<Option<Arc<Graph>>>,
    /// Sorts of `graph` by `(stop, start)`.
    sorts: Mutex<Vec<(SortKey, SortResult)>>,
}

impl PreparedFlow {
    fn matches(&self, fp: Fingerprint, s: &PrepareSettings<'_>) -> bool {
        self.fingerprint == fp && Arc::ptr_eq(&self.registry, s.registry) && self.reconcile == s.reconcile && self.strict_edges == s.strict_edges
    }
}

/// A graph ready to run: shared with other runs of the same flow (no tweaks) or built for this run.
pub(crate) struct PreparedGraph {
    pub graph: Arc<Graph>,
    pub tweaks: TweakReport,
    /// The cache entry the graph is the untweaked graph of (sorts can be reused).
    entry: Option<Arc<PreparedFlow>>,
}

impl PreparedGraph {
    /// Sort the graph, reusing the sort of an earlier run of the same untweaked graph.
    pub fn sort(&self, stop: Option<VId>, start: Option<VId>) -> Result<SortResult> {
        let Some(entry) = &self.entry else { return sort::sort_vertices(&self.graph, stop, start) };
        if let Some((_, s)) = lock(&entry.sorts).iter().find(|(k, _)| *k == (stop, start)) {
            return Ok(s.clone());
        }
        let s = sort::sort_vertices(&self.graph, stop, start)?;
        let mut sorts = lock(&entry.sorts);
        if !sorts.iter().any(|(k, _)| *k == (stop, start)) {
            sorts.push(((stop, start), s.clone()));
        }
        Ok(s)
    }
}

/// Cache of per-flow prepared state (see the [module docs](self)). Share one instance between engines
/// over the same registry (`FlowEngine::prepared`) so they share entries.
pub struct PreparedCache {
    capacity: usize,
    /// Most recently used last.
    entries: Mutex<Vec<Arc<PreparedFlow>>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Default for PreparedCache {
    fn default() -> Self {
        Self::new(DEFAULT_PREPARED_CAPACITY)
    }
}

impl std::fmt::Debug for PreparedCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedCache").field("capacity", &self.capacity).field("len", &self.len()).field("hits", &self.hits()).field("misses", &self.misses()).finish()
    }
}

impl PreparedCache {
    /// A cache keeping at most `capacity` flows (`0` disables caching).
    pub fn new(capacity: usize) -> Self {
        Self { capacity, entries: Mutex::new(Vec::new()), hits: AtomicU64::new(0), misses: AtomicU64::new(0) }
    }
    /// Maximum number of flows kept.
    pub fn capacity(&self) -> usize {
        self.capacity
    }
    /// Number of flows cached.
    pub fn len(&self) -> usize {
        lock(&self.entries).len()
    }
    /// True when nothing is cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Preparations served from the cache.
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }
    /// Preparations that had to be computed.
    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
    /// Forget every flow.
    pub fn clear(&self) {
        lock(&self.entries).clear();
    }

    /// The cached entry equal to `data`, if any, and the candidates found unequal. The full
    /// comparison runs outside the lock.
    fn find(&self, data: &FlowData, fp: Fingerprint, s: &PrepareSettings<'_>) -> (Option<Arc<PreparedFlow>>, Vec<Arc<PreparedFlow>>) {
        let candidates: Vec<Arc<PreparedFlow>> = lock(&self.entries).iter().rev().filter(|e| e.matches(fp, s)).cloned().collect();
        Self::compare(data, candidates)
    }

    fn compare(data: &FlowData, candidates: Vec<Arc<PreparedFlow>>) -> (Option<Arc<PreparedFlow>>, Vec<Arc<PreparedFlow>>) {
        let mut unequal = Vec::new();
        for c in candidates {
            if c.source == *data {
                return (Some(c), unequal);
            }
            unequal.push(c);
        }
        (None, unequal)
    }

    fn touch(&self, entry: &Arc<PreparedFlow>) {
        let mut entries = lock(&self.entries);
        if let Some(pos) = entries.iter().position(|e| Arc::ptr_eq(e, entry)) {
            let e = entries.remove(pos);
            entries.push(e);
        }
    }

    /// Insert `entry` unless an equal one is cached already (a concurrent first run of the same flow):
    /// then that one is returned, so a flow keeps a single entry. `compared` are entries already known
    /// to differ. The push happens under the same lock as the final check; candidates that appeared
    /// meanwhile are compared outside the lock and the check repeats.
    fn insert(&self, entry: Arc<PreparedFlow>, s: &PrepareSettings<'_>, mut compared: Vec<Arc<PreparedFlow>>) -> Arc<PreparedFlow> {
        loop {
            let fresh: Vec<Arc<PreparedFlow>> = {
                let mut entries = lock(&self.entries);
                let fresh: Vec<Arc<PreparedFlow>> =
                    entries.iter().filter(|e| e.matches(entry.fingerprint, s) && !compared.iter().any(|c| Arc::ptr_eq(c, e))).cloned().collect();
                if fresh.is_empty() {
                    while entries.len() >= self.capacity && !entries.is_empty() {
                        entries.remove(0);
                    }
                    entries.push(entry.clone());
                    return entry;
                }
                fresh
            };
            let (hit, unequal) = Self::compare(&entry.source, fresh);
            if let Some(existing) = hit {
                return existing;
            }
            compared.extend(unequal);
        }
    }

    /// The tweak-free preparation of `data`, from the cache or computed (and cached).
    fn entry(&self, data: &FlowData, s: &PrepareSettings<'_>) -> Result<Arc<PreparedFlow>> {
        let fp = Fingerprint::of(data);
        let (hit, compared) = self.find(data, fp, s);
        if let Some(e) = hit {
            self.hits.fetch_add(1, Ordering::Relaxed);
            self.touch(&e);
            return Ok(e);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let mut base = data.clone();
        crate::graph::ungroup(&mut base)?;
        let notes = if s.reconcile { crate::reconcile::reconcile_flow(&mut base, s.registry) } else { vec![] };
        let entry = Arc::new(PreparedFlow {
            fingerprint: fp,
            registry: s.registry.clone(),
            reconcile: s.reconcile,
            strict_edges: s.strict_edges,
            source: data.clone(),
            base,
            notes,
            graph: Mutex::new(None),
            sorts: Mutex::new(Vec::new()),
        });
        Ok(if self.capacity == 0 { entry } else { self.insert(entry, s, compared) })
    }

    /// The graph of `data` with `tweaks` applied. Without tweaks the cached graph is shared; with
    /// tweaks they are applied to a private copy of the cached (expanded, reconciled) flow data and the
    /// graph is built for this run only, in the same order as an uncached preparation
    /// (ungroup, reconcile, tweaks, graph).
    pub(crate) fn prepare(&self, data: &FlowData, tweaks: &Tweaks, s: &PrepareSettings<'_>) -> Result<PreparedGraph> {
        let entry = self.entry(data, s)?;
        if tweaks.is_empty() {
            let cached = lock(&entry.graph).clone();
            let graph = match cached {
                Some(g) => g,
                None => {
                    // built outside the lock; a concurrent first run may win, then its graph is used
                    let mut g = Graph::from_flow(&entry.base, s.registry, &s.options())?;
                    g.report.reconciled = entry.notes.clone();
                    let g = Arc::new(g);
                    lock(&entry.graph).get_or_insert(g).clone()
                }
            };
            return Ok(PreparedGraph { graph, tweaks: TweakReport::default(), entry: Some(entry) });
        }
        let mut tweaked = entry.base.clone();
        let report = apply_tweaks(&mut tweaked, tweaks);
        let mut g = Graph::from_flow_owned(tweaked, s.registry, &s.options())?;
        g.report.reconciled = entry.notes.clone();
        Ok(PreparedGraph { graph: Arc::new(g), tweaks: report, entry: None })
    }
}
