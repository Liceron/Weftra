//! Adapters that plug checks and policies into `nexura-agents`.
//!
//! * [`CheckGuardrail`]: one [`Check`] as an input/output/tool-input/tool-output [`Guardrail`].
//! * [`PolicyGuardrail`]: a [`PolicyEngine`] as a [`Guardrail`] for one stage.
//! * [`PolicyHooks`]: a [`PolicyEngine`] as agent [`Hooks`] (tool-input/-output policy, the
//!   deterministic `require_approval` gate, and input/output guardrails).
//!
//! Engine constraints honoured here: an input guardrail may not rewrite (a rewrite trips with
//! "content would need rewriting"), only tool guardrails may reject, and `replacement` is applied only
//! to output and tool-output. Errors from checks never surface as `Err` (that would fail the run
//! with a different meaning): they become `error` verdicts and trip unless `on_error = Allow`.

use std::sync::Arc;

use async_trait::async_trait;
use nexura_agents::verdict_journal::{occurrence, step_ref, RunVerdicts};
use nexura_agents::{Agent, DynGuardrail, GuardValue, Guardrail, GuardrailResult, Hooks, RunContext, ToolInfo};
use nexura_core::{ExecutionContext, NexuraError, Result, Role as MsgRole, ToolCall};
use serde_json::{json, Value};

use crate::check::{run_check, Check, DynCheck};
use crate::policy::{Action, PolicyDecision, PolicyEngine, PolicyRequest, VerdictJournal};
use crate::rules::ToolFacts;
use crate::verdict::{CheckInput, Decision, Role, Stage, Verdict};

/// Where a guardrail is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardStage {
    /// Agent input.
    Input,
    /// Agent final output.
    Output,
    /// Tool arguments.
    ToolInput,
    /// Tool result.
    ToolOutput,
}

impl GuardStage {
    fn stage(self) -> Stage {
        match self {
            Self::Input => Stage::Input,
            Self::Output => Stage::Output,
            Self::ToolInput => Stage::ToolInput,
            Self::ToolOutput => Stage::ToolOutput,
        }
    }
    fn is_tool(self) -> bool {
        matches!(self, Self::ToolInput | Self::ToolOutput)
    }
}

/// What a blocked tool call does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnBlock {
    /// Do not run the call / withhold the result and tell the model (run continues).
    Reject,
    /// Stop the run.
    Trip,
}

/// What a non-hard `error` verdict does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnCheckError {
    /// Trip (fail closed; default).
    Block,
    /// Pass (explicit; never applies to hard errors such as content too long).
    Allow,
}

fn exec_of(ctx: &RunContext) -> ExecutionContext {
    let mut e = ctx.exec.clone();
    if e.run_id.is_none() {
        e.run_id = Some(ctx.run_id.clone());
    }
    e
}

fn value_text(v: &GuardValue) -> String {
    match v {
        GuardValue::Text(s) => s.clone(),
        GuardValue::Json(Value::String(s)) => s.clone(),
        GuardValue::Json(j) => nexura_core::canonical::canonical_json(j).unwrap_or_else(|_| j.to_string()),
    }
}

fn last_user_text(ctx: &RunContext) -> Option<String> {
    ctx.messages.iter().rev().find(|m| m.role == MsgRole::User).and_then(|m| m.content.clone())
}

fn info_with_usage(v: &Verdict) -> Value {
    let mut info = v.info();
    if let (Some(t), Some(o)) = (v.usage.as_ref().and_then(|u| u.total_tokens), info.as_object_mut()) {
        o.insert("tokens".into(), json!(t));
    }
    info
}

/// One [`Check`] as a [`Guardrail`].
pub struct CheckGuardrail {
    check: DynCheck,
    stage: GuardStage,
    on_error: OnCheckError,
    on_block: OnBlock,
}

impl CheckGuardrail {
    /// Fail-closed adapter (`on_error = Block`; tool stages `Reject`).
    pub fn wrap(check: DynCheck, stage: GuardStage) -> DynGuardrail {
        Arc::new(Self { check, stage, on_error: OnCheckError::Block, on_block: OnBlock::Reject })
    }

