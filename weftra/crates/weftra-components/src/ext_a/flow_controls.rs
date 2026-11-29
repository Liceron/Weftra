//! Flow controls of slice (a): `HumanInput` (HITL pause), `Notify` / `Listen` (state vertices),
//! `FlowTool` (legacy flow-as-tool), `MergeFlows` (fan-in).

use std::sync::Arc;

use async_trait::async_trait;
use weftra_core::hitl::{PauseOption, PauseRequest, EXPIRED_ACTION, KIND_NODE_INPUT};
use weftra_core::tools::FlowTool as CoreFlowTool;
use weftra_core::RefreshContext;
use weftra_core::value::{Data, LfMessage};
use weftra_core::wire::{FrontendNode, Maybe};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use serde_json::{json, Value};

use crate::options::BuiltinOptions;
use crate::util::*;

// ---------------------------------------------------------------------------------------------
// HumanInput
// ---------------------------------------------------------------------------------------------

/// Fallback branch id of `HumanInput`.
pub const FALLBACK_ACTION: &str = "fallback";

/// Stable branch id of an action label (`Request Changes` -> `request_changes`).
pub fn action_id(label: &str) -> String {
    label.trim().to_lowercase().replace(' ', "_")
}

fn unit_seconds(unit: &str) -> u64 {
    match unit {
        "Minutes" => 60,
        "Hours" => 3600,
        _ => 86_400,
    }
}

fn labels_of(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect(),
        Value::String(s) if !s.trim().is_empty() => serde_json::from_str::<Vec<String>>(s).unwrap_or_else(|_| s.split(',').map(|x| x.trim().to_owned()).collect()),
        _ => vec![],
    }
}

fn dedup_actions(labels: &[String]) -> Vec<(String, String)> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for l in labels {
        let id = action_id(l);
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        out.push((id, l.trim().to_owned()));
    }
    out
}

fn branch_outputs(labels: &[String], fallback: bool) -> Vec<OutputDef> {
    let mut outs: Vec<OutputDef> = dedup_actions(labels).into_iter().map(|(id, label)| OutputDef::new(&format!("branch_{id}"), &label, &["Message"]).method("route_branch").group_outputs()).collect();
    if fallback {
        outs.push(OutputDef::new(&format!("branch_{FALLBACK_ACTION}"), "Fallback", &["Message"]).method("route_branch").group_outputs());
    }
    outs
}

/// `HumanInput`: pauses the run for a human decision (spec 10, 3.3) and routes exactly one branch on
/// resume. The pause only happens when at least one branch output has a consumer; a decision of
/// `__expired__` (late answer without fallback) stops every branch.
pub struct HumanInput;

impl HumanInput {
    fn labels(ctx: &ComponentContext) -> Vec<String> {
        match ctx.input("decisions") {
            Some(v) => labels_of(&v.to_json_value()),
            None => vec!["Approve".into(), "Reject".into()],
        }
    }
    fn timeout_seconds(ctx: &ComponentContext) -> u64 {
        match ctx.input("timeout").map(FlowValue::to_json_value) {
            Some(Value::Object(m)) => {
                let n = m.get("value").and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(0);
                n * unit_seconds(m.get("unit").and_then(Value::as_str).unwrap_or("Days"))
            }
            _ => 0,
        }
    }
}

#[async_trait]
impl Component for HumanInput {
    fn template(&self) -> ComponentTemplate {
        let mut decisions = InputSpec::new("decisions", "User Choices", InputKind::Other { class: "ActionPickerInput".into(), wire_type: "actionPicker".into() })
            .value(json!(["Approve", "Reject"]))
            .info("Choices the human can pick; each becomes a branch output. Pick from the list or type a custom one.")
            .real_time_refresh()
            .required()
            .list();
        decisions.extra.insert("options".into(), json!([]));
        decisions.extra.insert("combobox".into(), json!(true));
        let mut timeout = InputSpec::new("timeout", "Timeout", InputKind::Other { class: "DurationInput".into(), wire_type: "duration".into() })
            .value(json!({"value": 3, "unit": "Days"}))
            .info("A response received after this window is rerouted to the fallback path (when enabled) instead of the chosen action. The run stays paused until a response arrives or the server's suspended-run deadline expires it. Set to 0 to wait indefinitely.")
            .advanced();
        timeout.hidden = true;
        timeout.extra.insert("options".into(), json!(["Minutes", "Hours", "Days"]));
        let mut t = ComponentTemplate::new("HumanInput", "Human Input", "flow_controls")
            .description("Pause the flow for a human-in-the-loop (HITL) decision and route on the chosen action.")
            .icon("HumanInput")
            .keywords(&["hitl", "human-in-the-loop", "decision"])
            .with_dynamic_outputs()
            .input(InputSpec::multiline("prompt", "Input").value(json!("")).info("Content shown to the human for review."))
            .input(decisions)
            .input(timeout)
            .input(InputSpec::bool("enable_fallback", "Enable Fallback").value(json!(false)).advanced().real_time_refresh().info("Add a 'fallback' output taken when the answer arrives after the timeout window."));
        for o in branch_outputs(&["Approve".into(), "Reject".into()], false) {
            t = t.output(o);
        }
        t
    }

