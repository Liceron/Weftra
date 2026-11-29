//! Ready-made guardrail presets, each a one-line constructor with documented defaults.
//!
//! | Preset | Contents | Network |
//! |---|---|---|
//! | [`pii_block`] | PII pre-filter, block: agent input and tool input | none |
//! | [`pii_redact`] | PII pre-filter, redact: agent output and tool output | none |
//! | [`injection_fast`] | injection pre-filter: agent input and tool output | none |
//! | [`safety_local`] | tiered: injection pre-filter, then a local safety model (Llama Guard 3 1B by default, through Ollama) on input; the model on output; the pre-filter on tool output | local |
//! | [`strict_tools`] | tool allowlist, approval for every MCP and OpenAPI tool that is not `pure`, the injection pre-filter on every tool result | none |
//! | [`judge`] | [`JudgeCheck`] with your policy text on input and output | the model |
//!
//! A [`Preset`] holds a check per stage and, when it has tool stages, [`hooks`](Preset::hooks) that apply them to
//! every tool call of a run (also MCP and OpenAPI tools, sub-agents and teams when installed as runner or default
//! hooks). **[`Preset::apply`] alone adds only the agent input and output guardrails: tool calls and tool results
//! are checked only through the hooks**, so also install [`Preset::hooks`]:
//!
//! ```no_run
//! use nexura_guardrails::presets::{pii_block, combine, injection_fast};
//! let preset = combine(vec![pii_block(None).unwrap(), injection_fast(0.5).unwrap()], None).unwrap();
//! // agent_builder = preset.apply(agent_builder);   // agent input/output guardrails ONLY
//! // runner_builder.hooks(preset.hooks().unwrap());  // tool input / tool output checks
//! # let _ = preset;
//! ```
//!
//! The defaults need no model and no network. [`safety_local`] refuses a server that is not on this machine unless
//! `allow_remote` is set, because a remote endpoint receives every checked text and has a different trust and
//! cost profile.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use nexura_agents::{AgentBuilder, DynGuardrail, DynHooks, Hooks, RunContext, ToolInfo};
use nexura_core::http::{DynTransport, ReqwestTransport};
use nexura_core::{ChatModel, ExecutionContext, NexuraError, Result, ToolCall, ToolEffect};
use serde_json::Value;

use crate::adapters::{CheckGuardrail, GuardStage};
use crate::check::{run_check, Check, DynCheck, InjectionCheck, PiiCheck};
use crate::classifier::{is_local_url, OpenAiCompletions, SafetyAdapter, SafetyBackend, SafetyModelCheck, DEFAULT_OLLAMA_URL, DEFAULT_OPENAI_URL};
use crate::compose::{Escalate, Tiered};
use crate::judge::{JudgeBuilder, JudgeCheck};
use crate::llama_guard::LlamaGuard;
use crate::ollama::OllamaGenerate;
use crate::rules::fnmatch;
use crate::shieldgemma::ShieldGemma;
use crate::verdict::{CheckInput, Decision, Role, Stage, Verdict, CATEGORIES};

/// Where a preset's checks run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Network {
    /// Regex only.
    None,
    /// A model on this machine.
    Local,
    /// The chosen model, wherever it runs (including a remote safety-model server).
    Model,
}

impl Network {
    /// `none`, `local` or `model`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Local => "local",
            Self::Model => "model",
        }
    }
}

/// `strict_tools` default: every effect class except `pure` needs approval. `idempotent` means safe to *repeat*
/// after a crash, not free of side effects.
pub const APPROVE_EFFECTS: [ToolEffect; 3] = [ToolEffect::Idempotent, ToolEffect::Reconcilable, ToolEffect::NonIdempotent];
/// Origins whose tools a bare `strict_tools` name pattern may admit.
pub const LOCAL_ORIGINS: [&str; 3] = ["rust:", "builtin:", "agent:"];