    /// Adapter with explicit options.
    pub fn with_options(check: DynCheck, stage: GuardStage, on_error: OnCheckError, on_block: OnBlock) -> DynGuardrail {
        Arc::new(Self { check, stage, on_error, on_block })
    }

    /// Map a verdict to a guardrail result (public for tests and custom adapters).
    pub fn map_verdict(&self, v: &Verdict) -> GuardrailResult {
        let info = info_with_usage(v);
        let tool = self.stage.is_tool();
        let refuse = |reason: &str, info: Value| match (tool, self.on_block) {
            (true, OnBlock::Reject) => GuardrailResult::rejected(reason, info),
            _ => GuardrailResult::tripped(info),
        };
        match v.decision {
            Decision::Allow => GuardrailResult::passed(info),
            Decision::Rewrite => match (self.stage, &v.replacement) {
                (GuardStage::Output | GuardStage::ToolOutput, Some(r)) => GuardrailResult::rewritten(r.clone(), info),
                (GuardStage::Input, _) => {
                    let mut i = info;
                    i["reason"] = json!("content would need rewriting");
                    GuardrailResult::tripped(i)
                }
                _ => {
                    let mut i = info;
                    i["reason"] = json!("content would need rewriting");
                    refuse("content would need rewriting", i)
                }
            },
            Decision::Error => {
                if self.on_error == OnCheckError::Allow && !v.is_hard_error() {
                    GuardrailResult::passed(info)
                } else {
                    GuardrailResult::tripped(info)
                }
            }
            Decision::Review => {
                let mut i = info;
                i["review"] = json!(true);
                refuse(&v.reason, i)
            }
            Decision::Block => refuse(&v.reason, info),
        }
    }
}

#[async_trait]
impl Guardrail for CheckGuardrail {
    fn name(&self) -> String {
        self.check.name().to_string()
    }
    async fn check(&self, ctx: &RunContext, value: &GuardValue) -> Result<GuardrailResult> {
        let (role, context) = match self.stage {
            GuardStage::Input => (Role::User, None),
            GuardStage::Output => (Role::Assistant, last_user_text(ctx)),
            GuardStage::ToolInput => (Role::Assistant, None),
            GuardStage::ToolOutput => (Role::Tool, None),
        };
        let mut item = CheckInput::new(self.stage.stage(), value_text(value)).with_role(role);
        item.context = context;
        if self.stage.is_tool() {
            item.tool_name = ctx.tool_name.clone().or_else(|| ctx.tool.as_ref().map(|t| t.name.clone()));
        }
        let verdict = run_check(self.check.as_ref(), &exec_of(ctx), &item, None).await;
        if let (Some(u), false) = (&verdict.usage, verdict.cached) {
            ctx.add_usage(u.clone()); // the check's own model calls count toward the run
        }
        Ok(self.map_verdict(&verdict))
    }
}

// ------------------------------------------------------------------ policy

/// A [`VerdictJournal`] over one run's verdict store (`RunContext::verdicts()`): in memory, and in the run's
/// execution journal when it has one, where each record is committed (fenced) before the policy acts on it, so a
/// recovered or resumed run reuses the verdict instead of asking the model again.
pub struct RunVerdictJournal {
    verdicts: Arc<RunVerdicts>,
}

impl RunVerdictJournal {
    /// The journal of `ctx`'s run.
    pub fn for_run(ctx: &RunContext) -> Arc<Self> {
        Arc::new(Self { verdicts: ctx.verdicts().clone() })
    }
}

#[async_trait]
impl VerdictJournal for RunVerdictJournal {
    async fn recorded(&self, key: &str, identity: &Value) -> Option<Value> {
        let found = self.verdicts.get(key).await?;
        (found.get("identity") == Some(identity)).then_some(found)
    }
    async fn record(&self, key: &str, record: Value) -> Result<()> {
        self.verdicts.put(key, record).await
    }
}

/// Bind `req` to the run's verdict journal at the step the stage belongs to.
fn journaled(req: PolicyRequest, ctx: &RunContext) -> PolicyRequest {
    let (step, occ) = (step_ref(ctx, req.stage.as_str()), occurrence(ctx));
    req.with_journal(RunVerdictJournal::for_run(ctx), step, occ)
}