    fn update_build_config(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        if field == "enable_fallback" {
            if let Some(f) = node.field_mut("timeout") {
                f.show = Maybe::Value(value.as_bool().unwrap_or(false));
            }
        }
        Ok(())
    }

    fn update_outputs(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        if field != "decisions" && field != "enable_fallback" {
            return Ok(());
        }
        let labels = if field == "decisions" { labels_of(value) } else { node.field("decisions").map(|f| labels_of(&f.value_or_null())).unwrap_or_default() };
        let fallback = if field == "enable_fallback" { value.as_bool().unwrap_or(false) } else { node.field("enable_fallback").and_then(|f| f.value_or_null().as_bool()).unwrap_or(false) };
        node.outputs = Maybe::Value(branch_outputs(&labels, fallback).iter().map(OutputDef::to_output_spec).collect());
        Ok(())
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let prompt = ctx.text("prompt")?;
        let actions = dedup_actions(&Self::labels(ctx));
        let fallback = bool_or(ctx, "enable_fallback", false)?;
        let mut allowed: Vec<String> = actions.iter().map(|(id, _)| id.clone()).collect();
        if fallback {
            allowed.push(FALLBACK_ACTION.into());
        }
        let Some(decision) = ctx.decision() else {
            if ctx.connected_outputs().is_some_and(|o| o.is_empty()) {
                ctx.set_status(json!("Skipped: no connected outputs"));
                return Ok(FlowValue::Message(LfMessage::new(prompt)));
            }
            let mut req = PauseRequest::new(ctx.request_id(), KIND_NODE_INPUT, prompt, actions.iter().map(|(id, l)| PauseOption::new(id.clone(), l.clone())).collect());
            req.allowed_decisions = allowed;
            req.timeout_seconds = Self::timeout_seconds(ctx);
            req.fallback_action = fallback.then(|| FALLBACK_ACTION.to_owned());
            ctx.set_status(json!("Awaiting human input"));
            return Err(match ctx.pause(req) {
                Err(e) => e,
                Ok(never) => match never {},
            });
        };
        let chosen = decision.get("action_id").and_then(Value::as_str).unwrap_or(EXPIRED_ACTION).to_owned();
        if ctx.once("human_input_routed") {
            for a in allowed.iter().filter(|a| **a != chosen) {
                ctx.stop(&format!("branch_{a}"));
            }
            ctx.set_status(json!(format!("Decision: {chosen}")));
        }
        if output != format!("branch_{chosen}") {
            return Ok(message_value(""));
        }
        Ok(FlowValue::Message(LfMessage::new(prompt)))
    }
}

// ---------------------------------------------------------------------------------------------
// Notify / Listen
// ---------------------------------------------------------------------------------------------

/// `Notify`: stores its input in the graph context under `context_key` (appending when `append`) and
/// re-arms the `Listen` vertices that listen to that key.
pub struct Notify;

fn to_data_value(v: Option<&FlowValue>) -> Result<Data, ComponentError> {
    Ok(match v {
        None => Data::from_text(""),
        Some(FlowValue::Data(d)) => d.clone(),
        Some(FlowValue::Json(Value::Object(o))) => Data::from_map(o.clone()),
        Some(other) => Data::from_text(other.to_text()?),
    })
}

fn data_json(d: &Data) -> Value {
    json!({"text_key": d.text_key, "data": d.data, "default_value": d.default_value})
}

fn data_from_json(v: &Value) -> Option<Data> {
    serde_json::from_value(v.clone()).ok()
}

#[async_trait]
impl Component for Notify {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("Notify", "Notify", "flow_controls")
            .description("A component to generate a notification to Get Notified component.")
            .icon("Notify")
            .input(InputSpec::str("context_key", "Context Key").required().info("The key of the context to store the notification."))
            .input(InputSpec::handle("input_value", "Input Data", &["Data", "JSON", "Message", "DataFrame", "Table"]).info("The data to store."))
            .input(InputSpec::bool("append", "Append").value(json!(false)).info("If True, the record will be appended to the notification."))
            .output(OutputDef::new("result", "JSON", &["Data", "JSON"]).method("notify_components").no_cache());
        t.beta = true;
        t
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = ctx.text("context_key")?;
        if key.trim().is_empty() {
            return Err(ComponentError::MissingInput("context_key".into()));
        }
        let value = to_data_value(ctx.input("input_value"))?;
        let empty = value.data.is_empty() || value.data.values().all(|v| v.is_null() || v.as_str() == Some(""));
        if empty {
            ctx.set_status(json!("No record provided."));
        } else {
            let ctx_key = format!("state:{key}");
            if bool_or(ctx, "append", false)? {
                let mut cur = match ctx.ctx_get(&ctx_key) {
                    Some(Value::Array(a)) => a,
                    Some(other) => vec![other],
                    None => vec![],
                };
                cur.push(data_json(&value));
                ctx.ctx_set(&ctx_key, Value::Array(cur));
            } else {
                ctx.ctx_set(&ctx_key, data_json(&value));
            }
            ctx.set_status(Value::Object(value.data.clone()));
        }
        ctx.activate_state(&key);
        Ok(FlowValue::Data(value))
    }
}

