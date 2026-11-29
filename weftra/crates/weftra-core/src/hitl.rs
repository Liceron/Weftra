//! Human-in-the-loop: pause requests, resumable checkpoints and the lazy-timeout reroute (spec 10, 3.3).
//!
//! A component pauses with [`crate::ComponentContext::pause`]. The engine stops scheduling new vertices,
//! lets in-flight siblings finish, emits `human_input_required` and returns [`RunOutcome::Paused`] with a
//! serialisable [`Checkpoint`]. [`crate::FlowEngine::resume`] replays the run from the checkpoint: completed
//! vertices are restored (their branch decisions re-applied, no events re-emitted), vertices whose outputs
//! are live handles (tools, models, stores) are rebuilt by re-running them, and the paused vertex runs again
//! with the decision visible through [`crate::ComponentContext::decision`].

use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::component::BranchAction;
use crate::util;
use crate::value::{Data, FlowValue, LfMessage, Table};

/// `kind` of a pause raised by a `HumanInput` node.
pub const KIND_NODE_INPUT: &str = "node_input";
/// `kind` of a pause raised by an agent before an approval-required tool call.
pub const KIND_TOOL_APPROVAL: &str = "tool_approval";
/// Decision injected when a late answer arrives and the request has no fallback action.
pub const EXPIRED_ACTION: &str = "__expired__";
/// Maximum number of pauses of one run (across resumes).
pub const MAX_PAUSES: u32 = 100;
/// Checkpoint format version.
pub const CHECKPOINT_VERSION: u32 = 1;

/// One choice offered to the human (`{action_id, label}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseOption {
    /// Stable id (`request_changes`).
    pub action_id: String,
    /// Label shown on the button (`Request Changes`).
    pub label: String,
}

impl PauseOption {
    /// A new option.
    pub fn new(action_id: impl Into<String>, label: impl Into<String>) -> Self {
        Self { action_id: action_id.into(), label: label.into() }
    }
}

/// The payload of `human_input_required` (field names = Langflow's `human_input.py`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PauseRequest {
    /// `"<vertex_id>:<run_id>"`, or `"<vertex_id>:<run_id>:<interrupt_id>"` for agent tool approvals.
    pub request_id: String,
    /// [`KIND_NODE_INPUT`] or [`KIND_TOOL_APPROVAL`].
    pub kind: String,
    /// Content shown to the human.
    pub prompt: String,
    /// The choices.
    pub options: Vec<PauseOption>,
    /// Action ids a resume may carry (options plus the fallback action when enabled).
    pub allowed_decisions: Vec<String>,
    /// Answers after `paused_at + timeout_seconds` are rerouted (0 = no timeout).
    pub timeout_seconds: u64,
    /// Action taken for late answers; `None` routes them to [`EXPIRED_ACTION`].
    pub fallback_action: Option<String>,
    /// ISO-8601 UTC timestamp of the pause.
    pub paused_at: String,
}

impl PauseRequest {
    /// A request of `kind` with the current time as `paused_at`; options become the allowed decisions.
    pub fn new(request_id: impl Into<String>, kind: &str, prompt: impl Into<String>, options: Vec<PauseOption>) -> Self {
        let allowed_decisions = options.iter().map(|o| o.action_id.clone()).collect();
        Self {
            request_id: request_id.into(),
            kind: kind.to_owned(),
            prompt: prompt.into(),
            options,
            allowed_decisions,
            timeout_seconds: 0,
            fallback_action: None,
            paused_at: util::now_iso(),
        }
    }
    /// JSON form (the `human_input_required` event body).
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
    /// True when a decision arriving at unix time `now` is past the timeout window.
    pub fn is_expired_at(&self, now_unix: i64) -> bool {
        if self.timeout_seconds == 0 {
            return false;
        }
        match util::parse_iso(&self.paused_at) {
            Some(start) => now_unix > start + self.timeout_seconds as i64,
            None => false,
        }
    }
}