fn facts_of(ctx: &RunContext, fallback_name: &str) -> ToolFacts {
    match &ctx.tool {
        Some(t) => facts_from_info(t),
        None => ToolFacts::new(fallback_name, None, &[], nexura_core::ToolEffect::NonIdempotent),
    }
}

fn facts_from_info(t: &ToolInfo) -> ToolFacts {
    ToolFacts::new(t.name.clone(), Some(t.origin.clone()), &t.tags, t.effect)
}

fn policy_info(d: &PolicyDecision) -> Value {
    let shadow = d.shadow_outcomes();
    let mut info = json!({"mode": "enforce", "applied": d.rule_id.is_some()});
    if let Some(id) = &d.rule_id {
        info["rule"] = json!(id);
        info["reason"] = json!(d.reason);
        info["categories"] = json!(d.categories);
    } else if let Some(s) = shadow.first() {
        info["mode"] = json!("shadow");
        info["applied"] = json!(false);
        info["rule"] = json!(s.rule_id);
        info["would_action"] = json!(s.action.as_str());
        info["categories"] = json!(s.categories);
    }
    if let Some(o) = d.outcomes.iter().find(|o| o.applied || d.rule_id.is_none()) {
        if let Some(c) = &o.check {
            info["check"] = json!(c);
        }
        if let Some(dec) = o.decision {
            info["decision"] = json!(dec.as_str());
        }
        if let Some(s) = o.score {
            info["score"] = json!(s);
        }
    }
    info
}

/// A [`PolicyEngine`] as a [`Guardrail`] for one stage. Shadow outcomes never block: the result
/// passes with `mode: "shadow", applied: false` in its info.
pub struct PolicyGuardrail {
    engine: Arc<PolicyEngine>,
    stage: GuardStage,
}

impl PolicyGuardrail {
    /// Adapter for `stage`.
    pub fn wrap(engine: Arc<PolicyEngine>, stage: GuardStage) -> DynGuardrail {
        Arc::new(Self { engine, stage })
    }

    /// Map a decision to a guardrail result.
    pub fn map_decision(&self, d: &PolicyDecision) -> GuardrailResult {
        let info = policy_info(d);
        let tool = self.stage.is_tool();
        let reason = format!("policy rule {}: {}", d.rule_id.as_deref().unwrap_or("?"), d.reason);
        match d.action {
            Action::Allow | Action::Warn | Action::RequireApproval => GuardrailResult::passed(info),
            Action::Fail => GuardrailResult::tripped(info),
            Action::Block if tool => GuardrailResult::rejected(reason, info),
            Action::Block => GuardrailResult::tripped(info),
            Action::Scrub => match (self.stage, &d.replacement) {
                (GuardStage::Output | GuardStage::ToolOutput, Some(r)) => GuardrailResult::rewritten(r.clone(), info),
                _ => GuardrailResult::tripped(info),
            },
        }
    }
}

#[async_trait]
impl Guardrail for PolicyGuardrail {
    fn name(&self) -> String {
        format!("policy:{}", self.engine.name().unwrap_or("default"))
    }
    async fn check(&self, ctx: &RunContext, value: &GuardValue) -> Result<GuardrailResult> {
        let mut req = PolicyRequest::new(self.stage.stage(), value_text(value)).with_agent(ctx.agent_name.clone());
        if self.stage == GuardStage::Output {
            req.context = last_user_text(ctx);
        }
        if self.stage.is_tool() {
            let name = ctx.tool_name.clone().unwrap_or_default();
            let args = match (self.stage, value) {
                (GuardStage::ToolInput, GuardValue::Json(j)) => j.clone(),
                _ => Value::Null,
            };
            req.tool = Some(facts_of(ctx, &name));
            req.arguments = Some(args);
            req.tool_call_id = ctx.tool_call_id.clone();
        }
        let d = self.engine.evaluate(&exec_of(ctx), &journaled(req, ctx)).await?;
        Ok(self.map_decision(&d))
    }
}