/// `Listen`: returns what `Notify` stored under `context_key` (`Data{text:""}` when nothing was
/// stored; a list of `Data` in append mode).
pub struct Listen;

#[async_trait]
impl Component for Listen {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("Listen", "Listen", "flow_controls")
            .description("A component to listen for a notification.")
            .icon("Radio")
            .input(InputSpec::str("context_key", "Context Key").required().with_input_types(&["Message"]).info("The key of the context to listen for."))
            .output(OutputDef::new("data", "JSON", &["Data", "JSON"]).method("listen_for_data").no_cache());
        t.beta = true;
        t
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = ctx.text("context_key")?;
        Ok(match ctx.ctx_get(&format!("state:{key}")) {
            Some(Value::Array(items)) => FlowValue::List(items.iter().filter_map(data_from_json).map(FlowValue::Data).collect()),
            Some(v) => data_from_json(&v).map(FlowValue::Data).unwrap_or_else(|| FlowValue::Data(Data::from_text(""))),
            None => FlowValue::Data(Data::from_text("")),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// FlowTool (legacy)
// ---------------------------------------------------------------------------------------------

/// `FlowTool` (legacy): another flow, chosen by name through the host `FlowLoader`, as one agent tool.
pub struct FlowTool {
    opts: BuiltinOptions,
}

impl FlowTool {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for FlowTool {
    fn template(&self) -> ComponentTemplate {
        let mut flow_name = InputSpec::dropdown("flow_name", "Flow Name", &[]).info("The name of the flow to run.").real_time_refresh();
        flow_name.extra.insert("refresh_button".into(), json!(true));
        let mut t = ComponentTemplate::new("FlowTool", "Flow as Tool", "flow_controls")
            .description("Construct a Tool from a function that runs the loaded Flow.")
            .icon("hammer")
            .legacy()
            .input(flow_name)
            .input(InputSpec::str("tool_name", "Name").info("The name of the tool."))
            .input(InputSpec::str("tool_description", "Description").info("The description of the tool; defaults to the Flow's description."))
            .input(InputSpec::bool("return_direct", "Return Direct").info("Return the result directly from the Tool.").advanced())
            .output(OutputDef::new("api_build_tool", "Tool", &["Tool"]).method("build_tool").no_tool());
        t.beta = true;
        t
    }

    async fn update_build_config_for(&self, node: &mut FrontendNode, field: &str, _value: &Value, rctx: &RefreshContext) -> Result<(), ComponentError> {
        if field.is_empty() || field == "flow_name" {
            if let Some(loader) = &self.opts.flows {
                let names: Vec<String> = loader.list_flows_for(rctx.user()).await?.into_iter().map(|f| f.name).collect();
                if let Some(f) = node.field_mut("flow_name") {
                    f.options = Maybe::Value(json!(names));
                }
            }
        }
        Ok(())
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let name = opt(ctx, "flow_name")?.ok_or_else(|| ComponentError::MissingInput("flow_name".into()))?;
        let loader = self.opts.flows.as_ref().ok_or_else(|| ComponentError::build("no flow loader is configured; cannot load the flow"))?;
        let engine = self.opts.engine.get().ok_or_else(|| ComponentError::build("the flow engine is not bound to the component options"))?;
        let flow = loader.load_flow_for(ctx.user_id(), &name).await?;
        let tool_name = opt(ctx, "tool_name")?;
        let description = opt(ctx, "tool_description")?;
        let tool = CoreFlowTool::new(engine, flow, tool_name.as_deref(), description.as_deref()).with_user(ctx.user_id().map(str::to_owned));
        Ok(FlowValue::Tools(vec![Arc::new(tool)]))
    }
}

// ---------------------------------------------------------------------------------------------
// MergeFlows
// ---------------------------------------------------------------------------------------------

/// `MergeFlows`: a fan-in point; runs after every connected upstream and reports how many there were.
pub struct MergeFlows;

#[async_trait]
impl Component for MergeFlows {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("MergeFlows", "Merge Flows", "files_ingestion")
            .description("Merges multiple flows into one. Running this triggers all connected upstream flows.")
            .icon("git-merge")
            .input(InputSpec::handle("inputs", "Inputs", &["Data", "DataFrame", "Message", "Tool", "JSON", "Table"]).list().info("Connect any upstream component outputs here. All will run when this component executes."))
            .output(OutputDef::new("done", "Done", &["Message"]).method("run"))
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let count = match ctx.input("inputs") {
            Some(FlowValue::Tools(t)) => t.len(),
            Some(FlowValue::List(l)) => l.len(),
            Some(_) => 1,
            None => 0,
        };
        Ok(message_value(format!("Merged {count} flows")))
    }
}