/// Lazy timeout (spec 2.11): a decision arriving after `paused_at + timeout_seconds` is replaced by
/// `{"action_id": fallback_action}` (or [`EXPIRED_ACTION`] without a fallback); in-time decisions are
/// returned unchanged. `None` (no answer) is treated like a late answer only when expired.
pub fn reroute_decision_on_timeout(pending: &PauseRequest, decision: Option<Value>) -> Option<Value> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    reroute_decision_at(pending, decision, now)
}

/// [`reroute_decision_on_timeout`] with an explicit clock (unix seconds).
pub fn reroute_decision_at(pending: &PauseRequest, decision: Option<Value>, now_unix: i64) -> Option<Value> {
    if !pending.is_expired_at(now_unix) {
        return decision;
    }
    let action = pending.fallback_action.clone().unwrap_or_else(|| EXPIRED_ACTION.to_owned());
    let mut m = match decision {
        Some(Value::Object(o)) => o,
        _ => Map::new(),
    };
    if let Some(orig) = m.remove("action_id") {
        m.insert("original_action_id".into(), orig);
    }
    m.insert("action_id".into(), Value::String(action));
    m.insert("expired".into(), Value::Bool(true));
    Some(Value::Object(m))
}

// ---------------------------------------------------------------------------------------------
// Serialisable values
// ---------------------------------------------------------------------------------------------

/// A [`FlowValue`] in checkpoint form. Live handles (tools, models, stores, memories) and secrets are
/// never serialised: their producers re-run on resume.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v", rename_all = "snake_case")]
// mirrors `FlowValue`: messages are the common payload
#[allow(clippy::large_enum_variant)]
pub enum StoredValue {
    /// `Null`.
    Null,
    /// Message.
    Message(LfMessage),
    /// Data.
    Data(Data),
    /// Table.
    Table(Table),
    /// Text.
    Text(String),
    /// Number.
    Number(Number),
    /// Bool.
    Bool(bool),
    /// JSON.
    Json(Value),
    /// List.
    List(Vec<StoredValue>),
}

impl StoredValue {
    /// Convert a value; `None` when it (or an item) is a live handle or a secret.
    pub fn from_value(v: &FlowValue) -> Option<StoredValue> {
        Some(match v {
            FlowValue::Null => StoredValue::Null,
            FlowValue::Message(m) => StoredValue::Message(m.clone()),
            FlowValue::Data(d) => StoredValue::Data(d.clone()),
            FlowValue::Table(t) => StoredValue::Table(t.clone()),
            FlowValue::Text(s) => StoredValue::Text(s.clone()),
            FlowValue::Number(n) => StoredValue::Number(n.clone()),
            FlowValue::Bool(b) => StoredValue::Bool(*b),
            FlowValue::Json(j) => StoredValue::Json(j.clone()),
            FlowValue::List(l) => StoredValue::List(l.iter().map(StoredValue::from_value).collect::<Option<Vec<_>>>()?),
            _ => return None,
        })
    }
    /// Back to a runtime value.
    pub fn into_value(self) -> FlowValue {
        match self {
            StoredValue::Null => FlowValue::Null,
            StoredValue::Message(m) => FlowValue::Message(m),
            StoredValue::Data(d) => FlowValue::Data(d),
            StoredValue::Table(t) => FlowValue::Table(t),
            StoredValue::Text(s) => FlowValue::Text(s),
            StoredValue::Number(n) => FlowValue::Number(n),
            StoredValue::Bool(b) => FlowValue::Bool(b),
            StoredValue::Json(j) => FlowValue::Json(j),
            StoredValue::List(l) => FlowValue::List(l.into_iter().map(StoredValue::into_value).collect()),
        }
    }
}

/// Branch request recorded with a completed vertex, re-applied when the vertex is restored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", content = "arg", rename_all = "snake_case")]
pub(crate) enum StoredBranch {
    Stop(String),
    Start(String),
    Exclude(Vec<String>),
    ClearExclusions,
    ActivateState(String),
}

