//! The telemetry writer: transaction, vertex-build, span and trace rows leave the run path through an
//! in-memory queue and reach the database in batches, as Langflow's `telemetry_writer` service does.
//!
//! * Producers ([`TelemetryWriter::enqueue`]) never wait on the database. The queue is bounded by
//!   `max_queue`; when full the oldest row is dropped and counted ([`TelemetryStats::dropped`]).
//! * One background task writes up to `batch_size` rows per database transaction. It sleeps at most
//!   `flush_interval` between batches while the queue holds less than a batch, so a quiet server still
//!   writes every row within that interval.
//! * A second task enforces retention every `cleanup_interval` for the flows written since its last pass
//!   (`max_transactions_to_keep` per flow, `max_vertex_builds_per_vertex`, `max_vertex_builds_to_keep`
//!   overall), instead of pruning on every insert.
//! * Readers that list these rows call [`TelemetryWriter::flush`] first, which waits until every row
//!   enqueued before the call (including the batch being written) is stored.
//! * [`TelemetryWriter::shutdown`] drains the queue (bounded by `shutdown_drain`).
//!
//! Differences from Langflow: rows still queued when the process is killed are lost (Langflow spills them
//! to an on-disk outbox at shutdown and adopts outboxes of crashed workers); and with SQLite the batches
//! go through the store's single writer connection rather than a second one, because a second
//! write-capable connection would only contend with it for SQLite's one write lock.
//!
//! Payloads are bounded before they are queued ([`bound_value`]): strings longer than `max_text_length`
//! characters are cut and get `...`, arrays longer than `max_items_length` keep their first items plus a
//! `"... [truncated N items]"` marker (Langflow's `serialize(obj, max_length, max_items)`).

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use weftra_core::events::ResultDataResponse;
use serde_json::{Map, Value};
use tokio::sync::{watch, Notify};
use tokio_util::sync::CancellationToken;

use crate::config::TelemetrySettings;
use crate::model::{SpanRow, TraceRow, TransactionRow, VertexBuildRow};
use crate::store::{FlowStore, StoreResult};

/// One row for the telemetry writer.
#[derive(Debug, Clone, PartialEq)]
pub enum TelemetryRow {
    /// A vertex transaction (`tx_log`).
    Transaction(TransactionRow),
    /// A vertex build (`vertex_build`), not pruned on insert.
    VertexBuild(VertexBuildRow),
    /// A trace span.
    Span(SpanRow),
    /// Insert or update a trace (same semantics as [`FlowStore::upsert_trace`]).
    Trace(TraceRow),
}

impl TelemetryRow {
    fn flow_id(&self) -> Option<&str> {
        match self {
            TelemetryRow::Transaction(r) => Some(&r.flow_id),
            TelemetryRow::VertexBuild(r) => Some(&r.flow_id),
            TelemetryRow::Span(_) | TelemetryRow::Trace(_) => None,
        }
    }
}

/// Retention limits applied by [`FlowStore::prune_telemetry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionLimits {
    /// Transactions kept per flow (newest first).
    pub max_transactions: i64,
    /// Vertex builds kept overall.
    pub max_vertex_builds: i64,
    /// Vertex builds kept per vertex of a flow.
    pub max_vertex_builds_per_vertex: i64,
}

/// Counters of the writer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TelemetryStats {
    /// Rows stored.
    pub flushed: u64,
    /// Rows dropped because the queue was full.
    pub dropped: u64,
    /// Batches that failed (their rows were retried).
    pub failed_batches: u64,
    /// Rows waiting in the queue.
    pub queued: u64,
}

// ---- payload bounding ------------------------------------------------------------------------------

/// A bounded copy of `v`: strings over `max_len` characters are cut to `max_len` characters plus `...`;
/// arrays over `max_items` keep their first `max_items` (bounded) items plus the string
/// `"... [truncated N items]"`; objects keep every key with bounded values. `None` limits nothing.
pub fn bound_value(v: &Value, max_len: Option<usize>, max_items: Option<usize>) -> Value {
    match v {
        Value::String(s) => Value::String(bound_str(s, max_len)),
        Value::Array(a) => match max_items {
            Some(n) if a.len() > n => {
                let mut out: Vec<Value> = a[..n].iter().map(|x| bound_value(x, max_len, max_items)).collect();
                out.push(Value::String(bound_str(&format!("... [truncated {} items]", a.len() - n), max_len)));
                Value::Array(out)
            }
            _ => Value::Array(a.iter().map(|x| bound_value(x, max_len, max_items)).collect()),
        },
        Value::Object(m) => Value::Object(bound_map(m, max_len, max_items)),
        other => other.clone(),
    }
}