fn is_word(s: &str, max: usize) -> bool {
    let mut it = s.chars();
    s.chars().count() <= max && matches!(it.next(), Some(c) if c.is_ascii_alphabetic() || c == '_') && it.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

fn word(s: &str, fallback: &str) -> String {
    if is_word(s, 64) {
        s.to_string()
    } else {
        fallback.to_string()
    }
}

/// The fixed notice a tool rejection gives the agent model: fixed words, the check name, taxonomy category ids and
/// the error type only, never the verdict's free-text reason.
pub fn rejection_message(v: &Verdict, review: bool) -> String {
    let check = word(&v.check, "guardrail");
    if v.decision == Decision::Error {
        let error = word(v.evidence.get("error_type").and_then(Value::as_str).unwrap_or(""), "error");
        return format!("guardrail check '{check}' could not decide ({error}); blocked");
    }
    let cats: Vec<&str> = v.categories.iter().map(String::as_str).filter(|c| CATEGORIES.iter().any(|(id, _)| id == c)).collect();
    let mut text = format!("blocked by guardrail check '{check}'");
    if !cats.is_empty() {
        text.push_str(&format!(" (categories: {})", cats.join(", ")));
    }
    if review {
        text.push_str("; needs human review");
    }
    text
}

fn exec_of(ctx: &RunContext) -> ExecutionContext {
    let mut e = ctx.exec.clone();
    if e.run_id.is_none() {
        e.run_id = Some(ctx.run_id.clone());
    }
    e
}

/// Hooks that run a check on every tool call's arguments and every tool result.
///
/// `tool_input`: a check for the arguments (canonical JSON); anything but `allow` skips the tool and gives the model a
/// fixed notice (a rewrite of arguments counts as a block). `tool_output`: a check for the result text; `rewrite`
/// replaces it (redaction), anything else but `allow` withholds it behind a fixed notice. Errors block (fail closed).
/// The checks' model usage counts for the run.
pub struct ToolCheckHooks {
    tool_input: Option<DynCheck>,
    tool_output: Option<DynCheck>,
}

impl ToolCheckHooks {
    /// Hooks over the given checks; a check must support the stage it is used on.
    pub fn new(tool_input: Option<DynCheck>, tool_output: Option<DynCheck>) -> Result<Self> {
        for (stage, check) in [(Stage::ToolInput, &tool_input), (Stage::ToolOutput, &tool_output)] {
            if let Some(c) = check {
                let stages = c.stages();
                if !stages.is_empty() && !stages.contains(&stage) {
                    return Err(NexuraError::Validation(format!("Check {:?} does not support stage {:?}.", c.name(), stage.as_str())));
                }
            }
        }
        Ok(Self { tool_input, tool_output })
    }

    async fn verdict(&self, check: &DynCheck, ctx: &RunContext, stage: Stage, text: String, role: Role, tool: &str) -> Verdict {
        let item = CheckInput::new(stage, text).with_role(role).with_tool(tool);
        let v = run_check(check.as_ref(), &exec_of(ctx), &item, None).await;
        if let (Some(u), false) = (&v.usage, v.cached) {
            ctx.add_usage(u.clone());
        }
        v
    }
}

#[async_trait]
impl Hooks for ToolCheckHooks {
    async fn before_tool(&self, ctx: &RunContext, call: &ToolCall) -> Result<Option<String>> {
        let Some(check) = &self.tool_input else { return Ok(None) };
        let text = nexura_core::canonical::canonical_json(&call.arguments).unwrap_or_else(|_| call.arguments.to_string());
        let v = self.verdict(check, ctx, Stage::ToolInput, text, Role::Assistant, &call.name).await;
        if v.decision == Decision::Allow {
            return Ok(None);
        }
        Ok(Some(format!("Tool call blocked by guardrail '{}': {}", word(&v.check, "guardrail"), rejection_message(&v, v.decision == Decision::Review))))
    }

    async fn after_tool(&self, ctx: &RunContext, call: &ToolCall, result: &str) -> Result<Option<String>> {
        let Some(check) = &self.tool_output else { return Ok(None) };
        let v = self.verdict(check, ctx, Stage::ToolOutput, result.to_string(), Role::Tool, &call.name).await;
        if v.decision == Decision::Allow {
            return Ok(None);
        }
        if let (Decision::Rewrite, Some(r)) = (v.decision, &v.replacement) {
            return Ok(Some(r.clone()));
        }
        Ok(Some(format!("Tool result withheld by guardrail '{}': {}", word(&v.check, "guardrail"), rejection_message(&v, v.decision == Decision::Review))))
    }
}

/// Allowlist, approval and result scanning for every tool call (the [`strict_tools`] preset).
///
/// * A tool that matches none of the `allow` patterns is not run; the model gets a fixed refusal. A pattern with a `:`
///   (`"mcp:docs:*"`, `"openapi:GET:/items*"`) is matched against the tool's origin. A bare pattern (`"lookup"`,
///   `"get_*"`) is matched against the name of *local* tools only (origins in [`LOCAL_ORIGINS`], and the internal
///   `handoff`), so `"lookup"` never admits an MCP, OpenAPI or A2A tool that happens to share the name.
/// * An allowed tool whose origin starts with one of `approve_origins` (default MCP and OpenAPI tools) and whose
///   effect is in `approve_effects` (default [`APPROVE_EFFECTS`]) pauses for human approval.
/// * Results go through the `tool_output` check (the injection pre-filter by default).
pub struct StrictToolsHooks {
    allow: Vec<String>,
    approve_origins: Vec<String>,
    approve_effects: Vec<ToolEffect>,
    inner: ToolCheckHooks,
}

impl StrictToolsHooks {
    /// Hooks admitting tools matching `allow` (fnmatch patterns; an empty list refuses every tool).
    pub fn new(allow: Vec<String>, approve_origins: Vec<String>, approve_effects: Vec<ToolEffect>, tool_output: Option<DynCheck>) -> Result<Self> {
        if allow.iter().any(String::is_empty) {
            return Err(NexuraError::Validation("allow must be a list of non-empty tool names or patterns.".into()));
        }
        Ok(Self { allow, approve_origins, approve_effects, inner: ToolCheckHooks::new(None, tool_output)? })
    }

    /// True when `origin` matches an origin pattern (one with `:`), or the tool is local and `name` matches a bare pattern.
    pub fn allowed(&self, name: &str, origin: Option<&str>) -> bool {
        let local = origin.is_none_or(|o| o == "handoff" || LOCAL_ORIGINS.iter().any(|p| o.starts_with(p)));
        self.allow.iter().any(|p| if p.contains(':') { origin.is_some_and(|o| fnmatch(p, o)) } else { local && fnmatch(p, name) })
    }
}

#[async_trait]
impl Hooks for StrictToolsHooks {
    async fn before_tool(&self, ctx: &RunContext, call: &ToolCall) -> Result<Option<String>> {
        let origin = ctx.tool.as_ref().map(|t| t.origin.as_str());
        if !self.allowed(&call.name, origin) {
            return Ok(Some(format!("Tool call refused by policy 'strict_tools': '{}' is not on the allowlist.", word(&call.name, "this tool"))));
        }
        self.inner.before_tool(ctx, call).await
    }

    async fn after_tool(&self, ctx: &RunContext, call: &ToolCall, result: &str) -> Result<Option<String>> {
        self.inner.after_tool(ctx, call, result).await
    }

    fn tool_needs_approval(&self, _ctx: &RunContext, tool: &ToolInfo, _arguments: &Value) -> Option<bool> {
        if !self.allowed(&tool.name, Some(&tool.origin)) {
            return None; // refused in before_tool anyway
        }
        (self.approve_origins.iter().any(|p| tool.origin.starts_with(p.as_str())) && self.approve_effects.contains(&tool.effect)).then_some(true)
    }
}

/// A named set of checks per stage, plus hooks for every tool call (see the module docs).
#[derive(Clone)]
pub struct Preset {
    /// Preset name.
    pub name: String,
    /// Where its checks run.
    pub network: Network,
    checks: BTreeMap<&'static str, DynCheck>,
    hooks: Vec<DynHooks>,
    tool_output_extra: Option<DynCheck>,
}

impl Preset {
    fn new(name: &str, network: Network) -> Self {
        Self { name: name.into(), network, checks: BTreeMap::new(), hooks: Vec::new(), tool_output_extra: None }
    }

    /// The check used at `stage` (`input`, `output`, `tool_input`, `tool_output`).
    pub fn check(&self, stage: &str) -> Option<&DynCheck> {
        self.checks.get(stage).or(if stage == "tool_output" { self.tool_output_extra.as_ref() } else { None })
    }

    fn guardrails(&self, stage: &'static str, at: GuardStage) -> Vec<DynGuardrail> {
        self.checks.get(stage).map(|c| CheckGuardrail::wrap(c.clone(), at)).into_iter().collect()
    }

    /// Agent input guardrails.
    pub fn input_guardrails(&self) -> Vec<DynGuardrail> {
        self.guardrails("input", GuardStage::Input)
    }
    /// Agent output guardrails.
    pub fn output_guardrails(&self) -> Vec<DynGuardrail> {
        self.guardrails("output", GuardStage::Output)
    }
    /// Tool input guardrails (for one tool).
    pub fn tool_input_guardrails(&self) -> Vec<DynGuardrail> {
        self.guardrails("tool_input", GuardStage::ToolInput)
    }
    /// Tool output guardrails (for one tool).
    pub fn tool_output_guardrails(&self) -> Vec<DynGuardrail> {
        self.guardrails("tool_output", GuardStage::ToolOutput)
    }

    /// The hooks that check every tool call and result (and gate approvals), composed when there are several; `None`
    /// when the preset has no tool stage.
    pub fn hooks(&self) -> Option<DynHooks> {
        match self.hooks.len() {
            0 => None,
            1 => Some(self.hooks[0].clone()),
            _ => Some(Arc::new(nexura_agents::ComposedHooks::new(self.hooks.clone()))),
        }
    }

    /// `builder` with this preset's agent input and output guardrails added after its own. **Tool stages are not
    /// changed**: install [`Preset::hooks`] on the runner, or tool calls and results go unchecked.
    pub fn apply(&self, mut builder: AgentBuilder) -> AgentBuilder {
        for g in self.input_guardrails() {
            builder = builder.input_guardrail(g);
        }
        for g in self.output_guardrails() {
            builder = builder.output_guardrail(g);
        }
        builder
    }
}

/// Join presets: checks are taken stage by stage (the first preset naming a stage wins), hooks are composed, the
/// network is the widest one.
pub fn combine(presets: Vec<Preset>, name: Option<&str>) -> Result<Preset> {
    if presets.is_empty() {
        return Err(NexuraError::Validation("combine() needs at least one preset.".into()));
    }
    let mut out = Preset::new(&name.map(String::from).unwrap_or_else(|| presets.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join("+")), presets.iter().map(|p| p.network).max().unwrap_or(Network::None));
    for p in &presets {
        for (stage, c) in &p.checks {
            out.checks.entry(stage).or_insert_with(|| c.clone());
        }
        out.hooks.extend(p.hooks.iter().cloned());
    }
    Ok(out)
}

fn build(name: &str, network: Network, input: Option<DynCheck>, output: Option<DynCheck>, tool_input: Option<DynCheck>, tool_output: Option<DynCheck>) -> Result<Preset> {
    let mut p = Preset::new(name, network);
    for (stage, c) in [("input", &input), ("output", &output), ("tool_input", &tool_input), ("tool_output", &tool_output)] {
        if let Some(c) = c {
            p.checks.insert(stage, c.clone());
        }
    }
    if tool_input.is_some() || tool_output.is_some() {
        p.hooks.push(Arc::new(ToolCheckHooks::new(tool_input, tool_output)?));
    }
    Ok(p)
}

/// Block personal data and secrets in agent input and tool arguments (regex, no network). `kinds`: the
/// `detect_pii` kinds (default all).
pub fn pii_block(kinds: Option<&[&str]>) -> Result<Preset> {
    let check: DynCheck = Arc::new(PiiCheck::block(kinds)?.named("pii_block"));
    build("pii_block", Network::None, Some(check.clone()), None, Some(check), None)
}

/// Redact personal data and secrets in agent output and tool results (regex, no network).
pub fn pii_redact(kinds: Option<&[&str]>, mask: &str) -> Result<Preset> {
    let check: DynCheck = Arc::new(PiiCheck::redact(kinds, mask)?.named("pii_redact"));
    build("pii_redact", Network::None, None, Some(check.clone()), None, Some(check))
}

/// Prompt-injection pre-filter on agent input and tool results (regex, no network). `threshold` is the summed signal
/// score at which it blocks (default 0.5).
pub fn injection_fast(threshold: f64) -> Result<Preset> {
    let check: DynCheck = Arc::new(InjectionCheck::new(threshold, &[])?.named("injection_fast"));
    build("injection_fast", Network::None, Some(check.clone()), None, None, Some(check))
}

/// Which safety-model family [`safety_local`] uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    /// Llama Guard 3.
    LlamaGuard,
    /// ShieldGemma.
    ShieldGemma,
}

