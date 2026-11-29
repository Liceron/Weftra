//! Audit records of policy decisions and where they go. Records never contain checked text,
//! tool arguments or results.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Map, Value};

/// One policy decision, without content.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditRecord {
    /// Stage name.
    pub stage: String,
    /// `allow | warn | scrub | require_approval | block | fail`: what the rule does (shadow: would do).
    pub action: String,
    /// Rule id (`default_tool_action` for the allowlist fallback).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    /// Deciding check name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// Backend of the deciding check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// The check's decision (`block`, `rewrite`, `error`...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    /// Categories.
    pub categories: Vec<String>,
    /// Score.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    /// Latency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
    /// Verdict served from cache.
    pub cached: bool,
    /// Error type for error verdicts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
    /// Run id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Agent name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Tool name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Tool call id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Policy name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    /// sha256 of the policy document.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_digest: Option<String>,
    /// Unix seconds.
    pub timestamp: f64,
    /// `enforce`, or `shadow` (reported only).
    pub mode: String,
    /// False for a shadow decision.
    pub applied: bool,
    /// Tokens used by a fresh model verdict.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// Why a check did not run (`shadow_budget`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

impl AuditRecord {
    /// JSON object (no `None` values).
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Object(Map::new()))
    }
}

/// Receives every audited decision.
#[async_trait]
pub trait AuditSink: Send + Sync {
    /// Store `record`; return `Err` to report a failure.
    async fn write(&self, record: &AuditRecord) -> std::io::Result<()>;
}

/// Keeps records in memory (tests).
#[derive(Default)]
pub struct MemoryAuditSink {
    records: Mutex<Vec<AuditRecord>>,
}

impl MemoryAuditSink {
    /// New empty sink.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    /// Snapshot of the records.
    pub fn records(&self) -> Vec<AuditRecord> {
        self.records.lock().clone()
    }
}

#[async_trait]
impl AuditSink for MemoryAuditSink {
    async fn write(&self, record: &AuditRecord) -> std::io::Result<()> {
        self.records.lock().push(record.clone());
        Ok(())
    }
}

/// Appends one JSON line per record (file created `0600`; `block`/`fail` lines are fsynced).
pub struct JsonlAuditSink {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl JsonlAuditSink {
    /// Sink writing to `path` (parent directories are created).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), lock: Arc::new(Mutex::new(())) }
    }
}

#[async_trait]
impl AuditSink for JsonlAuditSink {
    async fn write(&self, record: &AuditRecord) -> std::io::Result<()> {
        let mut line = serde_json::to_string(record).map_err(std::io::Error::other)?;
        line.push('\n');
        let sync = matches!(record.action.as_str(), "block" | "fail");
        let (path, lock) = (self.path.clone(), self.lock.clone());
        tokio::task::spawn_blocking(move || {
            let _g = lock.lock();
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(&path)?;
            f.write_all(line.as_bytes())?;
            if sync {
                f.sync_all()?;
            }
            Ok(())
        })
        .await
        .map_err(std::io::Error::other)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(action: &str) -> AuditRecord {
        AuditRecord {
            stage: "input".into(),
            action: action.into(),
            rule_id: Some("r1".into()),
            check: None,
            backend: None,
            decision: None,
            categories: vec!["privacy".into()],
            score: None,
            latency_ms: None,
            cached: false,
            error_type: None,
            run_id: None,
            agent: None,
            tool: None,
            tool_call_id: None,
            policy: None,
            policy_digest: None,
            timestamp: 1.0,
            mode: "shadow".into(),
            applied: false,
            tokens: None,
            skipped: None,
        }
    }

    #[tokio::test]
    async fn jsonl_appends_lines_without_nulls_and_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/audit.jsonl");
        let sink = JsonlAuditSink::new(&path);
        sink.write(&rec("block")).await.unwrap();
        sink.write(&rec("warn")).await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["rule_id"], "r1");
        assert_eq!(lines[0]["applied"], false);
        assert!(lines[0].get("check").is_none());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn memory_sink_collects() {
        let s = MemoryAuditSink::new();
        s.write(&rec("allow")).await.unwrap();
        assert_eq!(s.records().len(), 1);
    }
}