impl StoredBranch {
    pub(crate) fn from_action(a: &BranchAction) -> Self {
        match a {
            BranchAction::Stop(o) => StoredBranch::Stop(o.clone()),
            BranchAction::Start(o) => StoredBranch::Start(o.clone()),
            BranchAction::Exclude(o) => StoredBranch::Exclude(o.clone()),
            BranchAction::ClearExclusions => StoredBranch::ClearExclusions,
            BranchAction::ActivateState(n) => StoredBranch::ActivateState(n.clone()),
        }
    }
    pub(crate) fn to_action(&self) -> BranchAction {
        match self {
            StoredBranch::Stop(o) => BranchAction::Stop(o.clone()),
            StoredBranch::Start(o) => BranchAction::Start(o.clone()),
            StoredBranch::Exclude(o) => BranchAction::Exclude(o.clone()),
            StoredBranch::ClearExclusions => BranchAction::ClearExclusions,
            StoredBranch::ActivateState(n) => BranchAction::ActivateState(n.clone()),
        }
    }
}

/// A vertex result restored on resume.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct StoredVertex {
    pub(crate) id: String,
    pub(crate) outputs: IndexMap<String, StoredValue>,
    #[serde(default)]
    pub(crate) branch: Vec<StoredBranch>,
    #[serde(default)]
    pub(crate) status: Option<Value>,
    #[serde(default)]
    pub(crate) logs: Map<String, Value>,
    #[serde(default)]
    pub(crate) messages: Vec<LfMessage>,
    #[serde(default)]
    pub(crate) inactive: bool,
}

/// Which entry point produced the checkpoint (and therefore how `resume` finishes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointMode {
    /// `/run` semantics (fail fast, [`crate::engine::RunResponse`]).
    Run,
    /// Editor build semantics (failures end their branch, [`crate::engine::BuildSummary`]).
    Build,
}

/// Serialised engine state of a paused run (`{"v":1,...}`). Opaque: store it as JSON
/// ([`Checkpoint::to_json`] / [`Checkpoint::from_json`]) and hand it back to [`crate::FlowEngine::resume`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub(crate) v: u32,
    pub(crate) run_id: String,
    pub(crate) flow_id: String,
    pub(crate) session_id: String,
    pub(crate) mode: CheckpointMode,
    /// Completed vertices with serialisable outputs, in completion order.
    pub(crate) completed: Vec<StoredVertex>,
    /// Vertices that completed with live-handle outputs (re-run on resume).
    #[serde(default)]
    pub(crate) rerun: Vec<String>,
    /// Vertices still waiting to run when the pause happened.
    #[serde(default)]
    pub(crate) pending: Vec<String>,
    /// Conditionally excluded vertices at pause time.
    #[serde(default)]
    pub(crate) excluded: Vec<String>,
    /// Graph-wide component context (`ctx_*` store).
    #[serde(default)]
    pub(crate) ctx: Map<String, Value>,
    pub(crate) paused_vertex: String,
    pub(crate) pause_count: u32,
    pub(crate) request: PauseRequest,
    /// Every decision given so far (earlier pauses stay resolved on later resumes).
    #[serde(default)]
    pub(crate) decisions: Map<String, Value>,
}

impl Checkpoint {
    /// Format version (always [`CHECKPOINT_VERSION`] for checkpoints made by this engine).
    pub fn version(&self) -> u32 {
        self.v
    }
    /// Run id of the paused run (request ids embed it).
    pub fn run_id(&self) -> &str {
        &self.run_id
    }
    /// Flow id.
    pub fn flow_id(&self) -> &str {
        &self.flow_id
    }
    /// Session id.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
    /// Entry point that produced the checkpoint.
    pub fn mode(&self) -> CheckpointMode {
        self.mode
    }
    /// The vertex that paused.
    pub fn paused_vertex(&self) -> &str {
        &self.paused_vertex
    }
    /// Pauses of this run so far (including this one).
    pub fn pause_count(&self) -> u32 {
        self.pause_count
    }
    /// The pending request.
    pub fn request(&self) -> &PauseRequest {
        &self.request
    }
    /// Ids of the vertices whose results are restored on resume.
    pub fn completed_vertices(&self) -> Vec<&str> {
        self.completed.iter().map(|c| c.id.as_str()).collect()
    }
    /// Serialise (`{"v":1,...}`).
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
    /// Parse a stored checkpoint; rejects unknown versions.
    pub fn from_json(v: &Value) -> Result<Self, crate::error::FlowError> {
        let c: Checkpoint = serde_json::from_value(v.clone())?;
        if c.v != CHECKPOINT_VERSION {
            return Err(crate::error::FlowError::Request(format!("unsupported checkpoint version {}", c.v)));
        }
        Ok(c)
    }
}

