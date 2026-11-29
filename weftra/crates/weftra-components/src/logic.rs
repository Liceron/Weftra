//! Flow control: `ConditionalRouter`, `DataConditionalRouter`, `LoopComponent`, `RunFlow`, `SubFlow`.

use async_trait::async_trait;
use weftra_core::tweaks::Tweaks;
use weftra_core::value::{Data, LfMessage, Table};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef, RunRequest};
use regex::Regex;
use serde_json::{json, Value};

use crate::options::BuiltinOptions;
use crate::util::*;

/// Operators of the `ConditionalRouter`.
pub const ROUTER_OPERATORS: &[&str] = &["equals", "not equals", "contains", "starts with", "ends with", "regex", "less than", "less than or equal", "greater than", "greater than or equal"];

/// Evaluate a router condition exactly like Langflow: case folding unless regex, regex matches at the start,
/// numeric operators need both sides to parse as numbers (otherwise false).
pub fn evaluate_condition(input: &str, matcher: &str, operator: &str, case_sensitive: bool) -> bool {
    let (a, b) = if !case_sensitive && operator != "regex" { (input.to_lowercase(), matcher.to_lowercase()) } else { (input.to_owned(), matcher.to_owned()) };
    match operator {
        "equals" => a == b,
        "not equals" => a != b,
        "contains" => a.contains(&b),
        "starts with" => a.starts_with(&b),
        "ends with" => a.ends_with(&b),
        "regex" => Regex::new(&format!("^(?:{matcher})")).map(|r| r.is_match(input)).unwrap_or(false),
        "less than" | "less than or equal" | "greater than" | "greater than or equal" => match (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
            (Ok(x), Ok(y)) => match operator {
                "less than" => x < y,
                "less than or equal" => x <= y,
                "greater than" => x > y,
                _ => x >= y,
            },
            _ => false,
        },
        _ => false,
    }
}

/// `ConditionalRouter` ("If-Else").
pub struct ConditionalRouter;

fn case_message(ctx: &ComponentContext, name: &str, input: &str) -> Result<LfMessage, ComponentError> {
    Ok(match ctx.input(name) {
        Some(v) => {
            let m = v.to_message()?;
            if m.text.is_empty() && m.files.is_empty() && m.content_blocks.is_empty() { LfMessage::new(input) } else { m }
        }
        None => LfMessage::new(input),
    })
}

#[async_trait]
impl Component for ConditionalRouter {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("ConditionalRouter", "If-Else", "flow_controls")
            .description("Routes an input message to a corresponding output based on text comparison.")
            .icon("split")
            .input(InputSpec::message_text("input_text", "Text Input").info("The primary text input for the operation."))
            .input(dropdown("operator", "Operator", ROUTER_OPERATORS, "equals").info("The operator to apply for comparing the texts.").real_time_refresh())
            .input(InputSpec::message_text("match_text", "Match Text").info("The text input to compare against."))
            .input(InputSpec::bool("case_sensitive", "Case Sensitive").value(json!(true)).info("If true, the comparison will be case sensitive.").advanced())
            .input(InputSpec::message("true_case_message", "Case True").info("The message to pass if the condition is True.").advanced())
            .input(InputSpec::message("false_case_message", "Case False").info("The message to pass if the condition is False.").advanced())
            .input(InputSpec::int("max_iterations", "Max Iterations").value(json!(10)).info("The maximum number of iterations for the conditional router.").advanced())
            .input(dropdown("default_route", "Default Route", &["true_result", "false_result"], "false_result").info("The default route to take when max iterations are reached.").advanced())
            .output(OutputDef::new("true_result", "True", &["Message"]).method("true_response").group_outputs())
            .output(OutputDef::new("false_result", "False", &["Message"]).method("false_response").group_outputs())
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let input = ctx.text("input_text")?;
        let op = text_or(ctx, "operator", "equals")?;
        let cond = evaluate_condition(&input, &ctx.text("match_text")?, &op, bool_or(ctx, "case_sensitive", true)?);
        let forced_key = format!("{}_forced_route", ctx.vertex_id);
        if ctx.once("iteration_updated") {
            let stop = if cond { "false_result" } else { "true_result" };
            let it = ctx.ctx_incr(&format!("{}_iteration", ctx.vertex_id));
            let max = int_or(ctx, "max_iterations", 10)?;
            let default_route = text_or(ctx, "default_route", "false_result")?;
            if it >= max && stop == default_route {
                // iteration cap reached: let the default route run and break the cycle
                ctx.clear_exclusions();
                ctx.stop(if stop == "true_result" { "false_result" } else { "true_result" });
                ctx.ctx_set(&forced_key, json!(default_route));
            } else {
                ctx.stop(stop);
                ctx.exclude_branch(stop);
                ctx.ctx_set(&forced_key, Value::Null);
            }
        }
        let active = match ctx.ctx_get(&forced_key).as_ref().and_then(Value::as_str) {
            Some(forced) => forced == output,
            None => (output == "true_result") == cond,
        };
        if !active {
            return Ok(message_value(""));
        }
        let m = case_message(ctx, if output == "true_result" { "true_case_message" } else { "false_case_message" }, &input)?;
        ctx.set_status(json!(m.text));
        Ok(FlowValue::Message(m))
    }
}

