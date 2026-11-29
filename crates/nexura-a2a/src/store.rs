//! Task storage for the A2A server.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nexura_agents::RunInterruption;
use parking_lot::Mutex;

use crate::protocol::{Task, TaskState};

/// A stored task plus the paused run it waits on (when `input-required`).
#[derive(Debug, Clone)]
pub struct TaskRecord {
    /// The protocol task.
    pub task: Task,
    /// The paused run's interruption, kept while the task is `input-required`.
    pub interruption: Option<RunInterruption>,
}

/// Filter for [`TaskStore::list`].
#[derive(Debug, Clone, Default)]
pub struct TaskFilter {
    /// Only tasks of this context.
    pub context_id: Option<String>,
    /// Only tasks in this state.
    pub state: Option<TaskState>,
}

/// Store failures.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum StoreError {
    /// Every slot is held by a running task; no new task can be admitted.
    #[error("task store is full of running tasks")]
    Full,
    /// Backend failure (message has no secrets).
    #[error("task store failure: {0}")]
    Backend(String),
}

/// Persistence for tasks. Implementations must be safe to call concurrently; the server
/// serializes its own read-modify-write sequences.
#[async_trait]
pub trait TaskStore: Send + Sync {
    /// Fetch a task (touching it for LRU purposes).
    async fn get(&self, id: &str) -> Result<Option<TaskRecord>, StoreError>;
    /// Insert or replace a task. A new id may fail with [`StoreError::Full`].
    async fn put(&self, record: TaskRecord) -> Result<(), StoreError>;
    /// Remove a task.
    async fn delete(&self, id: &str) -> Result<(), StoreError>;
    /// Matching tasks, newest status timestamp first.
    async fn list(&self, filter: &TaskFilter) -> Result<Vec<TaskRecord>, StoreError>;
}

struct Entry {
    record: TaskRecord,
    touched: Instant,
    seq: u64,
}

struct Inner {
    map: HashMap<String, Entry>,
    seq: u64,
}

/// Bounded in-memory store: least recently used tasks are evicted when full and idle tasks
/// expire after `ttl`. Tasks that are `submitted` or `working` are never evicted; when every
/// slot is running, new tasks are refused with [`StoreError::Full`].
pub struct InMemoryTaskStore {
    max_tasks: usize,
    ttl: Duration,
    inner: Mutex<Inner>,
}

impl InMemoryTaskStore {
    /// A store holding at most `max_tasks` tasks that idle for at most `ttl`.
    pub fn new(max_tasks: usize, ttl: Duration) -> Self {
        Self { max_tasks: max_tasks.max(1), ttl, inner: Mutex::new(Inner { map: HashMap::new(), seq: 0 }) }
    }
}

impl Default for InMemoryTaskStore {
    fn default() -> Self {
        Self::new(1000, Duration::from_secs(3600))
    }
}

fn running(r: &TaskRecord) -> bool {
    matches!(r.task.status.state, TaskState::Submitted | TaskState::Working)
}

impl Inner {
    fn purge(&mut self, ttl: Duration) {
        let now = Instant::now();
        self.map.retain(|_, e| running(&e.record) || now.duration_since(e.touched) <= ttl);
    }
}

#[async_trait]
impl TaskStore for InMemoryTaskStore {
    async fn get(&self, id: &str) -> Result<Option<TaskRecord>, StoreError> {
        let mut g = self.inner.lock();
        g.purge(self.ttl);
        g.seq += 1;
        let seq = g.seq;
        Ok(g.map.get_mut(id).map(|e| {
            e.touched = Instant::now();
            e.seq = seq;
            e.record.clone()
        }))
    }

    async fn put(&self, record: TaskRecord) -> Result<(), StoreError> {
        let mut g = self.inner.lock();
        g.purge(self.ttl);
        g.seq += 1;
        let seq = g.seq;
        let id = record.task.id.clone();
        if !g.map.contains_key(&id) {
            while g.map.len() >= self.max_tasks {
                let victim = g.map.iter().filter(|(_, e)| !running(&e.record)).min_by_key(|(_, e)| e.seq).map(|(k, _)| k.clone());
                match victim {
                    Some(k) => {
                        g.map.remove(&k);
                    }
                    None => return Err(StoreError::Full),
                }
            }
        }
        g.map.insert(id, Entry { record, touched: Instant::now(), seq });
        Ok(())
    }

    async fn delete(&self, id: &str) -> Result<(), StoreError> {
        self.inner.lock().map.remove(id);
        Ok(())
    }

    async fn list(&self, filter: &TaskFilter) -> Result<Vec<TaskRecord>, StoreError> {
        let mut g = self.inner.lock();
        g.purge(self.ttl);
        let mut out: Vec<(u64, TaskRecord)> = g
            .map
            .values()
            .filter(|e| filter.context_id.as_ref().is_none_or(|c| *c == e.record.task.context_id))
            .filter(|e| filter.state.is_none_or(|s| s == e.record.task.status.state))
            .map(|e| (e.seq, e.record.clone()))
            .collect();
        // ISO timestamps with fixed millisecond precision sort lexicographically; ties by recency.
        out.sort_by(|a, b| (&b.1.task.status.timestamp, b.0).cmp(&(&a.1.task.status.timestamp, a.0)));
        Ok(out.into_iter().map(|(_, r)| r).collect())
    }
}