/// Result of a resumable entry point.
#[derive(Debug)]
pub enum RunOutcome<T> {
    /// The run finished.
    Completed(T),
    /// The run paused; persist the checkpoint and resume with a decision for `request.request_id`.
    Paused {
        /// Engine state to resume from.
        checkpoint: Box<Checkpoint>,
        /// The pending request (also inside the checkpoint).
        request: PauseRequest,
    },
}

impl<T> RunOutcome<T> {
    /// The completed value, if any.
    pub fn completed(self) -> Option<T> {
        match self {
            RunOutcome::Completed(t) => Some(t),
            RunOutcome::Paused { .. } => None,
        }
    }
    /// True when paused.
    pub fn is_paused(&self) -> bool {
        matches!(self, RunOutcome::Paused { .. })
    }
}

/// What [`crate::FlowEngine::resume`] finishes with, depending on the checkpoint's mode.
// one value per resume: boxing would only complicate matching for callers
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum ResumeOutput {
    /// The checkpoint came from `run_resumable`.
    Run(crate::engine::RunResponse),
    /// The checkpoint came from `build_resumable`.
    Build(crate::engine::BuildSummary),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn req(timeout: u64, fallback: Option<&str>) -> PauseRequest {
        let mut r = PauseRequest::new("H-1:run", KIND_NODE_INPUT, "ok?", vec![PauseOption::new("approve", "Approve"), PauseOption::new("reject", "Reject")]);
        r.timeout_seconds = timeout;
        r.fallback_action = fallback.map(str::to_owned);
        r.paused_at = "2024-01-01T00:00:00+00:00".into();
        r
    }

    #[test]
    fn pause_request_wire_shape() {
        let r = req(60, Some("fallback"));
        let v = r.to_json();
        assert_eq!(v["request_id"], "H-1:run");
        assert_eq!(v["kind"], "node_input");
        assert_eq!(v["options"][0], json!({"action_id": "approve", "label": "Approve"}));
        assert_eq!(v["allowed_decisions"], json!(["approve", "reject"]));
        assert_eq!(v["timeout_seconds"], 60);
        assert_eq!(v["fallback_action"], "fallback");
        let back: PauseRequest = serde_json::from_value(v).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn timeout_reroute() {
        let t0 = util::parse_iso("2024-01-01T00:00:00Z").unwrap();
        let d = Some(json!({"action_id": "approve"}));
        // in time: unchanged
        assert_eq!(reroute_decision_at(&req(60, Some("fallback")), d.clone(), t0 + 30), d);
        // late with fallback
        let late = reroute_decision_at(&req(60, Some("fallback")), d.clone(), t0 + 61).unwrap();
        assert_eq!(late["action_id"], "fallback");
        assert_eq!(late["original_action_id"], "approve");
        // late without fallback
        assert_eq!(reroute_decision_at(&req(60, None), d.clone(), t0 + 61).unwrap()["action_id"], EXPIRED_ACTION);
        // no timeout never expires
        assert_eq!(reroute_decision_at(&req(0, None), d.clone(), t0 + 1_000_000), d);
    }

    #[test]
    fn stored_values_round_trip_and_skip_handles() {
        let v = FlowValue::List(vec![FlowValue::Message(LfMessage::new("hi")), FlowValue::Text("t".into()), FlowValue::Json(json!({"a": 1}))]);
        let s = StoredValue::from_value(&v).unwrap();
        let j = serde_json::to_value(&s).unwrap();
        let back: StoredValue = serde_json::from_value(j).unwrap();
        assert_eq!(back.into_value().to_json(), v.to_json());
        assert!(StoredValue::from_value(&FlowValue::Tools(vec![])).is_none());
        assert!(StoredValue::from_value(&FlowValue::Secret(crate::value::Secret::new("k"))).is_none());
    }
}
