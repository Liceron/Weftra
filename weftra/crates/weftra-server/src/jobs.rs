//! Event logs and the job registry behind build jobs, background workflows and streamed runs.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::http::StatusCode;
use dashmap::DashMap;
use futures::Stream;
use weftra_core::events::{BuildEvent, EventSink};
use weftra_core::engine::RunResponse;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Final result of a run, set before the log is finished.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    /// `/run` response when the run succeeded.
    pub response: Option<RunResponse>,
    /// Failure status and message.
    pub error: Option<(StatusCode, String)>,
    /// The run was cancelled.
    pub cancelled: bool,
    /// Vertices that failed in an editor build `(id, message)`.
    pub failed_vertices: Vec<(String, String)>,
    /// The run paused for human input (the job is `suspended`; see `POST /api/v2/workflows/{id}/resume`).
    pub paused: Option<weftra_core::hitl::PauseRequest>,
}

/// Append-only event log that any number of readers can follow from any position.
pub struct EventLog {
    record: bool,
    events: Mutex<Vec<BuildEvent>>,
    saw_end: AtomicBool,
    saw_error: AtomicBool,
    done: AtomicBool,
    notify: Notify,
    outcome: Mutex<Option<Outcome>>,
}

impl EventLog {
    /// A log; with `record = false` events are only inspected (sync runs keep no history).
    pub fn new(record: bool) -> Arc<Self> {
        Arc::new(Self {
            record,
            events: Mutex::new(Vec::new()),
            saw_end: AtomicBool::new(false),
            saw_error: AtomicBool::new(false),
            done: AtomicBool::new(false),
            notify: Notify::new(),
            outcome: Mutex::new(None),
        })
    }
    /// Append an event.
    pub fn push(&self, ev: BuildEvent) {
        match &ev {
            BuildEvent::End { .. } => self.saw_end.store(true, Ordering::SeqCst),
            BuildEvent::Error(_) => self.saw_error.store(true, Ordering::SeqCst),
            _ => {}
        }
        if self.record {
            lock(&self.events).push(ev);
        }
        self.notify.notify_waiters();
    }
    /// True once a terminal `end` event was pushed.
    pub fn saw_end(&self) -> bool {
        self.saw_end.load(Ordering::SeqCst)
    }
    /// True once an `error` event was pushed.
    pub fn saw_error(&self) -> bool {
        self.saw_error.load(Ordering::SeqCst)
    }
    /// Record the outcome and close the log.
    pub fn finish(&self, outcome: Outcome) {
        *lock(&self.outcome) = Some(outcome);
        self.done.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
    /// True when the run is over.
    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }
    /// The outcome, once finished.
    pub fn outcome(&self) -> Option<Outcome> {
        lock(&self.outcome).clone()
    }
    /// Number of recorded events.
    pub fn len(&self) -> usize {
        lock(&self.events).len()
    }
    /// True when no event was recorded.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Snapshot of the events from `from` on.
    pub fn since(&self, from: usize) -> Vec<BuildEvent> {
        lock(&self.events).iter().skip(from).cloned().collect()
    }
    /// Wait until the log is finished.
    pub async fn wait_done(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_done() {
                return;
            }
            notified.await;
        }
    }
    /// Wait until there is an event at `from` or the log is finished.
    pub async fn wait_for(&self, from: usize) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.len() > from || self.is_done() {
                return;
            }
            notified.await;
        }
    }
    /// Follow the log from `from` until it is finished and drained.
    pub fn stream(self: Arc<Self>, from: usize) -> impl Stream<Item = BuildEvent> + Send + 'static {
        futures::stream::unfold((self, from), |(log, i)| async move {
            loop {
                let waiter = log.clone();
                let notified = waiter.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let next = lock(&log.events).get(i).cloned();
                if let Some(ev) = next {
                    return Some((ev, (log, i + 1)));
                }
                if log.is_done() {
                    return None;
                }
                notified.await;
            }
        })
    }
}

impl EventSink for EventLog {
    fn send(&self, event: BuildEvent) {
        self.push(event);
    }
}

/// What a job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    /// Editor build.
    Build,
    /// `/api/v2/workflows` run.
    Workflow,
}

/// Job status (the v2 workflow status vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    /// Accepted, not started.
    Queued,
    /// Running.
    InProgress,
    /// Finished successfully.
    Completed,
    /// Failed.
    Failed,
    /// Cancelled.
    Cancelled,
    /// Paused for human input (resumable).
    Suspended,
    /// A suspended job expired.
    TimedOut,
}

