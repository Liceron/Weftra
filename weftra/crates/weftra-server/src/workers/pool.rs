//! A small pool of worker processes speaking the component worker protocol.
//!
//! Processes start lazily (the first is started at server startup to validate the worker), at most `size`
//! run at once, and each handles one request at a time. A process that times out, breaks the protocol,
//! exits or whose request future is dropped (engine timeout, cancelled run) is killed; the next request
//! starts a fresh one. Idle processes found dead are replaced. stderr lines go to the log (and the last
//! lines are attached to crash errors). [`WorkerPool::shutdown`] kills every process; dropping the pool
//! does the same (`kill_on_drop`), and workers exit on their own when their stdin closes.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Semaphore;

use super::protocol::PROTOCOL_VERSION;

/// Largest response line accepted from a worker.
pub const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;
/// stderr lines kept per process for crash reports.
const STDERR_TAIL: usize = 40;

/// How to start a worker process.
#[derive(Debug, Clone)]
pub struct WorkerSpec {
    /// Name used in logs and errors.
    pub name: String,
    /// Program.
    pub program: String,
    /// Arguments.
    pub args: Vec<String>,
    /// Startup (`hello`) timeout.
    pub hello_timeout: Duration,
}

/// Why a worker call failed.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkerError {
    /// The process could not be started.
    Spawn(String),
    /// The worker answered `ok: false`.
    Remote {
        /// Error message.
        error: String,
        /// Traceback text (may be empty).
        traceback: String,
    },
    /// No answer in time (the process was killed).
    Timeout(Duration),
    /// The process exited or closed its pipes mid-request.
    Exited {
        /// Exit status description.
        status: String,
        /// Last stderr lines.
        stderr: String,
    },
    /// Malformed or unexpected response (the process was killed).
    Protocol(String),
    /// The pool was shut down.
    Closed,
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkerError::Spawn(e) => write!(f, "cannot start the component worker: {e}"),
            WorkerError::Remote { error, .. } => f.write_str(error),
            WorkerError::Timeout(d) => write!(f, "the component worker did not answer within {}s and was restarted", d.as_secs_f64()),
            WorkerError::Exited { status, .. } => write!(f, "the component worker exited during the request ({status}) and will be restarted"),
            WorkerError::Protocol(e) => write!(f, "component worker protocol error: {e}"),
            WorkerError::Closed => f.write_str("the component worker pool is shut down"),
        }
    }
}

impl WorkerError {
    /// Traceback / stderr text to show next to the message.
    pub fn traceback(&self) -> &str {
        match self {
            WorkerError::Remote { traceback, .. } => traceback,
            WorkerError::Exited { stderr, .. } => stderr,
            _ => "",
        }
    }
}

struct Proc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

impl Proc {
    fn tail(&self) -> String {
        self.stderr_tail.lock().map(|t| t.iter().cloned().collect::<Vec<_>>().join("\n")).unwrap_or_default()
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn exit_status(&mut self) -> String {
        match tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await {
            Ok(Ok(s)) => s.to_string(),
            _ => "pipes closed".into(),
        }
    }

    /// Write one request line and read lines until the response with `id`.
    async fn roundtrip(&mut self, id: u64, line: &str) -> Result<Map<String, Value>, WorkerError> {
        let io_err = |e: std::io::Error| WorkerError::Protocol(format!("pipe error: {e}"));
        if let Err(e) = async {
            self.stdin.write_all(line.as_bytes()).await?;
            self.stdin.write_all(b"\n").await?;
            self.stdin.flush().await
        }
        .await
        {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                return Err(WorkerError::Exited { status: self.exit_status().await, stderr: self.tail() });
            }
            return Err(io_err(e));
        }
        loop {
            let mut buf = Vec::new();
            let n = (&mut self.stdout).take(MAX_LINE_BYTES as u64 + 1).read_until(b'\n', &mut buf).await.map_err(io_err)?;
            if n == 0 {
                return Err(WorkerError::Exited { status: self.exit_status().await, stderr: self.tail() });
            }
            if buf.len() > MAX_LINE_BYTES {
                return Err(WorkerError::Protocol(format!("response line exceeds {MAX_LINE_BYTES} bytes")));
            }
            let text = String::from_utf8_lossy(&buf);
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(text) {
                Ok(Value::Object(m)) if m.get("id").and_then(Value::as_u64) == Some(id) => return Ok(m),
                Ok(Value::Object(m)) if m.get("id").is_some_and(|v| !v.is_null()) => {
                    return Err(WorkerError::Protocol(format!("response id {} does not match request id {id}", m["id"])));
                }
                // noise on stdout (or an id-less error line) is skipped
                _ => tracing::debug!("component worker wrote a non-protocol line on stdout ({} bytes)", text.len()),
            }
        }
    }
}