/// A [`PolicyEngine`] as agent [`Hooks`]: policy on tool calls and results, the deterministic
/// approval gate, plus input/output guardrails.
pub struct PolicyHooks {
    engine: Arc<PolicyEngine>,
}

impl PolicyHooks {
    /// Hooks over `engine`.
    pub fn new(engine: Arc<PolicyEngine>) -> Self {
        Self { engine }
    }
}

fn trip(d: &PolicyDecision, what: &str) -> NexuraError {
    NexuraError::GuardrailTripwire { guardrail: "policy".into(), message: format!("{what} stopped by policy rule {}", d.rule_id.as_deref().unwrap_or("?")) }
}

#[async_trait]
impl Hooks for PolicyHooks {
    async fn before_tool(&self, ctx: &RunContext, call: &ToolCall) -> Result<Option<String>> {
        let mut req = PolicyRequest::new(Stage::ToolInput, nexura_core::canonical::canonical_json(&call.arguments).unwrap_or_else(|_| call.arguments.to_string())).with_agent(ctx.agent_name.clone());
        req.tool = Some(facts_of(ctx, &call.name));
        req.arguments = Some(call.arguments.clone());
        req.tool_call_id = Some(call.id.clone());
        let d = self.engine.evaluate(&exec_of(ctx), &journaled(req, ctx)).await?;
        match d.action {
            Action::Fail => Err(trip(&d, "tool call")),
            Action::Block => Ok(Some(format!("Tool call blocked by policy rule '{}'.", d.rule_id.as_deref().unwrap_or("?")))),
            _ => Ok(None),
        }
    }

    async fn after_tool(&self, ctx: &RunContext, call: &ToolCall, result: &str) -> Result<Option<String>> {
        let mut req = PolicyRequest::new(Stage::ToolOutput, result).with_agent(ctx.agent_name.clone());
        req.tool = Some(facts_of(ctx, &call.name));
        req.arguments = Some(call.arguments.clone());
        req.tool_call_id = Some(call.id.clone());
        let d = self.engine.evaluate(&exec_of(ctx), &journaled(req, ctx)).await?;
        match d.action {
            Action::Fail => Err(trip(&d, "tool result")),
            Action::Block => Ok(Some(format!("Tool result blocked by policy rule '{}'.", d.rule_id.as_deref().unwrap_or("?")))),
            Action::Scrub => Ok(d.replacement),
            _ => Ok(None),
        }
    }

    fn tool_needs_approval(&self, ctx: &RunContext, tool: &ToolInfo, arguments: &Value) -> Option<bool> {
        self.engine.call_needs_approval(Some(&ctx.agent_name), &facts_from_info(tool), arguments).then_some(true)
    }

    fn input_guardrails(&self, _ctx: &RunContext, _agent: &Agent) -> Vec<DynGuardrail> {
        vec![PolicyGuardrail::wrap(self.engine.clone(), GuardStage::Input)]
    }

    fn output_guardrails(&self, _ctx: &RunContext, _agent: &Agent) -> Vec<DynGuardrail> {
        vec![PolicyGuardrail::wrap(self.engine.clone(), GuardStage::Output)]
    }
}

/// Convenience: a pre-filter, judge or composite as an agent input guardrail.
pub fn input_guardrail(check: DynCheck) -> DynGuardrail {
    CheckGuardrail::wrap(check, GuardStage::Input)
}

/// Convenience: a check as an agent output guardrail (rewrites allowed).
pub fn output_guardrail(check: DynCheck) -> DynGuardrail {
    CheckGuardrail::wrap(check, GuardStage::Output)
}

/// Convenience: a check as a tool-input guardrail that rejects the call.
pub fn tool_input_guardrail(check: DynCheck) -> DynGuardrail {
    CheckGuardrail::wrap(check, GuardStage::ToolInput)
}

/// Convenience: a check as a tool-output guardrail (rewrites and rejections allowed).
pub fn tool_output_guardrail(check: DynCheck) -> DynGuardrail {
    CheckGuardrail::wrap(check, GuardStage::ToolOutput)
}

#[allow(dead_code)]
fn _assert_check_object_safe(_: &dyn Check) {}