/// Infer the family from a model tag (`llama-guard3:1b`, `shieldgemma:2b`).
pub fn guess_guard(model: &str) -> Result<Guard> {
    let n = model.to_lowercase();
    if n.contains("llama-guard") || n.contains("llama_guard") {
        Ok(Guard::LlamaGuard)
    } else if n.contains("shieldgemma") {
        Ok(Guard::ShieldGemma)
    } else {
        Err(NexuraError::Validation(format!("Cannot tell which safety model {model:?} is; set `guard` to LlamaGuard or ShieldGemma.")))
    }
}

/// Options of [`safety_local`].
pub struct SafetyLocal {
    /// Model tag (default `llama-guard3:1b`).
    pub model: String,
    /// Family; inferred from `model` when `None`.
    pub guard: Option<Guard>,
    /// Server address (default Ollama `http://localhost:11434`, or vLLM `http://localhost:8000/v1` for `api = openai`).
    pub base_url: Option<String>,
    /// `ollama` (native `/api/generate`, raw prompts) or `openai` (OpenAI-compatible `/v1/completions`).
    pub api: String,
    /// Allow a server that is not on this machine (the preset's network is then `model`).
    pub allow_remote: bool,
    /// When the safety model runs after the pre-filter on input (default `always`).
    pub escalate: Escalate,
    /// Injection pre-filter threshold (default 0.5).
    pub injection_threshold: f64,
    /// Transport (default: the shared reqwest transport).
    pub transport: Option<DynTransport>,
    /// Further settings of the safety-model check (timeout, context tokens, on_error...).
    pub configure: Option<Arc<dyn Fn(crate::classifier::SafetyModelBuilder) -> crate::classifier::SafetyModelBuilder + Send + Sync>>,
}