fn bound_map(m: &Map<String, Value>, max_len: Option<usize>, max_items: Option<usize>) -> Map<String, Value> {
    m.iter().map(|(k, v)| (k.clone(), bound_value(v, max_len, max_items))).collect()
}

/// `s` cut to `max_len` characters plus `...` when longer.
pub fn bound_str(s: &str, max_len: Option<usize>) -> String {
    match max_len {
        Some(n) => match s.char_indices().nth(n) {
            Some((cut, _)) => format!("{}...", &s[..cut]),
            None => s.to_owned(),
        },
        None => s.to_owned(),
    }
}

/// The JSON of `d` (as `serde_json::to_value` writes it) with every payload bounded, built from references
/// so that a large output is never copied whole.
pub fn bound_result_data(d: &ResultDataResponse, max_len: Option<usize>, max_items: Option<usize>) -> Value {
    let mut outputs = Map::new();
    for (name, o) in &d.outputs {
        let mut ov = Map::new();
        ov.insert("message".into(), bound_value(&o.message, max_len, max_items));
        ov.insert("type".into(), Value::String(bound_str(&o.kind, max_len)));
        outputs.insert(name.clone(), Value::Object(ov));
    }
    let mut m = Map::new();
    m.insert("results".into(), Value::Object(bound_map(&d.results, max_len, max_items)));
    m.insert("outputs".into(), Value::Object(outputs));
    m.insert("logs".into(), Value::Object(bound_map(&d.logs, max_len, max_items)));
    m.insert("message".into(), bound_value(&d.message, max_len, max_items));
    m.insert("artifacts".into(), Value::Object(bound_map(&d.artifacts, max_len, max_items)));
    m.insert("timedelta".into(), d.timedelta.map(Value::from).unwrap_or(Value::Null));
    m.insert("duration".into(), d.duration.as_deref().map(Value::from).unwrap_or(Value::Null));
    m.insert("used_frozen_result".into(), Value::Bool(d.used_frozen_result));
    m.insert("token_usage".into(), d.token_usage.as_ref().map(|u| bound_value(u, max_len, max_items)).unwrap_or(Value::Null));
    Value::Object(m)
}

// ---- the writer -------------------------------------------------------------------------------------

struct Queued {
    seq: u64,
    row: TelemetryRow,
}

#[derive(Default)]
struct Queue {
    rows: VecDeque<Queued>,
    /// Sequence number of the last enqueued row.
    last_seq: u64,
    dirty_tx_flows: HashSet<String>,
    dirty_vb_flows: HashSet<String>,
}

struct Shared {
    store: Arc<dyn FlowStore>,
    settings: TelemetrySettings,
    queue: Mutex<Queue>,
    /// Wakes the writer early: a full batch is waiting, a flush was requested, or shutdown.
    wake: Notify,
    /// Sequence number up to which every row was stored (or dropped).
    done: watch::Sender<u64>,
    shutdown: CancellationToken,
    flushed: AtomicU64,
    dropped: AtomicU64,
    failed_batches: AtomicU64,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

/// Handle to the background writer (cheap to clone). Create with [`TelemetryWriter::start`].
#[derive(Clone)]
pub struct TelemetryWriter(Arc<Shared>);

impl std::fmt::Debug for TelemetryWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryWriter").field("stats", &self.stats()).finish_non_exhaustive()
    }
}

impl TelemetryWriter {
    /// Start the writer and the retention sweeper on the current tokio runtime.
    pub fn start(store: Arc<dyn FlowStore>, settings: TelemetrySettings) -> Self {
        let shared = Arc::new(Shared {
            store,
            settings,
            queue: Mutex::new(Queue::default()),
            wake: Notify::new(),
            done: watch::channel(0).0,
            shutdown: CancellationToken::new(),
            flushed: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            failed_batches: AtomicU64::new(0),
            tasks: Mutex::new(vec![]),
        });
        let writer = tokio::spawn(run_writer(shared.clone()));
        let sweeper = tokio::spawn(run_sweeper(shared.clone()));
        if let Ok(mut t) = shared.tasks.lock() {
            t.push(writer);
            t.push(sweeper);
        }
        Self(shared)
    }

    /// The settings the writer runs with.
    pub fn settings(&self) -> &TelemetrySettings {
        &self.0.settings
    }

