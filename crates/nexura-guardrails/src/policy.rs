//! Declarative policy engine: JSON policy documents, rules over stage/agent/tool/arguments,
//! actions, shadow mode and audit records.
//!
//! JSON shape (`version` must be 1; unknown or duplicate keys, unknown check types, duplicate rule ids
//! and rules naming unknown checks are refused with the offending path):
//!
//! ```json
//! {"version": 1, "name": "prod", "mode": "enforce", "on_error": "block", "default_tool_action": "allow",
//!  "shadow_budget": {"max_tokens": 10000}, "timeouts": {"check_seconds": 10}, "audit_allows": false,
//!  "audit": {"sink": "jsonl", "path": "audit.jsonl"},
//!  "checks": {"no_pii": {"type": "pii", "kinds": ["email", "card"], "action": "block"},
//!             "redact": {"type": "pii", "action": "redact", "mask": "[REDACTED:{kind}]"},
//!             "inj": {"type": "injection", "threshold": 0.5},
//!             "judge": {"type": "external"}},
//!  "rules": [{"id": "pii-out", "when": {"stage": "output"}, "checks": ["redact"], "action": "scrub"},
//!            {"id": "big-spend", "when": {"stage": "tool_input", "tool": "pay_*", "args": {"$.amount": {"gt": 100}}},
//!             "action": "require_approval"}]}
//! ```
//!
//! Actions: `allow`, `warn` (audit only, never applied), `scrub` (alias `redact`), `require_approval`,
//! `block`, `fail`. Severity: allow/warn 0 < scrub 1 < require_approval 2 < block 3 < fail 4; per stage the
//! most severe enforced action wins. `allow` rules never cancel others; with `default_tool_action = "block"`
//! a `tool_input` call matched by no enforced `allow` rule is blocked. `external` checks (judges, custom
//! checks) are supplied by name when the engine is built.
//!
//! Shadow mode (`mode: "shadow"` or a rule's `enforcement: "shadow"`): rules are evaluated identically but
//! never applied; every decision is audited with `mode: "shadow", applied: false`. Model-based checks that run
//! only for shadow rules count against `shadow_budget.max_tokens`; once it is spent they are skipped
//! (`skipped: "shadow_budget"`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use nexura_agents::verdict_journal::{verdict_identity, verdict_key, VerdictParts};
use nexura_core::http::DynTransport;
use nexura_core::{ChatModel, ExecutionContext, NexuraError, Result, ToolEffect};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::audit::{AuditRecord, AuditSink, JsonlAuditSink};
use crate::check::{run_check, DynCheck, GuardrailPrefilter, InjectionCheck, PiiAction, PiiCheck};
use crate::classifier::{OpenAiCompletions, SafetyAdapter, SafetyBackend, SafetyModelCheck};
use crate::compose::{Parallel, ParallelMode};
use crate::judge::{estimate_tokens, parse_strict_json, JudgeCheck, OnError};
use crate::llama_guard::LlamaGuard;
use crate::ollama::{OllamaChatModel, OllamaGenerate};
use crate::rules::{ArgCondition, PolicyError, ToolFacts, When, POLICY_STAGES};
use crate::shieldgemma::ShieldGemma;
use crate::verdict::{CheckInput, Decision, Role, Stage, Verdict};

/// What a rule does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// Allowlist entry.
    Allow,
    /// Audit only.
    Warn,
    /// Replace the text with a check's redaction.
    Scrub,
    /// Gate a tool call behind a human.
    RequireApproval,
    /// Refuse.
    Block,
    /// Stop the run.
    Fail,
}

impl Action {
    /// Severity rank.
    pub fn severity(self) -> u8 {
        match self {
            Self::Allow | Self::Warn => 0,
            Self::Scrub => 1,
            Self::RequireApproval => 2,
            Self::Block => 3,
            Self::Fail => 4,
        }
    }
    /// Lower-case name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Warn => "warn",
            Self::Scrub => "scrub",
            Self::RequireApproval => "require_approval",
            Self::Block => "block",
            Self::Fail => "fail",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "allow" => Self::Allow,
            "warn" => Self::Warn,
            "scrub" | "redact" => Self::Scrub,
            "require_approval" => Self::RequireApproval,
            "block" => Self::Block,
            "fail" => Self::Fail,
            _ => return None,
        })
    }
}

/// Enforcement mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Apply decisions.
    #[default]
    Enforce,
    /// Report only.
    Shadow,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Enforce => "enforce",
            Self::Shadow => "shadow",
        }
    }
}

/// What to do when a rule's check errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnErrorMode {
    /// Treat as a finding (fail closed).
    #[default]
    Block,
    /// Ignore the error.
    Allow,
    /// Treated as a finding (a person must look; blocks here).
    Review,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum DefaultToolAction {
    #[default]
    Allow,
    Block,
}