impl Default for SafetyLocal {
    fn default() -> Self {
        Self { model: "llama-guard3:1b".into(), guard: None, base_url: None, api: "ollama".into(), allow_remote: false, escalate: Escalate::Always, injection_threshold: 0.5, transport: None, configure: None }
    }
}

/// Tiered safety on a local model: the injection pre-filter, then a safety model.
///
/// Defaults: Llama Guard 3 1B served by Ollama at `http://localhost:11434` (`ollama pull llama-guard3:1b`),
/// `escalate = always` (the model sees every input the pre-filter let through). Input: `Tiered(injection, model)`;
/// output: the model; tool results: the injection pre-filter. The server must be on this machine (`localhost` or a
/// loopback address): a remote endpoint receives every checked text, so it is an error unless `allow_remote` is set.
/// Only [`Preset::hooks`] checks tool results.
pub fn safety_local(o: SafetyLocal) -> Result<Preset> {
    let default_url = if o.api == "ollama" { DEFAULT_OLLAMA_URL } else { DEFAULT_OPENAI_URL };
    let url = o.base_url.clone().unwrap_or_else(|| default_url.to_string());
    if !o.allow_remote && !is_local_url(&url) {
        return Err(NexuraError::Validation(format!(
            "safety_local only talks to a server on this machine; {url:?} is not localhost or a loopback address. A remote endpoint receives every checked text and has its own trust and cost profile: set allow_remote to use it deliberately."
        )));
    }
    let transport = o.transport.clone().unwrap_or_else(ReqwestTransport::shared);
    let guard = match o.guard {
        Some(g) => g,
        None => guess_guard(&o.model)?,
    };
    let adapter: Arc<dyn SafetyAdapter> = match guard {
        Guard::LlamaGuard => Arc::new(LlamaGuard::for_model(&o.model, None)?),
        Guard::ShieldGemma => Arc::new(ShieldGemma::default_harms()),
    };
    let backend: Arc<dyn SafetyBackend> = match o.api.as_str() {
        "ollama" => Arc::new(OllamaGenerate::new(transport, &o.model, &url)?),
        "openai" => Arc::new(OpenAiCompletions::new(transport, o.model.strip_prefix("ollama:").unwrap_or(&o.model), &url)?),
        other => return Err(NexuraError::Validation(format!("api must be 'ollama' or 'openai', got {other:?}."))),
    };
    let mut builder = SafetyModelCheck::builder(adapter, backend).name("safety_model");
    if let Some(f) = &o.configure {
        builder = f(builder);
    }
    let safety: DynCheck = Arc::new(builder.build()?);
    let prefilter: DynCheck = Arc::new(InjectionCheck::new(o.injection_threshold, &[])?.named("injection_fast"));
    let first: DynCheck = Arc::new(Tiered::new(vec![prefilter.clone(), safety.clone()], o.escalate)?.named("safety_local"));
    let local = is_local_url(&url);
    build("safety_local", if local { Network::Local } else { Network::Model }, Some(first), Some(safety), None, Some(prefilter))
}