/// `DataConditionalRouter` ("Condition").
pub struct DataConditionalRouter;

#[async_trait]
impl Component for DataConditionalRouter {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("DataConditionalRouter", "Condition", "flow_controls")
            .description("Route Data object(s) based on a condition applied to a specified key, including boolean validation.")
            .icon("split")
            .input(InputSpec::data("data_input", "Data Input").list().info("The Data object or list of Data objects to process"))
            .input(InputSpec::message_text("key_name", "Key Name").info("The name of the key in the Data object(s) to check"))
            .input(dropdown("operator", "Operator", &["equals", "not equals", "contains", "starts with", "ends with", "boolean validator"], "equals").info("The operator to apply for comparing the values. 'boolean validator' treats the value as a boolean."))
            .input(InputSpec::message_text("compare_value", "Match Text").info("The value to compare against (not used for boolean validator)"))
            .output(OutputDef::new("true_output", "True Output", &["Data", "JSON"]).method("process_data").group_outputs())
            .output(OutputDef::new("false_output", "False Output", &["Data", "JSON"]).method("process_data").group_outputs())
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let items = input_data_items(ctx, "data_input")?;
        let key = ctx.text("key_name")?;
        let op = text_or(ctx, "operator", "equals")?;
        let cmp = ctx.text("compare_value")?;
        let (mut yes, mut no) = (Vec::new(), Vec::new());
        for d in items {
            let v = d.data.get(&key).map(json_to_string).unwrap_or_default();
            let ok = if op == "boolean validator" {
                match d.data.get(&key) {
                    Some(Value::Bool(b)) => *b,
                    Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
                    Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
                    _ => false,
                }
            } else {
                evaluate_condition(&v, &cmp, &op, true)
            };
            if ok { yes.push(d) } else { no.push(d) }
        }
        let take_true = !yes.is_empty() || no.is_empty();
        if ctx.once("route") {
            let stop = if take_true { "false_output" } else { "true_output" };
            ctx.stop(stop);
            ctx.exclude_branch(stop);
        }
        let chosen = if output == "true_output" { yes } else { no };
        let active = (output == "true_output") == take_true;
        if !active {
            return Ok(FlowValue::Data(Data::default()));
        }
        Ok(if chosen.len() == 1 { FlowValue::Data(chosen.into_iter().next().unwrap_or_default()) } else { FlowValue::List(chosen.into_iter().map(FlowValue::Data).collect()) })
    }
}

/// `LoopComponent`: runs the loop body once per item; `done` aggregates the results.
pub struct LoopComponent;

#[async_trait]
impl Component for LoopComponent {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("LoopComponent", "Loop", "flow_controls")
            .description("Iterates through Data or Message objects, processing items individually and aggregating results from loop inputs.")
            .icon("infinity")
            .input(InputSpec::handle("data", "Inputs", &["DataFrame", "Table", "Data", "Message"]).info("Data to iterate over. Accepts DataFrame, Table, Data, or Message."))
            .output(OutputDef::new("item", "Item", &["Data"]).method("item_output").allows_loop(&["Message"]).group_outputs().no_tool())
            .output(OutputDef::new("done", "Done", &["DataFrame", "Table"]).method("done_output").group_outputs().no_tool())
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        if output != "done" {
            return Err(ComponentError::build("the loop 'item' output is driven by the engine"));
        }
        let items = match ctx.require("data")? {
            FlowValue::Message(m) => vec![FlowValue::Message(m.clone())],
            other => other.items(),
        };
        let results = ctx.run_loop_body(items).await?;
        let mut rows = Vec::new();
        for r in results {
            match r {
                FlowValue::Table(t) => rows.extend(t.rows),
                other => rows.push(other.to_data()?.data),
            }
        }
        Ok(FlowValue::Table(Table::from_rows(rows)))
    }
}

const MAX_FLOW_DEPTH: u32 = 5;
const DEPTH_VAR: &str = "__weftra_depth";