impl JobStatus {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::InProgress => "in_progress",
            JobStatus::Completed => "completed",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
            JobStatus::Suspended => "suspended",
            JobStatus::TimedOut => "timed_out",
        }
    }
    /// True for terminal states.
    pub fn is_final(self) -> bool {
        matches!(self, JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled | JobStatus::TimedOut)
    }
    /// True while the run executes (queued or in progress).
    pub fn is_running(self) -> bool {
        matches!(self, JobStatus::Queued | JobStatus::InProgress)
    }
}

/// How a job was started; kept with a suspended job so a resume finishes it the same way.
#[derive(Debug, Clone, Default)]
pub struct JobMeta {
    /// `sync`, `stream`, `background` (v2), `run`, `build`, `webhook`, ...
    pub mode: String,
    /// v2 `output_ids` filter.
    pub only: Vec<String>,
    /// The original input text (echoed in the v2 response).
    pub input_value: String,
    /// The job has a durable `job` row (stream / background v2 runs, or any job after a pause).
    pub durable: bool,
}

/// One job.
pub struct Job {
    /// Job id (UUID).
    pub id: String,
    /// Flow being run.
    pub flow_id: String,
    /// Owner of the run (the flow owner); only this user can read or stop the job.
    pub user_id: String,
    /// Session used.
    pub session_id: String,
    /// Kind.
    pub kind: JobKind,
    /// Creation time (RFC 3339).
    pub created: String,
    /// Cancels the run.
    pub cancel: CancellationToken,
    /// Event log.
    pub log: Arc<EventLog>,
    /// Polling-delivery cursor.
    pub poll_cursor: AtomicUsize,
    /// Number of events stored before this log started (a resumed job continues its numbering).
    pub seq_base: u64,
    /// How the job was started.
    pub meta: Mutex<JobMeta>,
    status: Mutex<JobStatus>,
    created_at: std::time::Instant,
}

impl Job {
    #[allow(clippy::too_many_arguments)]
    fn make(id: String, flow_id: &str, user_id: &str, session_id: &str, kind: JobKind, created: String, record: bool, seq_base: u64) -> Arc<Self> {
        let mode = if kind == JobKind::Build { "build" } else { "run" };
        Arc::new(Self {
            id,
            flow_id: flow_id.to_owned(),
            user_id: user_id.to_owned(),
            session_id: session_id.to_owned(),
            kind,
            created,
            cancel: CancellationToken::new(),
            log: EventLog::new(record),
            poll_cursor: AtomicUsize::new(0),
            seq_base,
            meta: Mutex::new(JobMeta { mode: mode.into(), ..JobMeta::default() }),
            status: Mutex::new(JobStatus::Queued),
            created_at: std::time::Instant::now(),
        })
    }
    /// A queued job with a recording log.
    pub fn new(flow_id: &str, user_id: &str, session_id: &str, kind: JobKind) -> Arc<Self> {
        Self::make(uuid::Uuid::new_v4().to_string(), flow_id, user_id, session_id, kind, now(), true, 0)
    }
    /// A job whose events are not kept (synchronous runs).
    pub fn new_unrecorded(flow_id: &str, user_id: &str, session_id: &str) -> Arc<Self> {
        Self::make(uuid::Uuid::new_v4().to_string(), flow_id, user_id, session_id, JobKind::Workflow, now(), false, 0)
    }
    /// The continuation of a suspended job: same id and creation time, a fresh recording log whose events
    /// are numbered after the `seq_base` events stored before the pause.
    #[allow(clippy::too_many_arguments)]
    pub fn resumed(id: &str, flow_id: &str, user_id: &str, session_id: &str, kind: JobKind, created: &str, seq_base: u64, meta: JobMeta) -> Arc<Self> {
        let j = Self::make(id.to_owned(), flow_id, user_id, session_id, kind, created.to_owned(), true, seq_base);
        *lock(&j.meta) = meta;
        j
    }
    /// A copy of the start information.
    pub fn meta(&self) -> JobMeta {
        lock(&self.meta).clone()
    }
    /// Update the start information.
    pub fn set_meta(&self, f: impl FnOnce(&mut JobMeta)) {
        f(&mut lock(&self.meta));
    }
    /// Current status.
    pub fn status(&self) -> JobStatus {
        *lock(&self.status)
    }
    /// Set the status.
    pub fn set_status(&self, s: JobStatus) {
        *lock(&self.status) = s;
    }
}