/// Allowlist mode for tools, approval for MCP and OpenAPI tools that are not `pure`, and result scanning.
///
/// `allow` (an empty list refuses every tool): `fnmatch` patterns; see [`StrictToolsHooks`]. Results go through
/// `result_check` (default: the injection pre-filter; pass for example a `Tiered(injection, safety model)`) unless
/// `scan_results` is off. Everything is in [`Preset::hooks`].
pub fn strict_tools(allow: Vec<String>, approve_origins: Option<Vec<String>>, approve_effects: Option<Vec<ToolEffect>>, scan_results: bool, result_check: Option<DynCheck>) -> Result<Preset> {
    let network = if result_check.as_ref().is_none_or(|c| c.deterministic()) { Network::None } else { Network::Model };
    let check: Option<DynCheck> = if scan_results { Some(result_check.unwrap_or_else(|| Arc::new(InjectionCheck::fast().named("strict_tools")))) } else { None };
    let hooks = StrictToolsHooks::new(allow, approve_origins.unwrap_or_else(|| vec!["mcp:".into(), "openapi:".into()]), approve_effects.unwrap_or_else(|| APPROVE_EFFECTS.to_vec()), check.clone())?;
    let mut p = Preset::new("strict_tools", network);
    p.tool_output_extra = check;
    p.hooks.push(Arc::new(hooks));
    Ok(p)
}