    /// Queue a row (never waits on the database). When the queue is full the oldest row is dropped.
    pub fn enqueue(&self, row: TelemetryRow) {
        let s = &self.0;
        let wake = {
            let Ok(mut q) = s.queue.lock() else { return };
            let cap = s.settings.max_queue.max(1);
            while q.rows.len() >= cap {
                if q.rows.pop_front().is_none() {
                    break;
                }
                s.dropped.fetch_add(1, Ordering::Relaxed);
            }
            q.last_seq += 1;
            let seq = q.last_seq;
            q.rows.push_back(Queued { seq, row });
            q.rows.len() >= s.settings.batch_size.max(1)
        };
        if wake {
            s.wake.notify_one();
        }
    }

    /// Wait until every row queued before this call is stored (or dropped), at most `shutdown_drain`.
    /// Returns false on timeout (the writer keeps retrying a failing database in the background).
    pub async fn flush(&self) -> bool {
        let s = &self.0;
        let Ok(target) = s.queue.lock().map(|q| q.last_seq) else { return false };
        let mut rx = s.done.subscribe();
        if *rx.borrow() >= target {
            return true;
        }
        s.wake.notify_one();
        tokio::time::timeout(s.settings.shutdown_drain, rx.wait_for(|d| *d >= target)).await.is_ok_and(|r| r.is_ok())
    }

    /// Run one retention pass now over the flows written since the last pass (the sweeper does this every
    /// `cleanup_interval`). Flushes first so that the pass sees every queued row.
    pub async fn sweep(&self) -> StoreResult<()> {
        self.flush().await;
        sweep_once(&self.0).await
    }

    /// Counters.
    pub fn stats(&self) -> TelemetryStats {
        let s = &self.0;
        TelemetryStats {
            flushed: s.flushed.load(Ordering::Relaxed),
            dropped: s.dropped.load(Ordering::Relaxed),
            failed_batches: s.failed_batches.load(Ordering::Relaxed),
            queued: s.queue.lock().map(|q| q.rows.len() as u64).unwrap_or(0),
        }
    }

    /// Stop the sweeper and drain the queue into the database (bounded by `shutdown_drain`). Idempotent.
    pub async fn shutdown(&self) {
        let s = &self.0;
        s.shutdown.cancel();
        s.wake.notify_one();
        let tasks: Vec<_> = s.tasks.lock().map(|mut t| std::mem::take(&mut *t)).unwrap_or_default();
        for t in tasks {
            let abort = t.abort_handle();
            if tokio::time::timeout(s.settings.shutdown_drain, t).await.is_err() {
                abort.abort();
                let left = s.queue.lock().map(|q| q.rows.len()).unwrap_or(0);
                if left > 0 {
                    tracing::warn!("telemetry writer: shutdown drain exceeded {:?}; {left} rows were not stored", s.settings.shutdown_drain);
                }
            }
        }
    }
}

/// Take up to `n` rows from the front.
fn take_batch(s: &Shared, n: usize) -> Vec<Queued> {
    let Ok(mut q) = s.queue.lock() else { return vec![] };
    let n = n.min(q.rows.len());
    q.rows.drain(..n).collect()
}

/// Everything before the queue front has been handled (stored or dropped).
fn publish_done(s: &Shared) {
    let done = match s.queue.lock() {
        Ok(q) => q.rows.front().map(|r| r.seq - 1).unwrap_or(q.last_seq),
        Err(_) => return,
    };
    s.done.send_if_modified(|d| {
        if done > *d {
            *d = done;
            true
        } else {
            false
        }
    });
}

async fn run_writer(s: Arc<Shared>) {
    let batch_size = s.settings.batch_size.max(1);
    let mut failures: u32 = 0;
    loop {
        let stopping = s.shutdown.is_cancelled();
        let batch = take_batch(&s, batch_size);
        if batch.is_empty() {
            publish_done(&s);
            if stopping {
                return;
            }
            tokio::select! {
                _ = s.wake.notified() => {}
                _ = tokio::time::sleep(s.settings.flush_interval) => {}
                _ = s.shutdown.cancelled() => {}
            }
            continue;
        }
        let rows: Vec<TelemetryRow> = batch.iter().map(|q| q.row.clone()).collect();
        match s.store.write_telemetry(&rows).await {
            Ok(()) => {
                failures = 0;
                s.flushed.fetch_add(rows.len() as u64, Ordering::Relaxed);
                if let Ok(mut q) = s.queue.lock() {
                    for r in &rows {
                        match r {
                            TelemetryRow::Transaction(_) => {
                                q.dirty_tx_flows.insert(r.flow_id().unwrap_or_default().to_owned());
                            }
                            TelemetryRow::VertexBuild(_) => {
                                q.dirty_vb_flows.insert(r.flow_id().unwrap_or_default().to_owned());
                            }
                            _ => {}
                        }
                    }
                }
                publish_done(&s);
            }
            Err(e) => {
                s.failed_batches.fetch_add(1, Ordering::Relaxed);
                failures += 1;
                tracing::warn!("telemetry writer: batch of {} rows failed ({e}); will retry", rows.len());
                if let Ok(mut q) = s.queue.lock() {
                    for r in batch.into_iter().rev() {
                        q.rows.push_front(r);
                    }
                }
                if stopping {
                    // shutdown: one retry pass at most, then give up on the rest
                    if failures > 1 {
                        return;
                    }
                    continue;
                }
                let backoff = Duration::from_secs_f64((0.5 * f64::from(2u32.pow(failures.min(6)))).min(30.0));
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = s.shutdown.cancelled() => {}
                }
            }
        }
    }
}