/// Registry of live and recently finished jobs.
#[derive(Default)]
pub struct JobRegistry {
    jobs: DashMap<String, Arc<Job>>,
    dedupe: DashMap<String, String>,
}

const MAX_JOBS: usize = 500;

impl JobRegistry {
    /// Register a job, evicting the oldest finished jobs when the registry is full.
    pub fn insert(&self, job: Arc<Job>) {
        if self.jobs.len() >= MAX_JOBS {
            // suspended jobs live on in the database: their in-memory log may go
            let mut finished: Vec<(std::time::Instant, String)> = self.jobs.iter().filter(|j| !j.status().is_running()).map(|j| (j.created_at, j.id.clone())).collect();
            finished.sort();
            for (_, id) in finished.into_iter().take(self.jobs.len() - MAX_JOBS + 1) {
                self.jobs.remove(&id);
            }
        }
        self.jobs.insert(job.id.clone(), job);
    }
    /// A job by id (any owner; internal use).
    pub fn get(&self, id: &str) -> Option<Arc<Job>> {
        self.jobs.get(id).map(|j| j.clone())
    }
    /// A job by id when it belongs to `user_id` (a foreign job looks missing).
    pub fn get_owned(&self, id: &str, user_id: &str) -> Option<Arc<Job>> {
        self.get(id).filter(|j| j.user_id == user_id)
    }
    /// The job `user_id` registered under an idempotency key.
    pub fn by_idempotency_key(&self, user_id: &str, key: &str) -> Option<Arc<Job>> {
        self.dedupe.get(&format!("{user_id}\u{0}{key}")).and_then(|id| self.get_owned(&id, user_id))
    }
    /// Remember an idempotency key (scoped to the job owner).
    pub fn remember_key(&self, key: &str, job: &Job) {
        self.dedupe.insert(format!("{}\u{0}{key}", job.user_id), job.id.clone());
    }
    /// Jobs of `user_id` that have not finished.
    pub fn pending(&self, user_id: &str) -> Vec<Arc<Job>> {
        self.jobs.iter().filter(|j| j.user_id == user_id && !j.status().is_final()).map(|j| j.clone()).collect()
    }
    /// Number of jobs that have not finished (all owners).
    pub fn active_count(&self) -> usize {
        self.jobs.iter().filter(|j| !j.status().is_final()).count()
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    #[tokio::test]
    async fn stream_replays_and_follows_until_finished() {
        let log = EventLog::new(true);
        log.push(BuildEvent::BuildEnd {});
        let l2 = log.clone();
        let reader = tokio::spawn(async move { l2.stream(0).map(|e| e.name()).collect::<Vec<_>>().await });
        tokio::task::yield_now().await;
        log.push(BuildEvent::End { build_duration: None });
        log.finish(Outcome::default());
        assert_eq!(reader.await.unwrap(), vec!["build_end", "end"]);
        // a late reader still sees everything, one from the middle sees the tail
        assert_eq!(log.clone().stream(0).count().await, 2);
        assert_eq!(log.clone().stream(1).count().await, 1);
        assert!(log.saw_end() && log.is_done());
    }

    #[tokio::test]
    async fn non_recording_log_keeps_no_events_but_tracks_flags() {
        let log = EventLog::new(false);
        log.push(BuildEvent::Error(serde_json::json!({"error": "x"})));
        assert!(log.saw_error() && log.is_empty());
        let w = log.clone();
        let t = tokio::spawn(async move { w.wait_done().await });
        log.finish(Outcome::default());
        t.await.unwrap();
    }

    #[test]
    fn registry_evicts_finished_jobs_only() {
        let reg = JobRegistry::default();
        let live = Job::new("f", "u", "s", JobKind::Build);
        live.set_status(JobStatus::InProgress);
        reg.insert(live.clone());
        for _ in 0..MAX_JOBS + 5 {
            let j = Job::new("f", "u", "s", JobKind::Build);
            j.set_status(JobStatus::Completed);
            reg.insert(j);
        }
        assert!(reg.get(&live.id).is_some());
        assert!(reg.jobs.len() <= MAX_JOBS + 1);
        reg.remember_key("k", &live);
        assert_eq!(reg.by_idempotency_key("u", "k").unwrap().id, live.id);
        assert!(reg.by_idempotency_key("other", "k").is_none(), "idempotency keys are per owner");
        assert!(reg.get_owned(&live.id, "other").is_none());
        assert_eq!(reg.pending("u").len(), 1);
        assert!(reg.pending("other").is_empty());
        assert_eq!(reg.active_count(), 1);
    }
}