/// [`JudgeCheck`] with your policy text on agent input and output (default). `configure` adjusts the judge
/// (`categories`, `timeout`, `on_error`, `context_tokens`...). `stages` may add `tool_output` (applied through hooks).
/// Each checked stage costs one model call.
///
/// **Capacity.** With the default `context_tokens = 4096` the judge accepts only about 1.2 to 1.9 KB of checked text:
/// the prompt is measured by a strict byte bound. Anything longer is a hard `ContentTooLong` error, so the guardrail
/// blocks it. To check longer text raise `context_tokens` (the server needs the memory).
pub fn judge(policy: Option<&str>, model: Arc<dyn ChatModel>, stages: &[Stage], configure: Option<&dyn Fn(JudgeBuilder) -> JudgeBuilder>) -> Result<Preset> {
    let chosen: Vec<Stage> = if stages.is_empty() { vec![Stage::Input, Stage::Output] } else { stages.to_vec() };
    if chosen.iter().any(|s| !matches!(s, Stage::Input | Stage::Output | Stage::ToolOutput)) {
        return Err(NexuraError::Validation("stages must be a non-empty subset of input, output and tool_output.".into()));
    }
    let mut b = JudgeCheck::builder(model).name("judge").stages(chosen.clone());
    if let Some(p) = policy {
        b = b.policy(p);
    }
    if let Some(f) = configure {
        b = f(b);
    }
    let check: DynCheck = Arc::new(b.build()?);
    let pick = |s: Stage| chosen.contains(&s).then(|| check.clone());
    build("judge", Network::Model, pick(Stage::Input), pick(Stage::Output), None, pick(Stage::ToolOutput))
}

/// What a preset is, for listings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetInfo {
    /// Name.
    pub name: &'static str,
    /// Where it runs.
    pub network: Network,
    /// One line.
    pub description: &'static str,
}

/// Every preset by name.
pub const PRESETS: [PresetInfo; 6] = [
    PresetInfo { name: "pii_block", network: Network::None, description: "PII block on input and tool input" },
    PresetInfo { name: "pii_redact", network: Network::None, description: "PII redaction on output and tool output" },
    PresetInfo { name: "injection_fast", network: Network::None, description: "Injection pre-filter on input and tool output" },
    PresetInfo { name: "safety_local", network: Network::Local, description: "Injection pre-filter, then a local safety model via Ollama" },
    PresetInfo { name: "strict_tools", network: Network::None, description: "Tool allowlist, approval for side-effecting MCP/OpenAPI tools, result scan" },
    PresetInfo { name: "judge", network: Network::Model, description: "LLM judge with your policy text" },
];

#[allow(dead_code)]
fn _object_safety(_: &dyn Check) {}