/// Environment variables of the server that a worker must not inherit (the server's own secrets).
pub fn is_sensitive_env(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    (n.starts_with("WEFTRA_") || n.starts_with("NEXURA_FLOW_") || n.starts_with("LANGFLOW_")) && ["SECRET", "PASSWORD", "API_KEY", "DATABASE_URL", "TOKEN"].iter().any(|k| n.contains(k))
}

/// A pool of worker processes for one worker command.
pub struct WorkerPool {
    spec: WorkerSpec,
    size: usize,
    permits: Semaphore,
    idle: Mutex<Vec<Proc>>,
    next_id: AtomicU64,
    spawned: AtomicU64,
    closed: AtomicBool,
    hello: Mutex<Option<Map<String, Value>>>,
}

impl std::fmt::Debug for WorkerPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerPool").field("name", &self.spec.name).field("size", &self.size).finish_non_exhaustive()
    }
}

impl WorkerPool {
    /// A pool of at most `size` processes (none started yet).
    pub fn new(spec: WorkerSpec, size: usize) -> Arc<Self> {
        let size = size.max(1);
        Arc::new(Self {
            spec,
            size,
            permits: Semaphore::new(size),
            idle: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            spawned: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            hello: Mutex::new(None),
        })
    }

    /// Worker name.
    pub fn name(&self) -> &str {
        &self.spec.name
    }

    /// Maximum concurrent processes.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Processes started so far (restarts included).
    pub fn spawned(&self) -> u64 {
        self.spawned.load(Ordering::SeqCst)
    }

    /// The `hello` response of the last started process.
    pub fn hello_info(&self) -> Option<Map<String, Value>> {
        self.hello.lock().ok().and_then(|h| h.clone())
    }