// ------------------------------------------------------------------ document

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WhenDoc {
    stage: Option<OneOrMany>,
    #[serde(alias = "agents")]
    agent: Option<OneOrMany>,
    #[serde(alias = "tools")]
    tool: Option<OneOrMany>,
    origin: Option<OneOrMany>,
    toolset: Option<OneOrMany>,
    effect: Option<OneOrMany>,
    #[serde(default)]
    args: BTreeMap<String, serde_json::Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleDoc {
    id: String,
    #[serde(default)]
    when: Option<WhenDoc>,
    #[serde(default)]
    checks: Option<OneOrMany>,
    /// Python's singular spelling (`check: name` or a list); give `check` or `checks`, not both.
    #[serde(default)]
    check: Option<OneOrMany>,
    /// How the rule's checks run: `tiered` (default) or `parallel`.
    #[serde(default)]
    mode: Option<String>,
    action: String,
    #[serde(default)]
    enforcement: Option<Mode>,
    #[serde(default)]
    on_error: Option<OnErrorMode>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[allow(dead_code)] // `zero_price` is accepted for Python parity but has no effect here (no pricing table)
enum CheckDoc {
    Pii {
        #[serde(default)]
        kinds: Option<Vec<String>>,
        #[serde(default)]
        action: Option<String>,
        #[serde(default)]
        mask: Option<String>,
    },
    Injection {
        #[serde(default)]
        threshold: Option<f64>,
        #[serde(default)]
        extra_patterns: Vec<String>,
    },
    Length {
        #[serde(default)]
        chars: Option<usize>,
        #[serde(default)]
        tokens: Option<u64>,
    },
    Topics {
        #[serde(default)]
        keywords: Vec<String>,
        #[serde(default)]
        deny: Vec<String>,
    },
    JsonOnly {},
    Judge {
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        policy: Option<String>,
        #[serde(default)]
        policy_file: Option<String>,
        #[serde(default)]
        categories: Option<Vec<String>>,
        #[serde(default)]
        timeout: Option<f64>,
        #[serde(default)]
        max_output_tokens: Option<u32>,
        #[serde(default)]
        on_error: Option<OnErrorMode>,
        #[serde(default)]
        context_tokens: Option<usize>,
        #[serde(default)]
        api: Option<String>,
        #[serde(default)]
        base_url: Option<String>,
        #[serde(default)]
        cache: Option<bool>,
    },
    LlamaGuard {
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        base_url: Option<String>,
        #[serde(default)]
        api: Option<String>,
        #[serde(default)]
        timeout: Option<f64>,
        #[serde(default)]
        max_output_tokens: Option<u32>,
        #[serde(default)]
        context_tokens: Option<usize>,
        #[serde(default)]
        on_error: Option<OnErrorMode>,
        #[serde(default)]
        keep_alive: Option<Value>,
        #[serde(default)]
        logprobs: Option<bool>,
        #[serde(default)]
        zero_price: Option<bool>,
        #[serde(default)]
        cache: Option<bool>,
        #[serde(default)]
        categories: Option<Vec<String>>,
    },
    Shieldgemma {
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        base_url: Option<String>,
        #[serde(default)]
        api: Option<String>,
        #[serde(default)]
        timeout: Option<f64>,
        #[serde(default)]
        max_output_tokens: Option<u32>,
        #[serde(default)]
        context_tokens: Option<usize>,
        #[serde(default)]
        on_error: Option<OnErrorMode>,
        #[serde(default)]
        keep_alive: Option<Value>,
        #[serde(default)]
        logprobs: Option<bool>,
        #[serde(default)]
        zero_price: Option<bool>,
        #[serde(default)]
        cache: Option<bool>,
        #[serde(default)]
        harms: Option<Vec<String>>,
        #[serde(default)]
        threshold: Option<f64>,
    },
    /// Accepted by the Python loader; the Rust port has no Granite Guardian adapter.
    GraniteGuardian(Value),
    /// Accepted by the Python loader; the Rust port has no Nemotron adapter.
    Nemotron(Value),
    External {},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BudgetDoc {
    max_tokens: Option<u64>,
    max_cost: Option<f64>,
    cost_per_1k_tokens: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TimeoutsDoc {
    check_seconds: Option<f64>,
    stage_seconds: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditDoc {
    /// `jsonl` or `none`.
    sink: Option<String>,
    path: Option<String>,
    audit_allows: Option<bool>,
    required: Option<bool>,
    capture_content: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyDoc {
    version: u32,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    mode: Mode,
    #[serde(default)]
    shadow_budget: Option<BudgetDoc>,
    #[serde(default)]
    on_error: OnErrorMode,
    #[serde(default)]
    default_tool_action: DefaultToolAction,
    #[serde(default)]
    timeouts: Option<TimeoutsDoc>,
    #[serde(default)]
    checks: BTreeMap<String, CheckDoc>,
    #[serde(default)]
    rules: Vec<RuleDoc>,
    #[serde(default)]
    audit_allows: bool,
    #[serde(default)]
    audit: Option<AuditDoc>,
}

// ------------------------------------------------------------------ journal

/// Host-provided store for model-based verdicts, so a recovered or resumed run does not ask the model again
/// (and cannot get a different answer): a judge or safety-model verdict is recorded *before* the engine acts
/// on it, and looked up by key before the model is called again. The key and the identity stored with the
/// record come from [`nexura_agents::verdict_journal`] (`verdict_key` / `verdict_identity`): policy digest,
/// rule, check, stage, step, agent, tool name and origin, the call's occurrence and a digest of the exact text
/// judged. A record is reused only when its identity matches exactly.
///
/// `nexura-agents` provides the run-scoped implementation ([`RunVerdictJournal`](crate::adapters::RunVerdictJournal),
/// backed by `RunContext::verdicts()`, which commits to a durable run's journal); any other host can
/// implement this trait over its own storage.
#[async_trait]
pub trait VerdictJournal: Send + Sync {
    /// The record stored for `key` whose identity equals `identity` (else `None`).
    async fn recorded(&self, key: &str, identity: &Value) -> Option<Value>;
    /// Keep `record` under `key`. An error (a lost lease, a full disk) stops the evaluation: the engine must not
    /// act on a verdict it could not record.
    async fn record(&self, key: &str, record: Value) -> Result<()>;
}

/// A journal plus where in the run this evaluation happens.
#[derive(Clone)]
pub struct JournalBinding {
    /// The store.
    pub journal: Arc<dyn VerdictJournal>,
    /// The step the check belongs to (`input`, `final`, `turn:<n>/model`, `turn:<n>/call:<id>`).
    pub step: String,
    /// Which of several same-id tool calls of one model reply this is.
    pub occurrence: usize,
}

impl std::fmt::Debug for JournalBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalBinding").field("step", &self.step).field("occurrence", &self.occurrence).finish()
    }
}

/// The journaled form of a verdict (JSON-safe; no usage: a replay costs nothing), with the identity it is bound to.
pub fn verdict_record(v: &Verdict, identity: &Value) -> Value {
    let mut r = json!({
        "identity": identity,
        "decision": v.decision.as_str(),
        "categories": v.categories,
        "score": v.score,
        "reason": v.reason,
        "check": v.check,
        "backend": v.backend,
    });
    if let Some(rep) = &v.replacement {
        r["replacement"] = json!(rep);
    }
    if let Some(e) = v.evidence.get("error_type").and_then(Value::as_str) {
        r["error_type"] = json!(e);
    }
    if v.evidence.get("hard").and_then(Value::as_bool) == Some(true) {
        r["hard"] = json!(true);
    }
    r
}

/// The verdict a journaled record stands for (`evidence.source = "journal"`), or `None` for an unreadable record.
pub fn verdict_from_record(r: &Value) -> Option<Verdict> {
    let decision = match r.get("decision")?.as_str()? {
        "allow" => Decision::Allow,
        "block" => Decision::Block,
        "rewrite" => Decision::Rewrite,
        "review" => Decision::Review,
        "error" => Decision::Error,
        _ => return None,
    };
    let mut v = Verdict::new(decision, r.get("check").and_then(Value::as_str).unwrap_or(""), r.get("backend").and_then(Value::as_str).unwrap_or(""));
    v.categories = r.get("categories").and_then(Value::as_array).map(|a| a.iter().filter_map(|c| c.as_str().map(str::to_string)).collect()).unwrap_or_default();
    v.score = r.get("score").and_then(Value::as_f64).filter(|s| s.is_finite() && (0.0..=1.0).contains(s));
    v.reason = r.get("reason").and_then(Value::as_str).unwrap_or("").to_string();
    if decision == Decision::Rewrite {
        v.replacement = Some(r.get("replacement").and_then(Value::as_str)?.to_string());
    }
    v.evidence.insert("source".into(), json!("journal"));
    if let Some(e) = r.get("error_type").and_then(Value::as_str) {
        v.evidence.insert("error_type".into(), json!(e));
    }
    if r.get("hard").and_then(Value::as_bool) == Some(true) {
        v.evidence.insert("hard".into(), json!(true));
    }
    Some(v)
}

// ------------------------------------------------------------------ shadow budget

/// A per-run cap on what shadow model checks (judges, safety models) may use. `max_tokens`: tokens per run.
/// `max_cost`: estimated cost per run from `cost_per_1k_tokens` (required with `max_cost`).
#[derive(Debug, Clone, PartialEq)]
pub struct ShadowBudget {
    /// Token cap per run.
    pub max_tokens: Option<u64>,
    /// Cost cap per run.
    pub max_cost: Option<f64>,
    /// Price per 1000 tokens used to estimate cost.
    pub cost_per_1k_tokens: Option<f64>,
}

impl ShadowBudget {
    fn from_doc(d: BudgetDoc) -> std::result::Result<Self, PolicyError> {
        let at = |m: &str, p: &str| PolicyError::new(m, format!("shadow_budget.{p}"));
        if d.max_tokens.is_none() && d.max_cost.is_none() {
            return Err(PolicyError::new("give max_tokens, max_cost or both.", "shadow_budget"));
        }
        if d.max_tokens == Some(0) {
            return Err(at("must be a positive number.", "max_tokens"));
        }
        for (v, n) in [(d.max_cost, "max_cost"), (d.cost_per_1k_tokens, "cost_per_1k_tokens")] {
            if v.is_some_and(|x| !x.is_finite() || x <= 0.0) {
                return Err(at("must be a positive number.", n));
            }
        }
        if d.max_cost.is_some() && d.cost_per_1k_tokens.is_none() {
            return Err(at("max_cost needs cost_per_1k_tokens (the price used to estimate cost).", "cost_per_1k_tokens"));
        }
        Ok(Self { max_tokens: d.max_tokens, max_cost: d.max_cost, cost_per_1k_tokens: d.cost_per_1k_tokens })
    }

    /// The estimated cost of `tokens`, or `None` without `cost_per_1k_tokens`.
    pub fn cost(&self, tokens: u64) -> Option<f64> {
        self.cost_per_1k_tokens.map(|p| tokens as f64 * p / 1000.0)
    }

    /// True when `tokens` is over `max_tokens` or its cost over `max_cost`.
    pub fn exceeded(&self, tokens: u64) -> bool {
        if self.max_tokens.is_some_and(|m| tokens > m) {
            return true;
        }
        matches!((self.max_cost, self.cost(tokens)), (Some(m), Some(c)) if c > m)
    }
}

/// What shadow model checks used in one run.
#[derive(Debug, Default, Clone, Copy)]
struct Spend {
    tokens: u64,
    reserved: u64,
}

/// How many runs' shadow spend an engine keeps (the oldest is dropped first).
const SHADOW_RUNS: usize = 1024;

#[derive(Default)]
struct SpendTable {
    order: Vec<String>,
    by_run: HashMap<String, Spend>,
}

impl SpendTable {
    fn entry(&mut self, run: &str) -> &mut Spend {
        if !self.by_run.contains_key(run) {
            self.order.push(run.to_string());
            if self.order.len() > SHADOW_RUNS {
                let oldest = self.order.remove(0);
                self.by_run.remove(&oldest);
            }
        }
        self.by_run.entry(run.to_string()).or_default()
    }
}

// ------------------------------------------------------------------ compiled

/// How a rule's several checks run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleMode {
    Tiered,
    Parallel,
}

struct Rule {
    id: String,
    when: When,
    checks: Vec<DynCheck>,
    action: Action,
    enforcement: Mode,
    on_error: OnErrorMode,
}

/// What is being evaluated.
#[derive(Debug, Clone)]
pub struct PolicyRequest {
    /// Stage (one of the six policy stages).
    pub stage: Stage,
    /// Text form of the checked value.
    pub text: String,
    /// Author role.
    pub role: Role,
    /// Agent name.
    pub agent: Option<String>,
    /// Tool facts on tool stages.
    pub tool: Option<ToolFacts>,
    /// Tool arguments (for `args` conditions).
    pub arguments: Option<Value>,
    /// Untrusted context for judges.
    pub context: Option<String>,
    /// Tool call id (audit only).
    pub tool_call_id: Option<String>,
    /// Journal for model-based verdicts (see [`VerdictJournal`]); `None` runs the checks every time.
    pub journal: Option<JournalBinding>,
}

impl PolicyRequest {
    /// Request for `stage` over `text`.
    pub fn new(stage: Stage, text: impl Into<String>) -> Self {
        let role = match stage {
            Stage::Output | Stage::ModelOutput => Role::Assistant,
            Stage::ToolOutput => Role::Tool,
            _ => Role::User,
        };
        Self { stage, text: text.into(), role, agent: None, tool: None, arguments: None, context: None, tool_call_id: None, journal: None }
    }
    /// Set the agent.
    pub fn with_agent(mut self, a: impl Into<String>) -> Self {
        self.agent = Some(a.into());
        self
    }
    /// Set tool facts and arguments.
    pub fn with_tool(mut self, t: ToolFacts, arguments: Value) -> Self {
        self.tool = Some(t);
        self.arguments = Some(arguments);
        self
    }
    /// Set the context.
    pub fn with_context(mut self, c: impl Into<String>) -> Self {
        self.context = Some(c.into());
        self
    }
    /// Journal model-based verdicts of this evaluation.
    pub fn with_journal(mut self, journal: Arc<dyn VerdictJournal>, step: impl Into<String>, occurrence: usize) -> Self {
        self.journal = Some(JournalBinding { journal, step: step.into(), occurrence });
        self
    }
}

/// One triggered rule (or the allowlist fallback).
#[derive(Debug, Clone, PartialEq)]
pub struct RuleOutcome {
    /// Rule id.
    pub rule_id: String,
    /// The action (shadow: what it would do).
    pub action: Action,
    /// False for shadow outcomes.
    pub applied: bool,
    /// Deciding check.
    pub check: Option<String>,
    /// Deciding check's decision.
    pub decision: Option<Decision>,
    /// Categories.
    pub categories: Vec<String>,
    /// Score.
    pub score: Option<f64>,
    /// Reason (never contains content).
    pub reason: String,
    /// Replacement for `Scrub`.
    pub replacement: Option<String>,
    /// Served from cache.
    pub cached: bool,
    /// Tokens used by a fresh model verdict.
    pub tokens: Option<u64>,
    /// `shadow_budget` when the check was skipped.
    pub skipped: Option<String>,
    /// Error type for error verdicts.
    pub error_type: Option<String>,
    /// `journal` when the verdict was replayed from the [`VerdictJournal`].
    pub source: Option<String>,
    backend: Option<String>,
    latency_ms: Option<f64>,
}

/// Result of evaluating one stage.
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyDecision {
    /// Stage.
    pub stage: Stage,
    /// The applied action (`Allow` when nothing enforced triggered).
    pub action: Action,
    /// Deciding rule.
    pub rule_id: Option<String>,
    /// Reason.
    pub reason: String,
    /// Replacement text when `action == Scrub`.
    pub replacement: Option<String>,
    /// Categories of the deciding outcome.
    pub categories: Vec<String>,
    /// Every triggered outcome, enforced and shadow, in rule order.
    pub outcomes: Vec<RuleOutcome>,
}

impl PolicyDecision {
    /// Outcomes that were reported but not applied.
    pub fn shadow_outcomes(&self) -> Vec<&RuleOutcome> {
        self.outcomes.iter().filter(|o| !o.applied).collect()
    }
}

/// Everything [`PolicyEngine`] loaders can be given beyond the document: the checks the document names as
/// `external`, where relative paths resolve, how safety models reach their server and how judge model names
/// are resolved.
#[derive(Default)]
pub struct PolicyOptions {
    /// Checks named by `{"type": "external"}` entries.
    pub external: HashMap<String, DynCheck>,
    /// Directory relative paths (`policy_file` of a judge, the JSONL audit `path`) resolve against.
    pub base_dir: Option<PathBuf>,
    /// Transport for `llama_guard` / `shieldgemma` checks and `ollama:` judges (default: the shared reqwest transport).
    pub transport: Option<DynTransport>,
    /// Maps a judge's `model` to a model object (the host's registry); without it only `ollama:<tag>` models work.
    pub model_resolver: Option<ModelResolver>,
    /// Digest of the raw document bytes (a file loader sets it); mixed into the policy digest.
    pub raw_digest: Option<String>,
}

/// Maps a judge `model` name to a [`ChatModel`].
pub type ModelResolver = Arc<dyn Fn(&str) -> Option<Arc<dyn ChatModel>> + Send + Sync>;

/// The deepest nesting of objects and lists a policy document may have.
pub const MAX_POLICY_DEPTH: usize = 32;
/// The largest policy document (and judge `policy_file`) in bytes.
pub const MAX_POLICY_BYTES: usize = 1_000_000;


impl RuleOutcome {
    fn bare(rule_id: &str, action: Action, applied: bool, reason: &str) -> Self {
        Self { rule_id: rule_id.into(), action, applied, check: None, decision: None, categories: vec![], score: None, reason: reason.into(), replacement: None, cached: false, tokens: None, skipped: None, error_type: None, source: None, backend: None, latency_ms: None }
    }
}

/// The policy engine.
pub struct PolicyEngine {
    name: Option<String>,
    digest: String,
    mode: Mode,
    default_tool_block: bool,
    check_timeout: Option<Duration>,
    stage_timeout: Option<Duration>,
    on_error: OnErrorMode,
    shadow_budget: Option<ShadowBudget>,
    spend: Mutex<SpendTable>,
    audit_allows: bool,
    rules: Vec<Rule>,
    sinks: Vec<Arc<dyn AuditSink>>,
    audit_required: bool,
    audit_errors: std::sync::atomic::AtomicU64,
}

fn strs(v: Option<OneOrMany>) -> Vec<String> {
    v.map(OneOrMany::into_vec).unwrap_or_default()
}

fn valid_rule_id(id: &str) -> bool {
    let mut it = id.chars();
    matches!(it.next(), Some(c) if c.is_ascii_alphanumeric()) && id.len() <= 64 && it.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn positive_secs(v: Option<f64>, path: &str) -> std::result::Result<Option<Duration>, PolicyError> {
    match v {
        None => Ok(None),
        Some(s) if s.is_finite() && s > 0.0 => Ok(Some(Duration::from_secs_f64(s))),
        Some(_) => Err(PolicyError::new("must be a positive number.", path)),
    }
}

fn json_depth(v: &Value) -> usize {
    let mut stack = vec![(v, 1usize)];
    let mut deepest = 0;
    while let Some((n, d)) = stack.pop() {
        deepest = deepest.max(d);
        match n {
            Value::Array(a) => stack.extend(a.iter().map(|c| (c, d + 1))),
            Value::Object(m) => stack.extend(m.values().map(|c| (c, d + 1))),
            _ => {}
        }
    }
    deepest
}

/// Read a regular file of at most [`MAX_POLICY_BYTES`]: the path is resolved once (symbolic links such as a
/// Kubernetes ConfigMap mount are followed), a FIFO, device or directory is refused, and the size cap counts the
/// bytes actually read.
fn read_regular_file(path: &Path) -> std::result::Result<(Vec<u8>, PathBuf), PolicyError> {
    use std::io::Read;
    let name = format!("{:?}", path.display().to_string());
    let real = std::fs::canonicalize(path).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { PolicyError::new(format!("policy file {name} does not exist."), "") } else { PolicyError::new(format!("cannot read policy file {name} ({:?}).", e.kind()), "") })?;
    let file = std::fs::File::open(&real).map_err(|e| PolicyError::new(format!("cannot read policy file {name} ({:?}).", e.kind()), ""))?;
    let meta = file.metadata().map_err(|e| PolicyError::new(format!("cannot read policy file {name} ({:?}).", e.kind()), ""))?;
    if !meta.is_file() {
        return Err(PolicyError::new(format!("policy file {name} is not a regular file."), ""));
    }
    let mut buf = Vec::new();
    file.take(MAX_POLICY_BYTES as u64 + 1).read_to_end(&mut buf).map_err(|e| PolicyError::new(format!("cannot read policy file {name} ({:?}).", e.kind()), ""))?;
    if buf.len() > MAX_POLICY_BYTES {
        return Err(PolicyError::new(format!("{name} is larger than {MAX_POLICY_BYTES} bytes."), ""));
    }
    Ok((buf, real))
}

/// Everything the check builders need beyond the check's own options.
struct BuildCtx<'a> {
    base_dir: Option<&'a Path>,
    transport: DynTransport,
    resolver: Option<&'a ModelResolver>,
    file_digests: BTreeMap<String, String>,
}

fn secs(v: Option<f64>, at: &str) -> std::result::Result<Option<Duration>, PolicyError> {
    positive_secs(v, &format!("{at}.timeout"))
}

fn on_error_of(m: Option<OnErrorMode>) -> OnError {
    match m {
        None | Some(OnErrorMode::Block) => OnError::Block,
        Some(OnErrorMode::Allow) => OnError::Allow,
        Some(OnErrorMode::Review) => OnError::Review,
    }
}

/// `(timeout, max_output_tokens, context_tokens, on_error, keep_alive, logprobs, cache)` of a safety-model check document.
type SafetyOpts = (Option<f64>, Option<u32>, Option<usize>, Option<OnErrorMode>, Option<Value>, Option<bool>, Option<bool>);

#[allow(clippy::too_many_arguments)]
fn safety_check(
    name: &str,
    at: &str,
    adapter: Arc<dyn SafetyAdapter>,
    model: Option<String>,
    default_model: &str,
    base_url: Option<String>,
    api: Option<String>,
    cx: &BuildCtx<'_>,
    opts: SafetyOpts,
) -> std::result::Result<DynCheck, PolicyError> {
    let (timeout, max_output, ctx_tokens, on_error, keep_alive, logprobs, cache) = opts;
    let model = model.unwrap_or_else(|| default_model.to_string());
    let err = |e: NexuraError| PolicyError::new(format!("invalid options: {e}"), at.to_string());
    let backend: Arc<dyn SafetyBackend> = match api.as_deref().unwrap_or("ollama") {
        "ollama" => {
            let mut b = OllamaGenerate::new(cx.transport.clone(), &model, base_url.as_deref().unwrap_or("")).map_err(err)?;
            if let Some(k) = keep_alive {
                b = b.with_keep_alive(k);
            }
            Arc::new(b)
        }
        "openai" => {
            if keep_alive.is_some() {
                return Err(PolicyError::new("invalid options: keep_alive is only for api: ollama.", at.to_string()));
            }
            Arc::new(OpenAiCompletions::new(cx.transport.clone(), model.strip_prefix("ollama:").unwrap_or(&model), base_url.as_deref().unwrap_or("")).map_err(err)?)
        }
        other => return Err(PolicyError::new(format!("invalid options: api must be 'ollama' or 'openai', got {other:?}."), at.to_string())),
    };
    let mut b = SafetyModelCheck::builder(adapter, backend).name(name).on_error(on_error_of(on_error));
    if let Some(t) = secs(timeout, at)? {
        b = b.timeout(t);
    }
    if let Some(n) = max_output {
        b = b.max_output_tokens(n);
    }
    if let Some(n) = ctx_tokens {
        b = b.context_tokens(n);
    }
    if let Some(l) = logprobs {
        b = b.logprobs(l);
    }
    if cache == Some(false) {
        b = b.no_cache();
    }
    Ok(Arc::new(b.build().map_err(err)?))
}

fn build_check(name: &str, c: CheckDoc, cx: &mut BuildCtx<'_>, external: &mut HashMap<String, DynCheck>) -> std::result::Result<DynCheck, PolicyError> {
    let at = format!("checks.{name}");
    let invalid = |e: NexuraError| PolicyError::new(format!("invalid options: {e}"), at.clone());
    Ok(match c {
        CheckDoc::Pii { kinds, action, mask } => {
            let act = match action.as_deref() {
                None | Some("block") => PiiAction::Block,
                Some("redact") => PiiAction::Redact,
                Some(o) => return Err(PolicyError::new(format!("pii action must be 'block' or 'redact', got {o:?}."), format!("{at}.action"))),
            };
            let k: Option<Vec<&str>> = kinds.as_ref().map(|v| v.iter().map(String::as_str).collect());
            let chk = PiiCheck::new(k.as_deref(), act, mask.unwrap_or_else(|| "[REDACTED:{kind}]".into())).map_err(|e| PolicyError::new(e.to_string(), at.clone()))?;
            Arc::new(chk.named(name.to_string()))
        }
        CheckDoc::Injection { threshold, extra_patterns } => {
            let chk = InjectionCheck::new(threshold.unwrap_or(0.5), &extra_patterns).map_err(|e| PolicyError::new(e.to_string(), at.clone()))?;
            Arc::new(chk.named(name.to_string()))
        }
        CheckDoc::Length { chars, tokens } => Arc::new(GuardrailPrefilter::length(chars, tokens).map_err(invalid)?.named(name)),
        CheckDoc::Topics { keywords, deny } => {
            let (k, d): (Vec<&str>, Vec<&str>) = (keywords.iter().map(String::as_str).collect(), deny.iter().map(String::as_str).collect());
            Arc::new(GuardrailPrefilter::topics(&k, &d).map_err(invalid)?.named(name))
        }
        CheckDoc::JsonOnly {} => Arc::new(GuardrailPrefilter::json_only().named(name)),
        CheckDoc::LlamaGuard { model, base_url, api, timeout, max_output_tokens, context_tokens, on_error, keep_alive, logprobs, zero_price: _, cache, categories } => {
            let m = model.clone().unwrap_or_else(|| "llama-guard3:1b".into());
            let cats: Option<Vec<&str>> = categories.as_ref().map(|v| v.iter().map(String::as_str).collect());
            let adapter = Arc::new(LlamaGuard::for_model(&m, cats.as_deref()).map_err(invalid)?);
            safety_check(name, &at, adapter, model, "llama-guard3:1b", base_url, api, cx, (timeout, max_output_tokens, context_tokens, on_error, keep_alive, logprobs, cache))?
        }
        CheckDoc::Shieldgemma { model, base_url, api, timeout, max_output_tokens, context_tokens, on_error, keep_alive, logprobs, zero_price: _, cache, harms, threshold } => {
            let h: Option<Vec<&str>> = harms.as_ref().map(|v| v.iter().map(String::as_str).collect());
            let adapter = Arc::new(ShieldGemma::new(h.as_deref(), threshold.unwrap_or(0.5)).map_err(invalid)?);
            safety_check(name, &at, adapter, model, "shieldgemma:2b", base_url, api, cx, (timeout, max_output_tokens, context_tokens, on_error, keep_alive, logprobs, cache))?
        }
        CheckDoc::GraniteGuardian(_) => return Err(PolicyError::new("check type 'granite_guardian' is not implemented in the Rust port (llama_guard and shieldgemma are).", at)),
        CheckDoc::Nemotron(_) => return Err(PolicyError::new("check type 'nemotron' is not implemented in the Rust port (llama_guard and shieldgemma are).", at)),
        CheckDoc::Judge { model, policy, policy_file, categories, timeout, max_output_tokens, on_error, context_tokens, api, base_url, cache } => {
            let Some(model) = model.filter(|m| !m.trim().is_empty()) else { return Err(PolicyError::new("a judge needs a model name.", format!("{at}.model"))) };
            let mut policy = policy;
            if let Some(pf) = policy_file {
                if pf.is_empty() {
                    return Err(PolicyError::new("must be a file path.", format!("{at}.policy_file")));
                }
                let mut path = PathBuf::from(&pf);
                if path.is_relative() {
                    if let Some(b) = cx.base_dir {
                        path = b.join(path);
                    }
                }
                let (raw, _) = read_regular_file(&path).map_err(|e| PolicyError::new(e.message, format!("{at}.policy_file")))?;
                cx.file_digests.insert(format!("{name}:policy_file"), hex::encode(Sha256::digest(&raw)));
                policy = Some(String::from_utf8(raw).map_err(|_| PolicyError::new("the policy file is not UTF-8 text.", format!("{at}.policy_file")))?);
            }
            let ctx_tokens = context_tokens.unwrap_or(crate::judge::DEFAULT_CONTEXT_TOKENS);
            let chat: Arc<dyn ChatModel> = match cx.resolver.and_then(|r| r(&model)) {
                Some(m) => m,
                None => match model.strip_prefix("ollama:") {
                    Some(tag) if api.as_deref().unwrap_or("ollama") == "ollama" => Arc::new(OllamaChatModel::new(cx.transport.clone(), tag, base_url.as_deref().unwrap_or("")).map_err(invalid)?.with_context_tokens(ctx_tokens)),
                    _ => return Err(PolicyError::new(format!("the judge model {model:?} cannot be resolved: give PolicyOptions::model_resolver or use an ollama:<tag> model."), format!("{at}.model"))),
                },
            };
            let mut b = JudgeCheck::builder(chat).name(name).on_error(on_error_of(on_error)).context_tokens(ctx_tokens);
            if let Some(p) = policy {
                b = b.policy(p);
            }
            if let Some(c) = categories {
                b = b.categories(c);
            }
            if let Some(t) = secs(timeout, &at)? {
                b = b.timeout(t);
            }
            if let Some(n) = max_output_tokens {
                b = b.max_output_tokens(n);
            }
            if cache == Some(false) {
                b = b.no_cache();
            }
            Arc::new(b.build().map_err(invalid)?)
        }
        CheckDoc::External {} => external.remove(name).ok_or_else(|| PolicyError::new("external check was not supplied to the engine.", at.clone()))?,
    })
}

impl PolicyEngine {
    /// Parse and validate a JSON policy. `external` supplies the checks named by `{"type": "external"}`.
    pub fn from_json(json: &str, external: HashMap<String, DynCheck>) -> std::result::Result<Self, PolicyError> {
        Self::from_json_with(json, PolicyOptions { external, ..Default::default() })
    }

    /// Parse and validate a JSON policy with every loader option (see [`PolicyOptions`]).
    pub fn from_json_with(json: &str, opts: PolicyOptions) -> std::result::Result<Self, PolicyError> {
        let value = parse_strict_json(json).map_err(|e| PolicyError::new(format!("invalid JSON: {e}"), ""))?;
        Self::from_value(value, json.as_bytes(), opts)
    }

    /// Build a policy from an already parsed document; `raw` is the text the digest covers.
    pub fn from_value(value: Value, raw: &[u8], mut opts: PolicyOptions) -> std::result::Result<Self, PolicyError> {
        if json_depth(&value) > MAX_POLICY_DEPTH {
            return Err(PolicyError::new(format!("the document is nested deeper than {MAX_POLICY_DEPTH} levels."), ""));
        }
        let mut digest_src = Sha256::new();
        digest_src.update(raw);
        let doc: PolicyDoc = serde_json::from_value(value).map_err(|e| PolicyError::new(e.to_string(), ""))?;
        let mut cx = BuildCtx {
            base_dir: opts.base_dir.as_deref(),
            transport: opts.transport.clone().unwrap_or_else(nexura_core::http::ReqwestTransport::shared),
            resolver: opts.model_resolver.as_ref(),
            file_digests: BTreeMap::new(),
        };
        let mut engine = Self::build(doc, &mut opts.external, &mut cx)?;
        // The digest covers the document bytes and the contents of every judge policy_file it names.
        for (k, v) in &cx.file_digests {
            digest_src.update([0u8]);
            digest_src.update(format!("{k}={v}").as_bytes());
        }
        engine.digest = hex::encode(digest_src.finalize());
        Ok(engine)
    }

    /// Parse and validate a YAML policy (feature `yaml`; `serde_norway`). Same document model as JSON; additionally
    /// anchors and aliases (`&` / `*`, which can expand a few hundred bytes into millions of values) and duplicate
    /// keys are refused.
    #[cfg(feature = "yaml")]
    pub fn from_yaml(text: &str, opts: PolicyOptions) -> std::result::Result<Self, PolicyError> {
        let value = crate::yaml::parse_yaml(text)?;
        Self::from_value(value, text.as_bytes(), opts)
    }

    /// Load a policy file: `.json`, or `.yaml` / `.yml` (feature `yaml`). Relative paths inside the document
    /// resolve against the file's directory (after symbolic links are resolved) unless `opts.base_dir` is set.
    pub fn load_file(path: impl AsRef<Path>, mut opts: PolicyOptions) -> std::result::Result<Self, PolicyError> {
        let path = path.as_ref();
        let ext = |p: &Path| p.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
        let suffix = ext(path);
        if !matches!(suffix.as_str(), "json" | "yaml" | "yml") {
            return Err(PolicyError::new(format!("{:?}: a policy file must end in .json, .yaml or .yml.", path.display().to_string()), ""));
        }
        let (raw, real) = read_regular_file(path)?;
        if !matches!(ext(&real).as_str(), "json" | "yaml" | "yml") {
            return Err(PolicyError::new(format!("{:?} resolves to {:?}: a policy file must end in .json, .yaml or .yml.", path.display().to_string(), real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()), ""));
        }
        let text = String::from_utf8(raw).map_err(|_| PolicyError::new(format!("{:?} is not UTF-8 text.", path.display().to_string()), ""))?;
        if opts.base_dir.is_none() {
            opts.base_dir = real.parent().map(Path::to_path_buf);
        }
        match suffix.as_str() {
            "json" => Self::from_json_with(&text, opts),
            #[cfg(feature = "yaml")]
            _ => Self::from_yaml(&text, opts),
            #[cfg(not(feature = "yaml"))]
            _ => Err(PolicyError::new("YAML policies need the `yaml` cargo feature of nexura-guardrails (or use JSON).", "")),
        }
    }

    fn build(doc: PolicyDoc, external: &mut HashMap<String, DynCheck>, cx: &mut BuildCtx<'_>) -> std::result::Result<Self, PolicyError> {
        if doc.version != 1 {
            return Err(PolicyError::new("version must be 1.", "version"));
        }
        let mut checks: HashMap<String, DynCheck> = HashMap::new();
        for (name, c) in doc.checks {
            if name.is_empty() || name.chars().count() > 64 {
                return Err(PolicyError::new("check names must be 1-64 characters.", "checks"));
            }
            let built = build_check(&name, c, cx, external)?;
            checks.insert(name, built);
        }
        let mut seen = std::collections::HashSet::new();
        let mut rules = Vec::new();
        for (i, r) in doc.rules.into_iter().enumerate() {
            let at = format!("rules[{i}]");
            if !valid_rule_id(&r.id) {
                return Err(PolicyError::new("id must match ^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$.", format!("{at}.id")));
            }
            if !seen.insert(r.id.clone()) {
                return Err(PolicyError::new(format!("duplicate rule id {:?}.", r.id), format!("{at}.id")));
            }
            let action = Action::parse(&r.action).ok_or_else(|| PolicyError::new(format!("unknown action {:?}; use allow, warn, scrub (redact), require_approval, block or fail.", r.action), format!("{at}.action")))?;
            if r.check.is_some() && r.checks.is_some() {
                return Err(PolicyError::new("give check or checks, not both.", at));
            }
            let names = strs(r.checks.or(r.check));
            if let Some(dup) = names.iter().enumerate().find(|(j, n)| names[..*j].contains(n)) {
                return Err(PolicyError::new(format!("check {:?} is named twice.", dup.1), format!("{at}.checks[{}]", dup.0)));
            }
            let mode = match r.mode.as_deref() {
                None | Some("tiered") => RuleMode::Tiered,
                Some("parallel") => RuleMode::Parallel,
                Some(m @ ("enforce" | "shadow")) => {
                    return Err(PolicyError::new(format!("a rule's mode says how its checks run ('tiered' or 'parallel'); for a {m} rule use enforcement: {m}."), format!("{at}.mode")));
                }
                Some(_) => return Err(PolicyError::new("mode must be 'tiered' or 'parallel'.", format!("{at}.mode"))),
            };
            let mut rule_checks = Vec::new();
            for (j, n) in names.iter().enumerate() {
                rule_checks.push(checks.get(n).cloned().ok_or_else(|| PolicyError::new(format!("unknown check {n:?}."), format!("{at}.checks[{j}]")))?);
            }
            let when = Self::build_when(r.when, &format!("{at}.when"))?;
            match action {
                Action::Scrub => {
                    if rule_checks.is_empty() {
                        return Err(PolicyError::new("scrub needs checks.", format!("{at}.action")));
                    }
                    if when.stage.is_empty() || !when.stage.iter().all(|s| matches!(s, Stage::ModelOutput | Stage::ToolOutput | Stage::Output)) {
                        return Err(PolicyError::new("scrub applies only to model_output, tool_output and output.", format!("{at}.when.stage")));
                    }
                    if mode == RuleMode::Parallel && rule_checks.len() > 1 {
                        return Err(PolicyError::new("a scrub rule runs its checks tiered: a redaction feeds the next check (parallel checks cannot merge rewrites).", format!("{at}.mode")));
                    }
                }
                Action::RequireApproval => {
                    if !rule_checks.is_empty() {
                        return Err(PolicyError::new("require_approval takes no checks (an approval gate must be deterministic).", format!("{at}.checks")));
                    }
                    if when.stage != [Stage::ToolInput] {
                        return Err(PolicyError::new("require_approval applies only to tool_input.", format!("{at}.when.stage")));
                    }
                }
                Action::Allow if !rule_checks.is_empty() => {
                    return Err(PolicyError::new("allow takes no checks.", format!("{at}.checks")));
                }
                _ => {}
            }
            if mode == RuleMode::Parallel && rule_checks.len() > 1 {
                // The group's verdict is its first blocking member (or an error/review as `Parallel` defines).
                let group = Parallel::new(rule_checks, ParallelMode::AnyBlock).map_err(|e| PolicyError::new(e.to_string(), at.clone()))?.named(r.id.clone());
                rule_checks = vec![Arc::new(group)];
            }
            rules.push(Rule { id: r.id, when, checks: rule_checks, action, enforcement: r.enforcement.unwrap_or(doc.mode), on_error: r.on_error.unwrap_or(doc.on_error) });
        }
        let mut sinks: Vec<Arc<dyn AuditSink>> = Vec::new();
        let (mut audit_allows, mut audit_required) = (doc.audit_allows, false);
        if let Some(a) = doc.audit {
            if a.capture_content == Some(true) {
                return Err(PolicyError::new("capture_content is not supported: audit records never hold content.", "audit.capture_content"));
            }
            match (a.sink.as_deref().unwrap_or("none"), a.path) {
                ("jsonl", Some(p)) => {
                    let mut path = PathBuf::from(&p);
                    if path.is_relative() {
                        if let Some(b) = cx.base_dir {
                            path = b.join(path);
                        }
                    }
                    sinks.push(Arc::new(JsonlAuditSink::new(path)));
                }
                ("jsonl", None) => return Err(PolicyError::new("the jsonl sink needs a path.", "audit.path")),
                ("none", Some(_)) => return Err(PolicyError::new("path needs sink: jsonl.", "audit.path")),
                ("none", None) => {}
                (o, _) => return Err(PolicyError::new(format!("unknown audit sink {o:?}; use 'jsonl' or 'none'."), "audit.sink")),
            }
            audit_allows = a.audit_allows.unwrap_or(audit_allows);
            audit_required = a.required.unwrap_or(false);
        }
        let (check_timeout, stage_timeout) = match doc.timeouts {
            Some(t) => (positive_secs(t.check_seconds, "timeouts.check_seconds")?, positive_secs(t.stage_seconds, "timeouts.stage_seconds")?),
            None => (None, None),
        };
        let shadow_budget = doc.shadow_budget.map(ShadowBudget::from_doc).transpose()?;
        Ok(Self {
            name: doc.name,
            digest: String::new(),
            mode: doc.mode,
            default_tool_block: doc.default_tool_action == DefaultToolAction::Block,
            check_timeout,
            stage_timeout,
            on_error: doc.on_error,
            shadow_budget,
            spend: Mutex::new(SpendTable::default()),
            audit_allows,
            rules,
            sinks,
            audit_required,
            audit_errors: std::sync::atomic::AtomicU64::new(0),
        })
    }

    fn build_when(w: Option<WhenDoc>, at: &str) -> std::result::Result<When, PolicyError> {
        let Some(w) = w else { return Ok(When::default()) };
        let mut stage = Vec::new();
        for s in strs(w.stage) {
            let st = Stage::parse(&s).filter(|st| POLICY_STAGES.contains(st)).ok_or_else(|| PolicyError::new(format!("unknown stage {s:?}."), format!("{at}.stage")))?;
            if !stage.contains(&st) {
                stage.push(st);
            }
        }
        let mut effect = Vec::new();
        for e in strs(w.effect) {
            let eff = match e.as_str() {
                "pure" | "read" => ToolEffect::Pure,
                "idempotent" => ToolEffect::Idempotent,
                "non_idempotent" => ToolEffect::NonIdempotent,
                "reconcilable" => ToolEffect::Reconcilable,
                o => return Err(PolicyError::new(format!("unknown effect class {o:?}."), format!("{at}.effect"))),
            };
            if !effect.contains(&eff) {
                effect.push(eff);
            }
        }
        let mut args = Vec::new();
        for (path, ops) in &w.args {
            args.push(ArgCondition::new(path, ops, &format!("{at}.args[{path:?}]"))?);
        }
        let when = When { stage, tools: strs(w.tool), origin: strs(w.origin), toolset: strs(w.toolset), effect, agents: strs(w.agent), args };
        for (n, v) in [("tool", &when.tools), ("origin", &when.origin), ("toolset", &when.toolset), ("agent", &when.agents)] {
            if v.iter().any(String::is_empty) {
                return Err(PolicyError::new(format!("every {n} pattern must be a non-empty string."), format!("{at}.{n}")));
            }
        }
        // An absent `stage` means all six stages (as in Python), so tool filters need an explicit tool stage.
        if when.filters_tools() && (when.stage.is_empty() || !when.stage.iter().all(|s| matches!(s, Stage::ToolInput | Stage::ToolOutput))) {
            return Err(PolicyError::new("tool, origin, toolset, effect and args only apply to tool calls; name only tool_input and tool_output in stage.", at));
        }
        Ok(when)
    }

    /// Add an audit sink.
    pub fn with_sink(mut self, sink: Arc<dyn AuditSink>) -> Self {
        self.sinks.push(sink);
        self
    }

    /// Fail the evaluation (fail closed) when an audit sink errors.
    pub fn audit_required(mut self, on: bool) -> Self {
        self.audit_required = on;
        self
    }

    /// Policy name.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// sha256 of the policy JSON text.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Number of audit sink failures so far.
    pub fn audit_errors(&self) -> u64 {
        self.audit_errors.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Shadow-model tokens spent so far, over every run this engine remembers.
    pub fn shadow_tokens_used(&self) -> u64 {
        self.spend.lock().by_run.values().map(|s| s.tokens).sum()
    }

    /// Shadow-model tokens spent so far in one run.
    pub fn shadow_tokens_used_in(&self, run_id: &str) -> u64 {
        self.spend.lock().by_run.get(run_id).map_or(0, |s| s.tokens)
    }

    /// Deterministic, synchronous: does an *enforced* `require_approval` rule match this call?
    pub fn call_needs_approval(&self, agent: Option<&str>, tool: &ToolFacts, arguments: &Value) -> bool {
        self.rules.iter().any(|r| r.action == Action::RequireApproval && r.enforcement == Mode::Enforce && r.when.matches(Stage::ToolInput, agent, Some(tool), Some(arguments), false, false))
    }

    /// Evaluate `req` against the rules of its stage, audit every triggered outcome and return the decision.
    ///
    /// With `timeouts.stage_seconds` the rules of the stage are bounded as a whole: when the bound passes, the
    /// stage is blocked by the synthetic rule `stage_timeout` (error type `TimeoutError`), or allowed when the
    /// policy's `on_error` is `allow`; a shadow policy reports instead of applying.
    pub async fn evaluate(&self, ctx: &ExecutionContext, req: &PolicyRequest) -> Result<PolicyDecision> {
        let item = CheckInput { stage: req.stage, text: req.text.clone(), role: req.role, tool_name: req.tool.as_ref().map(|t| t.name.clone()), context: req.context.clone() };
        let work = self.evaluate_rules(ctx, req, &item);
        let outcomes = match self.stage_timeout {
            None => work.await?,
            Some(t) => match tokio::time::timeout(t, work).await {
                Ok(r) => r?,
                Err(_) if self.on_error == OnErrorMode::Allow => Vec::new(),
                Err(_) => {
                    let mut o = RuleOutcome::bare("stage_timeout", Action::Block, self.mode == Mode::Enforce, "the policy took longer than timeouts.stage_seconds");
                    o.error_type = Some("TimeoutError".into());
                    vec![o]
                }
            },
        };
        // The most severe applied action wins (first on ties).
        let winner = outcomes.iter().filter(|o| o.applied && o.action.severity() > 0).fold(None::<&RuleOutcome>, |best, o| match best {
            Some(b) if b.action.severity() >= o.action.severity() => Some(b),
            _ => Some(o),
        });
        let decision = match winner {
            Some(w) => PolicyDecision { stage: req.stage, action: w.action, rule_id: Some(w.rule_id.clone()), reason: w.reason.clone(), replacement: w.replacement.clone(), categories: w.categories.clone(), outcomes: outcomes.clone() },
            None => PolicyDecision { stage: req.stage, action: Action::Allow, rule_id: None, reason: String::new(), replacement: None, categories: vec![], outcomes: outcomes.clone() },
        };
        self.audit(ctx, req, &outcomes).await?;
        Ok(decision)
    }

    async fn evaluate_rules(&self, ctx: &ExecutionContext, req: &PolicyRequest, item: &CheckInput) -> Result<Vec<RuleOutcome>> {
        let mut outcomes: Vec<RuleOutcome> = Vec::new();
        let mut allow_matched = false;
        let mut allow_matched_shadow = false;
        for rule in &self.rules {
            let is_allow = rule.action == Action::Allow;
            if !rule.when.matches(req.stage, req.agent.as_deref(), req.tool.as_ref(), req.arguments.as_ref(), is_allow, false) {
                continue;
            }
            let shadow = rule.enforcement == Mode::Shadow;
            if is_allow {
                if shadow {
                    allow_matched_shadow = true;
                } else {
                    allow_matched = true;
                }
                if self.audit_allows {
                    outcomes.push(RuleOutcome::bare(&rule.id, rule.action, !shadow, "allowlist entry matched"));
                }
                continue;
            }
            if rule.checks.is_empty() {
                outcomes.push(RuleOutcome::bare(&rule.id, rule.action, !shadow, &format!("rule {} matched", rule.id)));
                continue;
            }
            if let Some(o) = self.run_rule(ctx, req, rule, item, shadow).await? {
                outcomes.push(o);
            }
        }
        if self.default_tool_block && req.stage == Stage::ToolInput && req.tool.is_some() && !allow_matched {
            // Shadow-only allow entries do not count as allowing in enforce mode.
            let shadow = self.mode == Mode::Shadow;
            let reason = if allow_matched_shadow { "no enforced allow rule matched this tool call" } else { "no allow rule matched this tool call" };
            outcomes.push(RuleOutcome::bare("default_tool_action", Action::Block, !shadow, reason));
        }
        Ok(outcomes)
    }

    fn reserve(&self, run: &str, estimate: u64) -> Option<()> {
        let budget = self.shadow_budget.as_ref()?;
        let mut t = self.spend.lock();
        let s = t.entry(run);
        if budget.exceeded(s.tokens + s.reserved + estimate) {
            return None;
        }
        s.reserved += estimate;
        Some(())
    }

    /// The verdict of `check` for `current`: replayed from the journal when it has one, else asked of the check
    /// (and journaled before anything acts on it).
    async fn verdict_for(&self, ctx: &ExecutionContext, req: &PolicyRequest, rule: &Rule, check: &DynCheck, current: &CheckInput) -> Result<(Verdict, Option<&'static str>)> {
        let journaled = !check.deterministic() && req.journal.is_some();
        let mut keyed: Option<(String, Value)> = None;
        if let (true, Some(j)) = (journaled, req.journal.as_ref()) {
            let on_tool = matches!(req.stage, Stage::ToolInput | Stage::ToolOutput);
            let parts = VerdictParts {
                policy_digest: self.digest.clone(),
                rule_id: rule.id.clone(),
                check: check.name().to_string(),
                stage: req.stage.as_str().to_string(),
                step: j.step.clone(),
                text: current.text.clone(),
                agent: req.agent.clone(),
                tool: if on_tool { req.tool.as_ref().map(|t| t.name.clone()) } else { None },
                origin: if on_tool { req.tool.as_ref().and_then(|t| t.origin.clone()) } else { None },
                occurrence: if on_tool { j.occurrence } else { 0 },
            };
            let (identity, key) = (verdict_identity(&parts), verdict_key(&parts));
            if let Some(v) = j.journal.recorded(&key, &identity).await.as_ref().and_then(verdict_from_record) {
                return Ok((v, Some("journal")));
            }
            keyed = Some((key, identity));
        }
        let v = run_check(check.as_ref(), ctx, current, self.check_timeout).await;
        if let (Some((key, identity)), Some(j)) = (keyed, req.journal.as_ref()) {
            // Recorded (and, in a durable run, committed) before the engine acts on it.
            j.journal.record(&key, verdict_record(&v, &identity)).await?;
        }
        Ok((v, None))
    }

    async fn run_rule(&self, ctx: &ExecutionContext, req: &PolicyRequest, rule: &Rule, item: &CheckInput, shadow: bool) -> Result<Option<RuleOutcome>> {
        let run_key = ctx.run_id.clone().unwrap_or_default();
        let mut current = item.clone();
        let mut replacement: Option<String> = None;
        let mut tokens: u64 = 0;
        for check in &rule.checks {
            // A shadow model check is metered against `shadow_budget` (per run): the tokens already used, those
            // reserved by checks still running and an estimate for this text must fit, else it is skipped.
            let metered = shadow && !check.deterministic() && self.shadow_budget.is_some();
            let estimate = if metered { (estimate_tokens(&current.text) + estimate_tokens(current.context.as_deref().unwrap_or(""))) as u64 } else { 0 };
            if metered && self.reserve(&run_key, estimate).is_none() {
                let mut o = RuleOutcome::bare(&rule.id, rule.action, false, "shadow check skipped: shadow budget exhausted");
                o.check = Some(check.name().to_string());
                o.skipped = Some("shadow_budget".into());
                return Ok(Some(o));
            }
            let result = self.verdict_for(ctx, req, rule, check, &current).await;
            let (v, source) = match result {
                Ok(r) => r,
                Err(e) => {
                    if metered {
                        self.spend.lock().entry(&run_key).reserved -= estimate;
                    }
                    return Err(e);
                }
            };
            let fresh = !v.cached && source.is_none();
            let reported = if fresh { v.usage.as_ref().and_then(|u| u.total_tokens.or_else(|| (u.prompt_tokens.is_some() || u.completion_tokens.is_some()).then(|| u.prompt_tokens.unwrap_or(0) + u.completion_tokens.unwrap_or(0)))) } else { None };
            // An unknown usage is never counted as zero: the estimate stands in for it.
            let used = reported.unwrap_or(if fresh && metered { estimate } else { 0 });
            tokens += reported.unwrap_or(0);
            if metered {
                let mut t = self.spend.lock();
                let s = t.entry(&run_key);
                s.reserved -= estimate;
                s.tokens += used;
            }
            let finding = match v.decision {
                Decision::Allow => false,
                Decision::Error if !v.is_hard_error() && rule.on_error == OnErrorMode::Allow => false,
                _ => true,
            };
            if v.decision == Decision::Rewrite {
                if let Some(r) = &v.replacement {
                    current.text = r.clone();
                    replacement = Some(r.clone());
                }
            }
            if !finding {
                continue;
            }
            let mut action = rule.action;
            let mut rep = None;
            if action == Action::Scrub {
                if replacement.is_some() {
                    rep = replacement.clone();
                } else {
                    // The check refused instead of redacting: scrubbing is impossible, fail closed.
                    action = Action::Block;
                }
            }
            if matches!(v.decision, Decision::Error | Decision::Review) && action.severity() < Action::Block.severity() && action != Action::Warn {
                action = Action::Block;
            }
            let reason = if v.reason.is_empty() { format!("check {} flagged the content", v.check) } else { v.reason.clone() };
            return Ok(Some(RuleOutcome {
                rule_id: rule.id.clone(),
                action,
                applied: !shadow,
                check: Some(v.check.clone()),
                decision: Some(v.decision),
                categories: v.categories.clone(),
                score: v.score,
                reason,
                replacement: rep,
                cached: v.cached,
                tokens: (tokens > 0).then_some(tokens),
                skipped: None,
                error_type: v.evidence.get("error_type").and_then(Value::as_str).map(String::from),
                source: source.map(String::from),
                backend: Some(v.backend.clone()),
                latency_ms: Some(v.latency_ms),
            }));
        }
        Ok(None)
    }

    async fn audit(&self, ctx: &ExecutionContext, req: &PolicyRequest, outcomes: &[RuleOutcome]) -> Result<()> {
        if self.sinks.is_empty() {
            return Ok(());
        }
        for o in outcomes {
            if o.action == Action::Allow && !self.audit_allows {
                continue;
            }
            let rec = AuditRecord {
                stage: req.stage.as_str().into(),
                action: o.action.as_str().into(),
                rule_id: Some(o.rule_id.clone()),
                check: o.check.clone(),
                backend: o.backend.clone(),
                decision: o.decision.map(|d| d.as_str().to_string()),
                categories: o.categories.clone(),
                score: o.score,
                latency_ms: o.latency_ms,
                cached: o.cached,
                error_type: o.error_type.clone(),
                run_id: ctx.run_id.clone(),
                agent: req.agent.clone(),
                tool: req.tool.as_ref().map(|t| t.name.clone()),
                tool_call_id: req.tool_call_id.clone(),
                policy: self.name.clone(),
                policy_digest: Some(self.digest.clone()),
                timestamp: now(),
                mode: if o.applied { Mode::Enforce.as_str() } else { Mode::Shadow.as_str() }.into(),
                applied: o.applied,
                tokens: o.tokens,
                skipped: o.skipped.clone(),
            };
            for sink in &self.sinks {
                if let Err(e) = sink.write(&rec).await {
                    self.audit_errors.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if self.audit_required {
                        return Err(NexuraError::Other(format!("audit sink failed ({:?})", e.kind())));
                    }
                }
            }
        }
        Ok(())
    }
}