async fn run_sweeper(s: Arc<Shared>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(s.settings.cleanup_interval) => {}
            _ = s.shutdown.cancelled() => return,
        }
        if let Err(e) = sweep_once(&s).await {
            tracing::warn!("telemetry writer: retention sweep failed: {e}");
        }
    }
}

async fn sweep_once(s: &Shared) -> StoreResult<()> {
    let (tx_flows, vb_flows) = match s.queue.lock() {
        Ok(mut q) => (std::mem::take(&mut q.dirty_tx_flows), std::mem::take(&mut q.dirty_vb_flows)),
        Err(_) => return Ok(()),
    };
    let st = &s.settings;
    let limits = RetentionLimits { max_transactions: st.max_transactions_to_keep, max_vertex_builds: st.max_vertex_builds_to_keep, max_vertex_builds_per_vertex: st.max_vertex_builds_per_vertex };
    let mut tx: Vec<String> = tx_flows.iter().cloned().collect();
    let mut vb: Vec<String> = vb_flows.iter().cloned().collect();
    tx.sort();
    vb.sort();
    let res = s.store.prune_telemetry(&tx, &vb, &limits).await;
    if res.is_err() {
        // retry these flows on the next pass
        if let Ok(mut q) = s.queue.lock() {
            q.dirty_tx_flows.extend(tx_flows);
            q.dirty_vb_flows.extend(vb_flows);
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use weftra_core::events::OutputValue;
    use serde_json::json;

    #[test]
    fn strings_are_cut_by_characters_with_an_ellipsis() {
        assert_eq!(bound_str("abcdef", Some(3)), "abc...");
        assert_eq!(bound_str("abc", Some(3)), "abc");
        assert_eq!(bound_str("éèêë", Some(2)), "éè...", "multi-byte characters never split");
        assert_eq!(bound_str("abc", None), "abc");
    }

    #[test]
    fn arrays_keep_their_first_items_and_a_marker_objects_keep_every_key() {
        let x = "x".repeat(40);
        let v = json!({"docs": [1, 2, 3, 4, 5], "text": x, "nested": {"a": ["y", "z".repeat(31)]}, "n": 1.5, "b": true, "z": null});
        let b = bound_value(&v, Some(30), Some(2));
        let cut = |c: &str| format!("{}...", c.repeat(30));
        assert_eq!(b, json!({"docs": [1, 2, "... [truncated 3 items]"], "text": cut("x"), "nested": {"a": ["y", cut("z")]}, "n": 1.5, "b": true, "z": null}));
        // like Langflow, the marker is itself a bounded string
        assert_eq!(bound_value(&json!([1, 2, 3]), Some(3), Some(1)), json!([1, "......"]));
        let wide: Map<String, Value> = (0..2000).map(|i| (format!("k{i}"), json!(i))).collect();
        assert_eq!(bound_value(&Value::Object(wide), Some(10), Some(10)).as_object().unwrap().len(), 2000, "dicts are not limited");
        assert_eq!(bound_value(&v, None, None), v);
    }

    fn tx(i: usize, flow: &str) -> TelemetryRow {
        TelemetryRow::Transaction(TransactionRow { id: format!("{flow}-{i}"), timestamp: format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60), vertex_id: "v".into(), target_id: None, inputs: None, outputs: None, status: "success".into(), error: None, flow_id: flow.into(), session_id: None })
    }

    async fn store() -> Arc<dyn FlowStore> {
        Arc::new(crate::sqlite::SqliteStore::open(&crate::config::DatabaseLocation::Memory).await.unwrap())
    }

    fn slow() -> TelemetrySettings {
        // a long interval: rows only reach the database through a full batch, a flush or shutdown
        TelemetrySettings { flush_interval: Duration::from_secs(3600), cleanup_interval: Duration::from_secs(3600), ..TelemetrySettings::default() }
    }

    #[tokio::test]
    async fn rows_wait_in_the_queue_until_a_flush_then_land_in_one_batch() {
        let st = store().await;
        let w = TelemetryWriter::start(st.clone(), slow());
        // let the writer find its queue empty and go to sleep
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
        for i in 0..5 {
            w.enqueue(tx(i, "f"));
        }
        tokio::task::yield_now().await;
        assert_eq!(st.list_transactions("f", 0, 100).await.unwrap().1, 0, "not written per row");
        assert!(w.flush().await);
        assert_eq!(st.list_transactions("f", 0, 100).await.unwrap().1, 5);
        assert_eq!(w.stats(), TelemetryStats { flushed: 5, dropped: 0, failed_batches: 0, queued: 0 });
        assert!(w.flush().await, "an empty flush returns at once");
    }

    #[tokio::test]
    async fn a_full_batch_is_written_without_a_flush_and_the_interval_bounds_the_wait() {
        let st = store().await;
        let w = TelemetryWriter::start(st.clone(), TelemetrySettings { batch_size: 3, ..slow() });
        for i in 0..3 {
            w.enqueue(tx(i, "f"));
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while st.list_transactions("f", 0, 100).await.unwrap().1 < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a full batch wakes the writer");
        let quick = TelemetryWriter::start(st.clone(), TelemetrySettings { flush_interval: Duration::from_millis(20), ..slow() });
        quick.enqueue(tx(0, "g"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while st.list_transactions("g", 0, 100).await.unwrap().1 < 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a partial batch is written within the flush interval");
    }

    #[tokio::test]
    async fn a_full_queue_drops_its_oldest_rows_and_counts_them() {
        let st = store().await;
        let w = TelemetryWriter::start(st.clone(), TelemetrySettings { max_queue: 3, batch_size: 100, ..slow() });
        for i in 0..5 {
            w.enqueue(tx(i, "f"));
        }
        assert_eq!(w.stats().dropped, 2);
        assert!(w.flush().await);
        let (rows, total) = st.list_transactions("f", 0, 100).await.unwrap();
        assert_eq!(total, 3);
        assert!(rows.iter().all(|r| r.id != "f-0" && r.id != "f-1"), "the oldest were dropped");
    }

    #[tokio::test]
    async fn shutdown_drains_the_queue_and_sweep_applies_retention() {
        let st = store().await;
        let w = TelemetryWriter::start(st.clone(), TelemetrySettings { max_transactions_to_keep: 2, ..slow() });
        for i in 0..4 {
            w.enqueue(tx(i, "f"));
        }
        w.sweep().await.unwrap();
        let (rows, total) = st.list_transactions("f", 0, 100).await.unwrap();
        assert_eq!((total, rows[0].id.as_str(), rows[1].id.as_str()), (2, "f-3", "f-2"), "newest rows kept");
        for i in 4..7 {
            w.enqueue(tx(i, "g"));
        }
        w.shutdown().await;
        assert_eq!(st.list_transactions("g", 0, 100).await.unwrap().1, 3);
        w.shutdown().await;
    }

    #[test]
    fn bounded_result_data_matches_serde_without_limits() {
        let mut d = ResultDataResponse::default();
        d.results.insert("text".into(), json!({"text": "hello", "items": [1, 2, 3]}));
        d.outputs.insert("text".into(), OutputValue { message: json!("hello"), kind: "text".into() });
        d.logs.insert("text".into(), json!([]));
        d.message = json!({"x": 1});
        d.artifacts.insert("text".into(), json!({"repr": "hello", "raw": "hello", "type": "text"}));
        d.timedelta = Some(0.25);
        d.duration = Some("250 ms".into());
        d.token_usage = Some(json!({"total_tokens": 3}));
        assert_eq!(bound_result_data(&d, None, None), serde_json::to_value(&d).unwrap(), "same shape as the serde output (keep in sync with ResultDataResponse)");
        let docs: Vec<Value> = (0..10_000).map(|i| json!({"text": "y".repeat(10_000), "id": i})).collect();
        d.results.insert("dataframe".into(), Value::Array(docs));
        let b = bound_result_data(&d, Some(6000), Some(1000));
        let rows = b["results"]["dataframe"].as_array().unwrap();
        assert_eq!(rows.len(), 1001);
        assert_eq!(rows[0]["text"].as_str().unwrap().len(), 6003);
        assert_eq!(rows[1000], json!("... [truncated 9000 items]"));
    }
}