    fn spawn(&self) -> Result<Proc, WorkerError> {
        let mut cmd = Command::new(&self.spec.program);
        cmd.args(&self.spec.args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
        for (k, _) in std::env::vars_os() {
            if k.to_str().is_some_and(is_sensitive_env) {
                cmd.env_remove(&k);
            }
        }
        let mut child = cmd.spawn().map_err(|e| WorkerError::Spawn(format!("{}: {e}", self.spec.program)))?;
        let stdin = child.stdin.take().ok_or_else(|| WorkerError::Spawn("no stdin pipe".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| WorkerError::Spawn("no stdout pipe".into()))?;
        let stderr = child.stderr.take();
        let tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL)));
        if let Some(stderr) = stderr {
            let (tail, name, pid) = (tail.clone(), self.spec.name.clone(), child.id().unwrap_or(0));
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let line: String = line.chars().take(4000).collect();
                    tracing::info!(target: "weftra_server::workers", worker = %name, pid, "{line}");
                    if let Ok(mut t) = tail.lock() {
                        if t.len() == STDERR_TAIL {
                            t.pop_front();
                        }
                        t.push_back(line);
                    }
                }
            });
        }
        self.spawned.fetch_add(1, Ordering::SeqCst);
        tracing::debug!(worker = %self.spec.name, pid = child.id().unwrap_or(0), "component worker started");
        Ok(Proc { child, stdin, stdout: BufReader::new(stdout), stderr_tail: tail })
    }

    /// Start a process and check its `hello` (protocol version).
    async fn spawn_ready(&self) -> Result<Proc, WorkerError> {
        let mut p = self.spawn()?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let line = serde_json::json!({"id": id, "op": "hello", "protocol": PROTOCOL_VERSION}).to_string();
        let resp = match tokio::time::timeout(self.spec.hello_timeout, p.roundtrip(id, &line)).await {
            Ok(r) => r?,
            Err(_) => return Err(WorkerError::Timeout(self.spec.hello_timeout)),
        };
        let resp = into_result(resp)?;
        match resp.get("protocol").and_then(Value::as_u64) {
            Some(PROTOCOL_VERSION) => {}
            other => return Err(WorkerError::Protocol(format!("worker '{}' speaks protocol {:?}, this server speaks {PROTOCOL_VERSION}", self.spec.name, other))),
        }
        if let Ok(mut h) = self.hello.lock() {
            *h = Some(resp);
        }
        Ok(p)
    }

    fn take_idle(&self) -> Option<Proc> {
        let mut idle = self.idle.lock().ok()?;
        while let Some(mut p) = idle.pop() {
            if p.is_alive() {
                return Some(p);
            }
            tracing::warn!(worker = %self.spec.name, "an idle component worker had exited; starting a new one");
        }
        None
    }

    fn put_idle(&self, p: Proc) {
        if self.closed.load(Ordering::SeqCst) {
            return; // dropped: killed
        }
        if let Ok(mut idle) = self.idle.lock() {
            idle.push(p);
        }
    }

    /// Start one process now (startup validation); it stays in the pool.
    pub async fn warm_up(&self) -> Result<(), WorkerError> {
        let _permit = self.permits.acquire().await.map_err(|_| WorkerError::Closed)?;
        let p = self.spawn_ready().await?;
        self.put_idle(p);
        Ok(())
    }

    /// Send `op` with `body` and wait at most `timeout` for the answer. `Ok` carries the result object of an
    /// `ok: true` response; `ok: false` becomes [`WorkerError::Remote`].
    pub async fn call(&self, op: &str, mut body: Map<String, Value>, timeout: Duration) -> Result<Map<String, Value>, WorkerError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(WorkerError::Closed);
        }
        let _permit = self.permits.acquire().await.map_err(|_| WorkerError::Closed)?;
        let mut proc = match self.take_idle() {
            Some(p) => p,
            None => self.spawn_ready().await?,
        };
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        body.insert("id".into(), Value::from(id));
        body.insert("op".into(), Value::from(op));
        let line = Value::Object(body).to_string();
        // if this future is dropped while waiting, `proc` is dropped and the process killed
        match tokio::time::timeout(timeout, proc.roundtrip(id, &line)).await {
            Ok(Ok(resp)) => {
                self.put_idle(proc);
                into_result(resp)
            }
            Ok(Err(e)) => {
                tracing::warn!(worker = %self.spec.name, "component worker failed ({e}); it will be restarted");
                Err(e)
            }
            Err(_) => {
                tracing::warn!(worker = %self.spec.name, "component worker timed out after {timeout:?}; killing it");
                Err(WorkerError::Timeout(timeout))
            }
        }
    }

    /// Kill every process and refuse new calls.
    pub fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.permits.close();
        let procs: Vec<Proc> = self.idle.lock().map(|mut i| std::mem::take(&mut *i)).unwrap_or_default();
        for mut p in procs {
            let _ = p.child.start_kill();
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn into_result(mut resp: Map<String, Value>) -> Result<Map<String, Value>, WorkerError> {
    match resp.get("ok") {
        Some(Value::Bool(true)) => {
            resp.remove("id");
            resp.remove("ok");
            Ok(resp)
        }
        Some(Value::Bool(false)) => Err(WorkerError::Remote {
            error: resp.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("the component worker reported an error").to_owned(),
            traceback: resp.get("traceback").and_then(Value::as_str).unwrap_or("").to_owned(),
        }),
        _ => Err(WorkerError::Protocol("response has no boolean 'ok'".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_secrets_are_not_inherited() {
        for n in ["WEFTRA_SECRET_KEY", "NEXURA_FLOW_SECRET_KEY", "LANGFLOW_SUPERUSER_PASSWORD", "WEFTRA_API_KEY", "LANGFLOW_DATABASE_URL", "langflow_secret_key"] {
            assert!(is_sensitive_env(n), "{n}");
        }
        for n in ["OPENAI_API_KEY", "PATH", "WEFTRA_PORT", "HOME"] {
            assert!(!is_sensitive_env(n), "{n}");
        }
    }

    #[test]
    fn responses_map_to_results_and_remote_errors() {
        let ok = serde_json::json!({"id": 1, "ok": true, "x": 1}).as_object().cloned().unwrap();
        assert_eq!(into_result(ok).unwrap().get("x"), Some(&Value::from(1)));
        let err = serde_json::json!({"id": 1, "ok": false, "error": "bad", "traceback": "tb"}).as_object().cloned().unwrap();
        assert_eq!(into_result(err).unwrap_err(), WorkerError::Remote { error: "bad".into(), traceback: "tb".into() });
        assert!(matches!(into_result(Map::new()), Err(WorkerError::Protocol(_))));
    }
}