async fn run_sub_flow(opts: &BuiltinOptions, ctx: &ComponentContext, flow_ref: &str, input: Option<String>, tweaks: Tweaks) -> Result<FlowValue, ComponentError> {
    let loader = opts.flows.as_ref().ok_or_else(|| ComponentError::build("no flow loader is configured; cannot run another flow"))?;
    let engine = opts.engine.get().ok_or_else(|| ComponentError::build("the flow engine is not bound to the component options"))?;
    let depth: u32 = ctx.get_variable(DEPTH_VAR).await.and_then(|d| d.parse().ok()).unwrap_or(0);
    if depth >= MAX_FLOW_DEPTH {
        return Err(ComponentError::build(format!("flows are nested more than {MAX_FLOW_DEPTH} levels deep (recursion?)")));
    }
    let flow = loader.load_flow_for(ctx.user_id(), flow_ref).await?;
    let mut req = RunRequest {
        flow_id: flow.id.as_str().map(str::to_owned),
        input_value: input,
        input_type: "any".into(),
        output_type: "any".into(),
        session_id: Some(ctx.session_id.clone()).filter(|s| !s.is_empty()),
        tweaks,
        cancel: ctx.cancel_token(),
        // the child runs as the parent's user (variables, host services) with the same model override
        user_id: ctx.user_id().map(str::to_owned),
        model_override: ctx.model_override().map(str::to_owned),
        ..RunRequest::default()
    };
    req.request_variables.insert(DEPTH_VAR.into(), (depth + 1).to_string());
    let resp = engine.run(&flow.data, req).await.map_err(|e| ComponentError::build(format!("flow '{flow_ref}' failed: {e}")))?;
    let text = resp.text();
    let mut m = serde_json::Map::new();
    m.insert("text".into(), json!(text));
    m.insert("outputs".into(), serde_json::to_value(&resp.outputs).unwrap_or(Value::Null));
    Ok(FlowValue::Data(Data::from_map(m)))
}

fn tweaks_from(ctx: &ComponentContext, field: &str) -> Tweaks {
    match ctx.input(field).map(FlowValue::to_json_value) {
        Some(v @ Value::Object(_)) => weftra_core::tweaks::tweaks_from_value(&v),
        _ => Tweaks::new(),
    }
}

/// `RunFlow`: run another flow by id or name.
pub struct RunFlow {
    opts: BuiltinOptions,
}

impl RunFlow {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for RunFlow {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("RunFlow", "Run Flow", "flow_controls")
            .description("Executes another flow from within the same project. Can also be used as a tool for agents.")
            .icon("Workflow")
            .input(InputSpec::dropdown("flow_name_selected", "Flow Name", &[]).info("The name of the flow to run.").real_time_refresh())
            .input(InputSpec::str("flow_id_selected", "Flow ID").info("The ID of the flow to run."))
            .input(InputSpec::message_text("session_id", "Session ID").info("The session ID to run the flow in.").advanced())
            .input(InputSpec::bool("cache_flow", "Cache Flow").value(json!(false)).info("Whether to cache the selected flow.").advanced())
            .input(InputSpec::message_text("input_value", "Input").tool_mode().info("Text sent to the flow's input components."))
            .input(InputSpec::dict("flow_tweak_data", "Flow Tweak Data").advanced().info("Tweaks per node id: {\"Node-id\": {\"field\": value}}."))
            .output(OutputDef::new("run_outputs", "Run Outputs", &["Data", "JSON"]).method("run_flow_outputs"));
        t.beta = true;
        t
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let flow = opt(ctx, "flow_id_selected")?.or(opt(ctx, "flow_name_selected")?).ok_or_else(|| ComponentError::build("select a flow to run"))?;
        run_sub_flow(&self.opts, ctx, &flow, opt(ctx, "input_value")?, tweaks_from(ctx, "flow_tweak_data")).await
    }
}

/// `SubFlow` (legacy): run another flow by name.
pub struct SubFlow {
    opts: BuiltinOptions,
}

impl SubFlow {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for SubFlow {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("SubFlow", "Sub Flow", "flow_controls")
            .description("Generates a Component from a Flow, with all of its inputs, and runs it.")
            .icon("Workflow")
            .input(InputSpec::dropdown("flow_name", "Flow Name", &[]).info("The name of the flow to run.").real_time_refresh())
            .input(InputSpec::message_text("input_value", "Input").tool_mode())
            .input(InputSpec::dict("tweaks", "Tweaks").advanced())
            .output(OutputDef::new("flow_outputs", "Flow Outputs", &["Data", "JSON"]).method("generate_results"));
        t.legacy = true;
        t
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let flow = opt(ctx, "flow_name")?.ok_or_else(|| ComponentError::build("select a flow to run"))?;
        run_sub_flow(&self.opts, ctx, &flow, opt(ctx, "input_value")?, tweaks_from(ctx, "tweaks")).await
    }
}
