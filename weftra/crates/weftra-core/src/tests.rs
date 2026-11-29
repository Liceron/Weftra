//! Engine tests with small test components (echo, uppercase, concat, router, loop, failing, slow, ...).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nexura_core::{Tool, ToolContext};
use serde_json::{json, Map, Value};

use crate::component::*;
use crate::engine::*;
use crate::error::{ComponentError, FlowError};
use crate::events::{BuildEvent, VecSink};
use crate::graph::{BuildOptions, Graph};
use crate::registry::{set_tool_mode, ComponentRegistry, TOOLS_METADATA_FIELD};
use crate::sort::sort_vertices;
use crate::tools::{component_toolkit, FlowTool};
use crate::tweaks::tweaks_from_value;
use crate::value::*;
use crate::wire::*;

mod ext;
mod hitl;
mod prepared;

// ------------------------------------------------------------------------------------------
// Test components
// ------------------------------------------------------------------------------------------

type SyncFn = dyn Fn(&str, &ComponentContext) -> Result<FlowValue, ComponentError> + Send + Sync;

/// A component defined by a template and a synchronous closure.
struct FnComp {
    tpl: ComponentTemplate,
    f: Box<SyncFn>,
}

#[async_trait]
impl Component for FnComp {
    fn template(&self) -> ComponentTemplate {
        self.tpl.clone()
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        (self.f)(output, ctx)
    }
}

fn fnc(tpl: ComponentTemplate, f: impl Fn(&str, &ComponentContext) -> Result<FlowValue, ComponentError> + Send + Sync + 'static) -> FnComp {
    FnComp { tpl, f: Box::new(f) }
}

fn msg(t: impl Into<String>) -> FlowValue {
    FlowValue::Message(LfMessage::new(t))
}

fn simple(name: &str) -> ComponentTemplate {
    ComponentTemplate::new(name, name, "test").input(InputSpec::message_text("input_value", "Input").tool_mode()).output(OutputDef::new("out", "Out", &["Message"]))
}

fn echo() -> FnComp {
    fnc(simple("Echo"), |_, c| Ok(msg(c.text("input_value")?)))
}
fn upper() -> FnComp {
    fnc(simple("Upper"), |_, c| Ok(msg(c.text("input_value")?.to_uppercase())))
}
fn append() -> FnComp {
    fnc(simple("Append"), |_, c| Ok(msg(format!("{}x", c.text("input_value")?))))
}
fn failing() -> FnComp {
    fnc(simple("Failing"), |_, _| Err(ComponentError::build("boom")))
}
fn concat() -> FnComp {
    let t = ComponentTemplate::new("Concat", "Concat", "test")
        .input(InputSpec::message_text("parts", "Parts").list())
        .input(InputSpec::str("sep", "Separator").value(json!("|")))
        .output(OutputDef::new("out", "Out", &["Message"]));
    fnc(t, |_, c| {
        let parts: Result<Vec<String>, _> = c.list("parts").iter().map(FlowValue::to_text).collect();
        Ok(msg(parts?.join(&c.text("sep")?)))
    })
}
fn multi_out() -> FnComp {
    let t = ComponentTemplate::new("MultiOut", "MultiOut", "test")
        .input(InputSpec::message_text("a", "A").value(json!("A")))
        .input(InputSpec::int("b", "B").value(json!(2)))
        .output(OutputDef::new("first", "First", &["Message"]))
        .output(OutputDef::new("second", "Second", &["Message"]));
    fnc(t, |o, c| if o == "first" { Ok(msg(c.text("a")?)) } else { Ok(msg(c.int_or("b", 0)?.to_string())) })
}
fn make_list() -> FnComp {
    let t = ComponentTemplate::new("MakeList", "MakeList", "test")
        .input(InputSpec::str("items", "Items").value(json!("a,b,c")))
        .output(OutputDef::new("out", "Out", &["DataFrame", "Table"]));
    fnc(t, |_, c| {
        let rows = c.text("items")?.split(',').map(|s| Data::from_text(s).data).collect();
        Ok(FlowValue::Table(Table::from_rows(rows)))
    })
}
fn calc() -> FnComp {
    let t = ComponentTemplate::new("Calc", "Calculator", "tools")
        .description("Does arithmetic")
        .input(InputSpec::int("a", "A").tool_mode().required())
        .input(InputSpec::int("b", "B").tool_mode())
        .output(OutputDef::new("add", "Add", &["Message"]).method("add").info("Add two numbers"))
        .output(OutputDef::new("neg", "Negate", &["Message"]).method("neg"));
    fnc(t, |o, c| {
        let (a, b) = (c.int_or("a", 0)?, c.int_or("b", 0)?);
        Ok(msg(if o == "add" { (a + b).to_string() } else { (-a).to_string() }))
    })
}
fn secret_user() -> FnComp {
    let t = ComponentTemplate::new("SecretUser", "SecretUser", "test")
        .input(InputSpec::secret("api_key", "Key"))
        .output(OutputDef::new("out", "Out", &["Message"]));
    fnc(t, |_, c| Ok(msg(format!("len={}", c.secret("api_key").ok_or(ComponentError::MissingInput("api_key".into()))?.expose().len()))))
}
fn greeter() -> FnComp {
    let t = ComponentTemplate::new("Greeter", "Greeter", "test")
        .input(InputSpec::message_text("input_value", "Input"))
        .input(InputSpec::str("greeting", "Greeting").value(json!("Hello")))
        .input(InputSpec::str("shout", "Shout").advanced())
        .output(OutputDef::new("out", "Out", &["Message"]));
    fnc(t, |_, c| Ok(msg(format!("{}, {}", c.text("greeting")?, c.text("input_value")?))))
}
fn tool_user() -> FnComp {
    let t = ComponentTemplate::new("ToolUser", "ToolUser", "test")
        .input(InputSpec::handle("tools", "Tools", &["Tool"]).list())
        .output(OutputDef::new("out", "Out", &["Message"]));
    // synchronous closure cannot await tool calls; see AsyncToolUser below
    fnc(t, |_, _| Ok(msg("unused")))
}

/// Calls the `add` tool it is given.
struct AsyncToolUser;
#[async_trait]
impl Component for AsyncToolUser {
    fn template(&self) -> ComponentTemplate {
        tool_user().tpl
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let Some(FlowValue::Tools(tools)) = ctx.input("tools") else { return Err(ComponentError::MissingInput("tools".into())) };
        let add = tools.iter().find(|t| t.name() == "add").ok_or_else(|| ComponentError::build("no add tool"))?;
        let out = add.call(json!({"a": 4, "b": 5}), &ToolContext::default()).await.map_err(|e| ComponentError::build(e.to_string()))?;
        Ok(msg(out.content))
    }
}

fn router() -> FnComp {
    let t = ComponentTemplate::new("Router", "If-Else", "flow_controls")
        .input(InputSpec::message_text("input_text", "Text"))
        .input(InputSpec::str("match_text", "Match"))
        .input(InputSpec::int("max_iterations", "Max").value(json!(10)))
        .input(InputSpec::str("default_route", "Default route").value(json!("false_result")))
        .output(OutputDef::new("true_result", "True", &["Message"]).method("true_response").group_outputs())
        .output(OutputDef::new("false_result", "False", &["Message"]).method("false_response").group_outputs());
    fnc(t, |output, ctx| {
        let input = ctx.text("input_text")?;
        let cond = input.contains(&ctx.text("match_text")?);
        let route_to_stop = if cond { "false_result" } else { "true_result" };
        // iterate_and_stop_once: guarded once per build
        let forced_key = format!("{}_forced", ctx.vertex_id);
        if ctx.once("iteration_updated") {
            let it = ctx.ctx_incr(&format!("{}_iteration", ctx.vertex_id));
            let max = ctx.int_or("max_iterations", 10)?;
            if it >= max && route_to_stop == ctx.text("default_route")? {
                ctx.clear_exclusions();
                ctx.stop(if route_to_stop == "true_result" { "false_result" } else { "true_result" });
                ctx.ctx_set(&forced_key, json!(route_to_stop)); // the default route carries the text
            } else {
                ctx.stop(route_to_stop);
                ctx.exclude_branch(route_to_stop);
                ctx.ctx_set(&forced_key, Value::Null);
            }
        }
        let active = match ctx.ctx_get(&forced_key).as_ref().and_then(Value::as_str) {
            Some(f) => f == output,
            None => (output == "true_result") == cond,
        };
        Ok(msg(if active { input } else { String::new() }))
    })
}

struct LoopC;
#[async_trait]
impl Component for LoopC {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("Loop", "Loop", "flow_controls")
            .input(InputSpec::handle("data", "Inputs", &["Table", "Data", "DataFrame"]))
            .output(OutputDef::new("item", "Item", &["Message", "Data"]).allows_loop(&["Message"]))
            .output(OutputDef::new("done", "Done", &["DataFrame", "Table"]))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let items = ctx.require("data")?.items();
        let results = ctx.run_loop_body(items).await?;
        Ok(FlowValue::Table(FlowValue::List(results).to_table()?))
    }
}

struct Slow;
#[async_trait]
impl Component for Slow {
    fn template(&self) -> ComponentTemplate {
        simple("Slow").input(InputSpec::int("ms", "Millis").value(json!(10)))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        tokio::time::sleep(Duration::from_millis(ctx.int_or("ms", 10)? as u64)).await;
        Ok(msg(format!("slow:{}", ctx.text("input_value")?)))
    }
}

struct Counter(Arc<AtomicUsize>);
#[async_trait]
impl Component for Counter {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("Counter", "Counter", "test").output(OutputDef::new("out", "Out", &["Message"]))
    }
    async fn run_output(&self, _o: &str, _c: &ComponentContext) -> Result<FlowValue, ComponentError> {
        Ok(msg((self.0.fetch_add(1, Ordering::SeqCst) + 1).to_string()))
    }
}

struct Probe {
    barrier: tokio::sync::Barrier,
    cur: AtomicUsize,
    max: AtomicUsize,
}
#[async_trait]
impl Component for Probe {
    fn template(&self) -> ComponentTemplate {
        simple("Probe")
    }
    async fn run_output(&self, _o: &str, _c: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let now = self.cur.fetch_add(1, Ordering::SeqCst) + 1;
        self.max.fetch_max(now, Ordering::SeqCst);
        self.barrier.wait().await; // both probes must be inside at the same time
        self.cur.fetch_sub(1, Ordering::SeqCst);
        Ok(msg("p"))
    }
}

struct Chatty;
#[async_trait]
impl Component for Chatty {
    fn template(&self) -> ComponentTemplate {
        simple("Chatty")
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let text = ctx.text("input_value")?;
        let chunks: Vec<String> = text.chars().map(|c| c.to_string()).collect();
        let m = ctx.stream_message(LfMessage::new("").with_sender("Machine", "AI"), futures::stream::iter(chunks)).await?;
        Ok(FlowValue::Message(m))
    }
}

/// Components named like the Langflow ones used by the starter-like fixture.
fn langflow_named() -> Vec<FnComp> {
    let ci = ComponentTemplate::new("ChatInput", "Chat Input", "input_output")
        .input(InputSpec::multiline("input_value", "Input Text"))
        .input(InputSpec::message_text("sender_name", "Sender Name").value(json!("User")))
        .input(InputSpec::message_text("session_id", "Session ID"))
        .output(OutputDef::new("message", "Chat Message", &["Message"]).method("message_response"));
    let pt = ComponentTemplate::new("Prompt Template", "Prompt", "prompts")
        .input(InputSpec::new("template", "Template", InputKind::Prompt { mustache: false }))
        .input(InputSpec::message_text("question", "question"))
        .output(OutputDef::new("prompt", "Prompt", &["Message"]).method("build_prompt"));
    let lm = ComponentTemplate::new("LanguageModelComponent", "Language Model", "models")
        .input(InputSpec::message("input_value", "Input"))
        .input(InputSpec::message("system_message", "System"))
        .input(InputSpec::secret("api_key", "API Key"))
        .output(OutputDef::new("text_output", "Model Response", &["Message"]).method("text_response"))
        .output(OutputDef::new("model_output", "Language Model", &["LanguageModel"]).method("build_model"));
    let co = ComponentTemplate::new("ChatOutput", "Chat Output", "input_output")
        .input(InputSpec::message("input_value", "Inputs").with_input_types(&["Data", "JSON", "DataFrame", "Table", "Message"]).required())
        .output(OutputDef::new("message", "Output Message", &["Message"]).method("message_response"));
    vec![
        fnc(ci, |_, c| {
            let mut m = LfMessage::new(c.text("input_value")?).with_sender("User", &c.text("sender_name")?);
            m.session_id = c.text_opt("session_id")?;
            Ok(FlowValue::Message(m))
        }),
        fnc(pt, |_, c| Ok(msg(c.text("template")?.replace("{question}", &c.text("question")?)))),
        fnc(lm, |o, c| {
            if o != "text_output" {
                return Err(ComponentError::build("model_output not supported in test"));
            }
            if c.secret("api_key").is_none() {
                return Err(ComponentError::build("no API key"));
            }
            Ok(msg(format!("{} => {}", c.text("system_message")?, c.text("input_value")?.to_uppercase())))
        }),
        fnc(co, |_, c| Ok(FlowValue::Message(c.message("input_value")?))),
    ]
}

struct Fixture {
    registry: Arc<ComponentRegistry>,
    probe: Arc<Probe>,
    counter: Arc<AtomicUsize>,
}

fn setup() -> Fixture {
    let mut r = ComponentRegistry::with_default_aliases();
    r.register(echo()).register(upper()).register(append()).register(failing()).register(concat()).register(multi_out());
    r.register(make_list()).register(calc()).register(secret_user()).register(greeter()).register(router());
    r.register(tool_user()).register(LoopC).register(Slow).register(Chatty);
    for c in langflow_named() {
        r.register(c);
    }
    let counter = Arc::new(AtomicUsize::new(0));
    r.register(Counter(counter.clone()));
    r.register_arc(Arc::new(AsyncToolUser));
    let probe = Arc::new(Probe { barrier: tokio::sync::Barrier::new(2), cur: AtomicUsize::new(0), max: AtomicUsize::new(0) });
    r.register_arc(probe.clone());
    Fixture { registry: Arc::new(r), probe, counter }
}

// ------------------------------------------------------------------------------------------
// Flow builder
// ------------------------------------------------------------------------------------------

struct Fb {
    reg: Arc<ComponentRegistry>,
    nodes: Vec<NodeDoc>,
    edges: Vec<EdgeDoc>,
}

impl Fb {
    fn new(reg: &Arc<ComponentRegistry>) -> Self {
        Self { reg: reg.clone(), nodes: vec![], edges: vec![] }
    }
    fn node(mut self, id: &str, ty: &str) -> Self {
        let fe = self.reg.frontend_node(ty).unwrap_or_else(|| panic!("unknown test component {ty}"));
        self.nodes.push(NodeDoc {
            id: id.into(),
            node_type: "genericNode".to_owned().into(),
            position: Maybe::Absent,
            data: NodeData { id: id.to_owned().into(), component: ty.to_owned().into(), node: Maybe::Value(fe), ..NodeData::default() },
            extra: Map::new(),
        });
        self
    }
    fn nd(&mut self, id: &str) -> &mut NodeDoc {
        self.nodes.iter_mut().find(|n| n.id == id).unwrap()
    }
    fn val(mut self, id: &str, field: &str, v: Value) -> Self {
        self.nd(id).data.frontend_mut().field_mut(field).unwrap().value = Maybe::Value(v);
        self
    }
    fn frozen(mut self, id: &str) -> Self {
        self.nd(id).data.frontend_mut().frozen = true.into();
        self
    }
    fn tool_mode(mut self, id: &str) -> Self {
        let ty = self.nd(id).component_type();
        let tpl = self.reg.template(&ty).unwrap().clone();
        set_tool_mode(self.nd(id).data.frontend_mut(), &tpl, true);
        self
    }
    fn source_handle(&mut self, s: &str, out: &str) -> SourceHandle {
        let n = self.nd(s);
        let o = n.data.frontend().outputs().iter().find(|o| o.name_str() == out).unwrap().clone();
        let types: Vec<&str> = o.types_slice().iter().map(String::as_str).collect();
        SourceHandle::new(&n.component_type(), s, out, &types)
    }
    fn push_edge(mut self, s: &str, t: &str, sh: SourceHandle, th: TargetHandle) -> Self {
        let mut e = EdgeDoc {
            id: Maybe::Absent,
            source: s.into(),
            target: t.into(),
            source_handle: Maybe::Absent,
            target_handle: Maybe::Absent,
            data: Maybe::Value(EdgeData { source_handle: sh.into(), target_handle: th.into(), extra: Map::new() }),
            extra: Map::new(),
        };
        e.canonicalize(crate::handle::EDGE_PREFIX_REACTFLOW, crate::handle::HandleStyle::Compact).unwrap();
        self.edges.push(e);
        self
    }
    fn edge(mut self, s: &str, out: &str, t: &str, field: &str) -> Self {
        let sh = self.source_handle(s, out);
        let f = self.nd(t).data.frontend().field(field).unwrap_or_else(|| panic!("no field {field} on {t}")).clone();
        let its: Vec<&str> = f.input_types_slice().iter().map(String::as_str).collect();
        let th = TargetHandle::field(field, t, &its, f.type_name());
        self.push_edge(s, t, sh, th)
    }
    fn loop_edge(mut self, s: &str, out: &str, loop_id: &str, loop_out: &str) -> Self {
        let sh = self.source_handle(s, out);
        let lo = self.nd(loop_id).data.frontend().outputs().iter().find(|o| o.name_str() == loop_out).unwrap().clone();
        let th = TargetHandle {
            data_type: self.nd(loop_id).component_type().into(),
            id: loop_id.to_owned().into(),
            name: loop_out.to_owned().into(),
            output_types: lo.types.clone(),
            ..TargetHandle::default()
        };
        self.push_edge(s, loop_id, sh, th)
    }
    fn data(self) -> FlowData {
        FlowData { nodes: self.nodes, edges: self.edges, viewport: Maybe::Absent, extra: Map::new() }
    }
}

fn engine(fx: &Fixture) -> FlowEngine {
    FlowEngine::new(fx.registry.clone())
}

fn text_of(resp: &RunResponse, id: &str) -> String {
    let rd = resp.outputs[0].outputs.iter().find(|r| r.component_id == id).unwrap_or_else(|| panic!("no result for {id}"));
    rd.messages[0].message.clone()
}

fn built_text(s: &BuildSummary, id: &str) -> String {
    let r = s.vertex_results.get(id).unwrap_or_else(|| panic!("{id} was not built"));
    r.outputs.values().next().unwrap().to_text().unwrap()
}

// ------------------------------------------------------------------------------------------
// Engine tests
// ------------------------------------------------------------------------------------------

#[tokio::test]
async fn linear_flow_runs_and_shapes_the_run_response() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("Echo-1", "Echo")
        .node("Upper-1", "Upper")
        .node("ChatOutput-1", "Echo")
        .val("Echo-1", "input_value", json!("hello"))
        .edge("Echo-1", "out", "Upper-1", "input_value")
        .edge("Upper-1", "out", "ChatOutput-1", "input_value")
        .data();
    let resp = engine(&fx).run(&data, RunRequest { flow_id: Some("flow-1".into()), output_type: "any".into(), ..RunRequest::default() }).await.unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "HELLO");
    let j = serde_json::to_value(&resp).unwrap();
    assert_eq!(j["session_id"], "flow-1"); // session defaults to the flow id
    let rd = &j["outputs"][0]["outputs"][0];
    for k in ["results", "artifacts", "outputs", "logs", "messages", "timedelta", "duration", "component_display_name", "component_id", "used_frozen_result"] {
        assert!(rd.get(k).is_some(), "missing key {k}");
    }
    assert_eq!(rd["results"]["out"]["text"], "HELLO");
    assert_eq!(rd["outputs"]["out"]["type"], "message");
    assert_eq!(rd["artifacts"]["out"]["type"], "message");
    assert_eq!(rd["messages"][0]["type"], "text");
    assert_eq!(rd["messages"][0]["component_id"], "ChatOutput-1");
    assert_eq!(j["outputs"][0]["inputs"]["input_value"], "");
    assert_eq!(resp.text(), "HELLO");
}

#[tokio::test]
async fn fan_out_fan_in_keeps_edge_order_for_list_inputs() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("Echo-1", "Echo")
        .node("Upper-1", "Upper")
        .node("Append-1", "Append")
        .node("Concat-1", "Concat")
        .node("ChatOutput-1", "Echo")
        .val("Echo-1", "input_value", json!("ab"))
        .edge("Echo-1", "out", "Upper-1", "input_value")
        .edge("Echo-1", "out", "Append-1", "input_value")
        .edge("Append-1", "out", "Concat-1", "parts") // edge order: Append first, then Upper
        .edge("Upper-1", "out", "Concat-1", "parts")
        .edge("Concat-1", "out", "ChatOutput-1", "input_value")
        .data();
    let resp = engine(&fx).run(&data, RunRequest { output_type: "any".into(), ..RunRequest::default() }).await.unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "abx|AB");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_vertices_run_concurrently() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("Echo-1", "Echo")
        .node("Probe-1", "Probe")
        .node("Probe-2", "Probe")
        .node("Concat-1", "Concat")
        .node("ChatOutput-1", "Echo")
        .edge("Echo-1", "out", "Probe-1", "input_value")
        .edge("Echo-1", "out", "Probe-2", "input_value")
        .edge("Probe-1", "out", "Concat-1", "parts")
        .edge("Probe-2", "out", "Concat-1", "parts")
        .edge("Concat-1", "out", "ChatOutput-1", "input_value")
        .data();
    // the barrier needs both probes inside at once; a sequential scheduler would deadlock
    let eng = engine(&fx);
    let run = eng.run(&data, RunRequest { output_type: "any".into(), ..RunRequest::default() });
    let resp = tokio::time::timeout(Duration::from_secs(10), run).await.expect("probes did not overlap").unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "p|p");
    assert_eq!(fx.probe.max.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn router_runs_one_branch_and_excludes_the_other() {
    let fx = setup();
    let flow = |match_text: &str| {
        Fb::new(&fx.registry)
            .node("Echo-1", "Echo")
            .node("Router-1", "Router")
            .node("Upper-A", "Upper")
            .node("Append-A2", "Append")
            .node("ChatOutput-A", "Echo")
            .node("Upper-B", "Upper")
            .node("Append-B2", "Append")
            .node("ChatOutput-B", "Echo")
            .val("Echo-1", "input_value", json!("hello"))
            .val("Router-1", "match_text", json!(match_text))
            .edge("Echo-1", "out", "Router-1", "input_text")
            .edge("Router-1", "true_result", "Upper-A", "input_value")
            .edge("Upper-A", "out", "Append-A2", "input_value")
            .edge("Append-A2", "out", "ChatOutput-A", "input_value")
            .edge("Router-1", "false_result", "Upper-B", "input_value")
            .edge("Upper-B", "out", "Append-B2", "input_value")
            .edge("Append-B2", "out", "ChatOutput-B", "input_value")
            .data()
    };
    let sink = Arc::new(VecSink::new());
    let s = engine(&fx).build(&flow("ell"), RunRequest { events: sink.clone(), ..RunRequest::default() }).await.unwrap();
    assert_eq!(built_text(&s, "ChatOutput-A"), "HELLOx");
    for id in ["Upper-B", "Append-B2", "ChatOutput-B"] {
        assert!(!s.vertex_results.contains_key(id), "{id} must not run");
        assert!(s.inactivated.contains(&id.to_owned()));
    }
    // the router's end_vertex lists the not-taken branch as inactivated
    let router_end = sink
        .events()
        .into_iter()
        .find_map(|e| match e {
            BuildEvent::EndVertex { build_data, .. } if build_data.id == "Router-1" => Some(build_data),
            _ => None,
        })
        .unwrap();
    assert_eq!(router_end.inactivated_vertices, vec!["Upper-B", "Append-B2", "ChatOutput-B"]);
    // flipping the condition runs the other branch
    let s = engine(&fx).build(&flow("zzz"), RunRequest::default()).await.unwrap();
    assert_eq!(built_text(&s, "ChatOutput-B"), "HELLOx");
    assert!(!s.vertex_results.contains_key("Upper-A"));
}

/// Documented choice for the merge node fed by both router branches: the shared node is *protected*
/// from the stop (it stays active) and the skipped branch is settled out of its pending predecessors,
/// so it runs as soon as the taken branch delivers. The skipped producer contributes nothing to the list.
#[tokio::test]
async fn merge_node_fed_by_both_branches_runs_with_the_taken_branch_only() {
    let fx = setup();
    let flow = |match_text: &str| {
        Fb::new(&fx.registry)
            .node("Echo-1", "Echo")
            .node("Router-1", "Router")
            .node("Append-A", "Append")
            .node("Upper-B", "Upper")
            .node("Concat-M", "Concat")
            .node("ChatOutput-1", "Echo")
            .val("Echo-1", "input_value", json!("hello"))
            .val("Router-1", "match_text", json!(match_text))
            .edge("Echo-1", "out", "Router-1", "input_text")
            .edge("Router-1", "true_result", "Append-A", "input_value")
            .edge("Router-1", "false_result", "Upper-B", "input_value")
            .edge("Append-A", "out", "Concat-M", "parts")
            .edge("Upper-B", "out", "Concat-M", "parts")
            .edge("Concat-M", "out", "ChatOutput-1", "input_value")
            .data()
    };
    let sink = Arc::new(VecSink::new());
    let eng = engine(&fx);
    let s = tokio::time::timeout(Duration::from_secs(10), eng.build(&flow("ell"), RunRequest { events: sink.clone(), ..RunRequest::default() }))
        .await
        .expect("merge node deadlocked")
        .unwrap();
    assert_eq!(built_text(&s, "Concat-M"), "hellox");
    assert_eq!(built_text(&s, "ChatOutput-1"), "hellox");
    assert!(!s.vertex_results.contains_key("Upper-B"));
    assert!(!s.inactivated.contains(&"Concat-M".to_owned()));
    let s = engine(&fx).build(&flow("zzz"), RunRequest::default()).await.unwrap();
    assert_eq!(built_text(&s, "Concat-M"), "HELLO");
    assert!(!s.vertex_results.contains_key("Append-A"));
}

fn retry_cycle(fx: &Fixture, router_match: &str, max_iter: i64) -> FlowData {
    // A -> R, R.false_result -> A (back edge), R.true_result -> OUT
    Fb::new(&fx.registry)
        .node("Append-A", "Append")
        .node("Router-R", "Router")
        .node("Final-1", "Echo")
        .val("Router-R", "match_text", json!(router_match))
        .val("Router-R", "max_iterations", json!(max_iter))
        .val("Router-R", "default_route", json!("true_result"))
        .edge("Append-A", "out", "Router-R", "input_text")
        .edge("Router-R", "false_result", "Append-A", "input_value")
        .edge("Router-R", "true_result", "Final-1", "input_value")
        .data()
}

#[tokio::test]
async fn cycle_with_router_iterates_until_the_condition_holds() {
    let fx = setup();
    let data = retry_cycle(&fx, "xxx", 10);
    let (g, _) = engine(&fx).build_graph(&data, &Default::default()).unwrap();
    assert_eq!(g.cycle_vertices.len(), 2);
    assert!(g.is_cyclic);
    // outputs of cycle vertices are never cached; the back edge is a cycle edge
    assert!(g.vertices[0].outputs.iter().all(|o| !o.cache));
    assert!(g.edges.iter().filter(|e| e.is_cycle).count() >= 3);
    let sink = Arc::new(VecSink::new());
    let s = engine(&fx).build(&data, RunRequest { events: sink.clone(), ..RunRequest::default() }).await.unwrap();
    assert_eq!(built_text(&s, "Final-1"), "xxx");
    let a_runs = sink.events().iter().filter(|e| matches!(e, BuildEvent::EndVertex { build_data, .. } if build_data.id == "Append-A")).count();
    assert_eq!(a_runs, 3);
    let r_runs = sink.events().iter().filter(|e| matches!(e, BuildEvent::EndVertex { build_data, .. } if build_data.id == "Router-R")).count();
    assert_eq!(r_runs, 3);
}

#[tokio::test]
async fn router_max_iterations_breaks_a_cycle_that_never_satisfies_its_condition() {
    let fx = setup();
    let data = retry_cycle(&fx, "zzz", 3); // never true; escape to the default route at iteration 3
    let s = engine(&fx).build(&data, RunRequest::default()).await.unwrap();
    assert_eq!(built_text(&s, "Final-1"), "xxx");
}

#[tokio::test]
async fn runaway_cycle_hits_the_iteration_limit() {
    let fx = setup();
    let data = retry_cycle(&fx, "zzz", 100_000);
    let mut e = engine(&fx);
    e.max_vertex_runs = 12;
    let err = e.build(&data, RunRequest::default()).await.unwrap_err();
    assert!(matches!(err, FlowError::IterationLimit(_)), "{err:?}");
}

#[tokio::test]
async fn loop_component_runs_its_body_once_per_item_and_aggregates() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("MakeList-1", "MakeList")
        .node("Loop-1", "Loop")
        .node("Upper-1", "Upper")
        .node("ChatOutput-1", "ChatOutput")
        .edge("MakeList-1", "out", "Loop-1", "data")
        .edge("Loop-1", "item", "Upper-1", "input_value")
        .loop_edge("Upper-1", "out", "Loop-1", "item")
        .edge("Loop-1", "done", "ChatOutput-1", "input_value")
        .data();
    let (g, _) = engine(&fx).build_graph(&data, &Default::default()).unwrap();
    let l = g.vertex_index("Loop-1").unwrap();
    let body = &g.loops[&l];
    assert_eq!(body.vertices.len(), 1);
    assert!(body.end_edge.is_some());
    assert!(g.cycle_vertices.contains(&l));
    let sink = Arc::new(VecSink::new());
    let s = engine(&fx).build(&data, RunRequest { events: sink.clone(), ..RunRequest::default() }).await.unwrap();
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    let table = match s.vertex_results["ChatOutput-1"].outputs.values().next().unwrap() {
        FlowValue::Message(m) => m.text.clone(),
        other => panic!("{other:?}"),
    };
    // ChatOutput gets the aggregated Table as a message text (JSON rows)
    let rows: Value = serde_json::from_str(&table).unwrap();
    let texts: Vec<&str> = rows.as_array().unwrap().iter().map(|r| r["text"].as_str().unwrap()).collect();
    assert_eq!(texts, ["A", "B", "C"]);
    // the body vertex ran once per item, the loop vertex once
    let ends = |id: &str| sink.events().iter().filter(|e| matches!(e, BuildEvent::EndVertex { build_data, .. } if build_data.id == id)).count();
    assert_eq!(ends("Upper-1"), 3);
    assert_eq!(ends("Loop-1"), 1);
    assert_eq!(ends("ChatOutput-1"), 1);
}

#[tokio::test]
async fn tweaks_override_values_by_id_and_display_name_before_the_run() {
    let fx = setup();
    let data = Fb::new(&fx.registry).node("Echo-1", "Echo").node("ChatOutput-1", "Upper").val("Echo-1", "input_value", json!("orig")).edge("Echo-1", "out", "ChatOutput-1", "input_value").data();
    let e = engine(&fx);
    let base = RunRequest { output_type: "any".into(), ..RunRequest::default() };
    let r = e.run(&data, base.clone()).await.unwrap();
    assert_eq!(text_of(&r, "ChatOutput-1"), "ORIG");
    let r = e.run(&data, RunRequest { tweaks: tweaks_from_value(&json!({"Echo-1": {"input_value": "by id"}})), ..base.clone() }).await.unwrap();
    assert_eq!(text_of(&r, "ChatOutput-1"), "BY ID");
    // display name of Echo is "Echo"
    let r = e.run(&data, RunRequest { tweaks: tweaks_from_value(&json!({"Echo": {"input_value": "by name"}})), ..base }).await.unwrap();
    assert_eq!(text_of(&r, "ChatOutput-1"), "BY NAME");
}

#[tokio::test]
async fn frozen_vertex_is_served_from_the_cache_on_the_second_run() {
    let fx = setup();
    let data = Fb::new(&fx.registry).node("Counter-1", "Counter").node("ChatOutput-1", "Echo").frozen("Counter-1").edge("Counter-1", "out", "ChatOutput-1", "input_value").data();
    let e = engine(&fx);
    let s1 = e.build(&data, RunRequest { flow_id: Some("f".into()), ..RunRequest::default() }).await.unwrap();
    assert_eq!(built_text(&s1, "Counter-1"), "1");
    assert!(!s1.vertex_results["Counter-1"].used_frozen);
    let s2 = e.build(&data, RunRequest { flow_id: Some("f".into()), ..RunRequest::default() }).await.unwrap();
    assert_eq!(built_text(&s2, "Counter-1"), "1");
    assert!(s2.vertex_results["Counter-1"].used_frozen);
    assert_eq!(fx.counter.load(Ordering::SeqCst), 1, "the component must not rebuild");
    // another flow id has its own cache scope
    let s3 = e.build(&data, RunRequest { flow_id: Some("other".into()), ..RunRequest::default() }).await.unwrap();
    assert_eq!(built_text(&s3, "Counter-1"), "2");
    // an unfrozen vertex rebuilds every time
    let data = Fb::new(&fx.registry).node("Counter-1", "Counter").node("ChatOutput-1", "Echo").edge("Counter-1", "out", "ChatOutput-1", "input_value").data();
    let _ = e.build(&data, RunRequest::default()).await.unwrap();
    let _ = e.build(&data, RunRequest::default()).await.unwrap();
    assert_eq!(fx.counter.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn stop_and_start_component_select_subsets() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("Echo-1", "Echo")
        .node("Upper-1", "Upper")
        .node("ChatOutput-1", "Echo")
        .node("Echo-2", "Echo")
        .node("ChatOutput-2", "Echo")
        .val("Echo-1", "input_value", json!("a"))
        .edge("Echo-1", "out", "Upper-1", "input_value")
        .edge("Upper-1", "out", "ChatOutput-1", "input_value")
        .edge("Echo-2", "out", "ChatOutput-2", "input_value")
        .data();
    let e = engine(&fx);
    let stop = e.build(&data, RunRequest { stop_component_id: Some("Upper-1".into()), ..RunRequest::default() }).await.unwrap();
    let mut built: Vec<&str> = stop.vertex_results.keys().map(String::as_str).collect();
    built.sort_unstable();
    assert_eq!(built, ["Echo-1", "Upper-1"]);
    let start = e.build(&data, RunRequest { start_component_id: Some("Upper-1".into()), ..RunRequest::default() }).await.unwrap();
    let mut built: Vec<&str> = start.vertex_results.keys().map(String::as_str).collect();
    built.sort_unstable();
    assert_eq!(built, ["ChatOutput-1", "Echo-1", "Upper-1"], "start keeps the ancestors of everything downstream and drops unrelated vertices");
    let err = e.build(&data, RunRequest { start_component_id: Some("Upper-1".into()), stop_component_id: Some("Upper-1".into()), ..RunRequest::default() }).await.unwrap_err();
    assert!(matches!(err, FlowError::Request(_)));
    let err = e.build(&data, RunRequest { stop_component_id: Some("Nope-1".into()), ..RunRequest::default() }).await.unwrap_err();
    assert!(matches!(err, FlowError::VertexNotFound(_)));
}

#[tokio::test]
async fn event_stream_ordering_for_a_linear_flow_with_streaming() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("Echo-1", "Echo")
        .node("Chatty-1", "Chatty")
        .node("ChatOutput-1", "Echo")
        .val("Echo-1", "input_value", json!("hi"))
        .edge("Echo-1", "out", "Chatty-1", "input_value")
        .edge("Chatty-1", "out", "ChatOutput-1", "input_value")
        .data();
    let sink = Arc::new(VecSink::new());
    engine(&fx).build(&data, RunRequest { events: sink.clone(), ..RunRequest::default() }).await.unwrap();
    let evs = sink.events();
    let names = sink.names();
    assert_eq!(names[0], "vertices_sorted");
    assert_eq!(names[1], "build_start");
    assert!(matches!(&evs[1], BuildEvent::BuildStart { id: None }));
    assert_eq!(*names.last().unwrap(), "end");
    let pos = |pred: &dyn Fn(&BuildEvent) -> bool| evs.iter().position(pred).unwrap();
    let start_of = |id: &str| pos(&|e| matches!(e, BuildEvent::BuildStart { id: Some(i) } if i == id));
    let end_of = |id: &str| pos(&|e| matches!(e, BuildEvent::EndVertex { build_data, .. } if build_data.id == id));
    for id in ["Echo-1", "Chatty-1", "ChatOutput-1"] {
        assert!(start_of(id) < end_of(id));
    }
    assert!(end_of("Echo-1") < start_of("Chatty-1"));
    assert!(end_of("Chatty-1") < start_of("ChatOutput-1"));
    // streaming: partial add_message, tokens, complete add_message, all inside the Chatty build
    let chatty: Vec<&BuildEvent> = evs[start_of("Chatty-1")..=end_of("Chatty-1")].iter().collect();
    let kinds: Vec<&str> = chatty.iter().map(|e| e.name()).collect();
    assert_eq!(kinds, ["build_start", "add_message", "token", "token", "add_message", "end_vertex"]);
    let BuildEvent::AddMessage(first) = chatty[1] else { panic!() };
    let BuildEvent::AddMessage(last) = chatty[4] else { panic!() };
    assert_eq!(first["properties"]["state"], "partial");
    assert_eq!(last["properties"]["state"], "complete");
    assert_eq!(last["text"], "hi");
    let BuildEvent::Token { chunk, id } = chatty[2] else { panic!() };
    assert_eq!(chunk, "h");
    assert_eq!(Some(id.as_str()), first["id"].as_str());
    // end_vertex payload shape
    let BuildEvent::EndVertex { build_data, output_meta } = &evs[end_of("Echo-1")] else { panic!() };
    assert!(build_data.valid);
    assert_eq!(build_data.next_vertices_ids, vec!["Chatty-1"]);
    assert_eq!(build_data.data.outputs["out"].kind, "message");
    assert!(output_meta["outputs"].get("out").is_some());
    assert_eq!(output_meta["component_id"], "Echo-1");
    assert_eq!(output_meta["is_terminal"], false);
    let ndjson = evs[end_of("Echo-1")].to_ndjson();
    assert!(ndjson.starts_with("{\"event\":\"end_vertex\"") || ndjson.contains("\"event\":\"end_vertex\""));
    // the AG-UI adapter turns the same stream into a coherent run
    let mut t = crate::agui::AguiTranslator::new("r1", "t1", true);
    let mut out: Vec<Value> = t.start();
    for e in &evs {
        out.extend(t.translate(e));
    }
    let types: Vec<&str> = out.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(types[0], "RUN_STARTED");
    assert_eq!(*types.last().unwrap(), "RUN_FINISHED");
    let s = types.iter().position(|t| *t == "TEXT_MESSAGE_START").unwrap();
    let e = types.iter().position(|t| *t == "TEXT_MESSAGE_END").unwrap();
    assert!(s < e);
    assert_eq!(types.iter().filter(|t| **t == "TEXT_MESSAGE_CONTENT").count(), 2);
}

#[tokio::test]
async fn failing_vertex_fail_fast_and_continue_modes() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("Echo-1", "Echo")
        .node("Failing-1", "Failing")
        .node("ChatOutput-1", "Echo")
        .node("Upper-1", "Upper")
        .node("ChatOutput-2", "Echo")
        .val("Echo-1", "input_value", json!("x"))
        .edge("Echo-1", "out", "Failing-1", "input_value")
        .edge("Failing-1", "out", "ChatOutput-1", "input_value")
        .edge("Echo-1", "out", "Upper-1", "input_value")
        .edge("Upper-1", "out", "ChatOutput-2", "input_value")
        .data();
    let e = engine(&fx);
    let sink = Arc::new(VecSink::new());
    let err = e.run(&data, RunRequest { events: sink.clone(), output_type: "any".into(), ..RunRequest::default() }).await.unwrap_err();
    match err {
        FlowError::Vertex { vertex_id, error } => {
            assert_eq!(vertex_id, "Failing-1");
            assert_eq!(error, ComponentError::build("boom"));
        }
        other => panic!("{other:?}"),
    }
    let names = sink.names();
    let ev = names.iter().rposition(|n| *n == "end_vertex").unwrap();
    assert_eq!(names[ev + 1], "error");
    assert_eq!(*names.last().unwrap(), "end");
    let failed = sink.events().into_iter().find_map(|e| match e {
        BuildEvent::EndVertex { build_data, .. } if !build_data.valid => Some(build_data),
        _ => None,
    });
    let failed = failed.unwrap();
    assert_eq!(failed.id, "Failing-1");
    assert_eq!(failed.data.outputs["out"].kind, "error");
    // build mode: the failing branch ends, the sibling branch completes, no `error` event
    let sink = Arc::new(VecSink::new());
    let s = e.build(&data, RunRequest { events: sink.clone(), ..RunRequest::default() }).await.unwrap();
    assert_eq!(s.failed, vec![("Failing-1".to_owned(), "boom".to_owned())]);
    assert_eq!(built_text(&s, "ChatOutput-2"), "X");
    assert!(!s.vertex_results.contains_key("ChatOutput-1"));
    assert!(!sink.names().contains(&"error"));
    assert_eq!(*sink.names().last().unwrap(), "end");
}

#[tokio::test]
async fn cancellation_stops_a_slow_vertex_and_reports_cancelled() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("Echo-1", "Echo")
        .node("Slow-1", "Slow")
        .node("ChatOutput-1", "Echo")
        .val("Slow-1", "ms", json!(30_000))
        .edge("Echo-1", "out", "Slow-1", "input_value")
        .edge("Slow-1", "out", "ChatOutput-1", "input_value")
        .data();
    let cancel = tokio_util::sync::CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        c2.cancel();
    });
    let sink = Arc::new(VecSink::new());
    let started = std::time::Instant::now();
    let err = engine(&fx).run(&data, RunRequest { events: sink.clone(), cancel, ..RunRequest::default() }).await.unwrap_err();
    assert!(matches!(err, FlowError::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(sink.names().contains(&"cancelled"));
    assert_eq!(*sink.names().last().unwrap(), "end");
}

#[tokio::test]
async fn component_timeout_fails_the_vertex() {
    let fx = setup();
    let data = Fb::new(&fx.registry).node("Slow-1", "Slow").node("ChatOutput-1", "Echo").val("Slow-1", "ms", json!(30_000)).edge("Slow-1", "out", "ChatOutput-1", "input_value").data();
    let mut e = engine(&fx);
    e.component_timeout = Some(Duration::from_millis(50));
    let err = e.run(&data, RunRequest::default()).await.unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
}

#[tokio::test]
async fn unknown_components_become_placeholders_that_fail_clearly() {
    let fx = setup();
    let flow = FlowDoc::from_json_str(include_str!("../tests/fixtures/starter_like.json")).unwrap();
    let empty = Arc::new(ComponentRegistry::new());
    let e = FlowEngine::new(empty.clone());
    let (g, _) = e.build_graph(&flow.data, &Default::default()).unwrap();
    assert_eq!(g.report.unknown_components.len(), 4);
    assert!(g.vertices.iter().all(|v| matches!(v.kind, crate::graph::VertexKind::Placeholder)));
    let err = e.run(&flow.data, RunRequest::with_input("q")).await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("not available in Weftra") && msg.contains("example.ChatInput"), "{msg}");
    let _ = fx;
}

#[tokio::test]
async fn starter_like_flow_imports_round_trips_and_runs_end_to_end() {
    let fx = setup();
    let raw: Value = serde_json::from_str(include_str!("../tests/fixtures/starter_like.json")).unwrap();
    let flow = FlowDoc::from_value(raw.clone()).unwrap();
    assert_eq!(flow.to_value(), raw, "lossless round trip");
    // canonical handle encoding matches the id-embedded and the stored strings
    for e in &flow.data.edges {
        let Some(d) = e.data.get() else { continue };
        let (s, t) = (d.source_handle.get().unwrap(), d.target_handle.get().unwrap());
        let id = e.id.as_str().unwrap();
        let prefix = if id.starts_with("xy-edge__") { crate::handle::EDGE_PREFIX_XY } else { crate::handle::EDGE_PREFIX_REACTFLOW };
        assert_eq!(id, crate::handle::edge_id(prefix, &e.source, s, &e.target, t));
        assert_eq!(crate::handle::decode_source_handle(e.source_handle.as_str().unwrap()).unwrap(), *s);
        assert_eq!(crate::handle::decode_target_handle(e.target_handle.as_str().unwrap()).unwrap(), *t);
    }
    let mut vars = HashMap::new();
    vars.insert("MY_API_KEY".to_owned(), "sk-secret-value".to_owned());
    let e = engine(&fx).with_variables(Arc::new(MapVariables(vars)));
    let (g, _) = e.build_graph(&flow.data, &Default::default()).unwrap();
    assert_eq!(g.vertices.len(), 4, "the note node is skipped");
    assert!(g.report.unknown_components.is_empty());
    assert_eq!(g.edges.len(), 4);
    assert!(g.vertex("Prompt-Xy12a").is_some(), "legacy type 'Prompt' resolves through the alias table");
    let sink = Arc::new(VecSink::new());
    let resp = e
        .run(&flow.data, RunRequest { input_value: Some("What is Rust?".into()), session_id: Some("s-1".into()), events: sink.clone(), ..RunRequest::default() })
        .await
        .unwrap();
    assert_eq!(resp.session_id, "s-1");
    assert_eq!(text_of(&resp, "ChatOutput-Co4Rt"), "Answer briefly: What is Rust? => WHAT IS RUST?");
    assert_eq!(resp.outputs[0].outputs[0].messages[0].session_id.as_deref(), Some("s-1"), "session id injected into the ChatInput");
    // secrets never reach events
    let all = sink.events().iter().map(|e| e.to_value().to_string()).collect::<String>();
    assert!(!all.contains("sk-secret-value"));
    // missing variable names the variable, never a value
    let e2 = engine(&fx);
    let err = e2.run(&flow.data, RunRequest::with_input("q")).await.unwrap_err().to_string();
    assert!(err.contains("MY_API_KEY") && err.contains("not found"), "{err}");
}

#[tokio::test]
async fn secrets_are_redacted_and_load_from_db_uses_the_injected_lookup() {
    let fx = setup();
    let mut data = Fb::new(&fx.registry).node("SecretUser-1", "SecretUser").node("ChatOutput-1", "Echo").val("SecretUser-1", "api_key", json!("sk-live-123")).edge("SecretUser-1", "out", "ChatOutput-1", "input_value").data();
    data.nodes[0].data.frontend_mut().field_mut("api_key").unwrap().load_from_db = false.into(); // literal secret
    let sink = Arc::new(VecSink::new());
    let resp = engine(&fx).run(&data, RunRequest { events: sink.clone(), ..RunRequest::default() }).await.unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "len=11");
    let all = sink.events().iter().map(|e| e.to_value().to_string()).collect::<String>();
    assert!(!all.contains("sk-live-123"));
    assert!(all.contains(REDACTED));
    // load_from_db: the field value is a variable name resolved through the injected env lookup
    {
        let f = data.nodes[0].data.frontend_mut().field_mut("api_key").unwrap();
        f.value = Maybe::Value(json!("OPENAI_KEY"));
        f.load_from_db = true.into();
    }
    let env = EnvVariables::with_lookup(|n| (n == "OPENAI_KEY").then(|| "abcdefgh".to_owned()));
    let resp = engine(&fx).with_variables(Arc::new(env)).run(&data, RunRequest::default()).await.unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "len=8");
    // request-scoped variables win over the resolver
    let env = EnvVariables::with_lookup(|_| Some("from-env".to_owned()));
    let mut req = RunRequest::default();
    req.request_variables.insert("OPENAI_KEY".into(), "request-key".into());
    let resp = engine(&fx).with_variables(Arc::new(env)).run(&data, req).await.unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "len=11");
    // a missing variable fails with its name only
    let err = engine(&fx).run(&data, RunRequest::default()).await.unwrap_err().to_string();
    assert!(err.contains("OPENAI_KEY") && err.contains("not found"));
    // a tweak replaces the variable name with a literal and clears load_from_db
    let resp = engine(&fx).run(&data, RunRequest { tweaks: tweaks_from_value(&json!({"SecretUser-1": {"api_key": "literal"}})), ..RunRequest::default() }).await.unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "len=7");
}

#[tokio::test]
async fn two_edges_between_the_same_pair_are_scheduled_consistently() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("MultiOut-1", "MultiOut")
        .node("Concat-1", "Concat")
        .node("ChatOutput-1", "Echo")
        .edge("MultiOut-1", "first", "Concat-1", "parts")
        .edge("MultiOut-1", "second", "Concat-1", "parts")
        .edge("Concat-1", "out", "ChatOutput-1", "input_value")
        .data();
    let (g, _) = engine(&fx).build_graph(&data, &Default::default()).unwrap();
    let c = g.vertex_index("Concat-1").unwrap();
    assert_eq!(g.in_degree[c], 2);
    assert_eq!(g.pred[c].len(), 2);
    let sorted = sort_vertices(&g, None, None).unwrap();
    assert_eq!(sorted.to_run.len(), 3, "the layered sort must reach every vertex");
    let resp = engine(&fx).run(&data, RunRequest::default()).await.unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "A|2");
}

#[test]
fn layers_of_the_basic_prompting_shape_match_the_documented_example() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("ChatInput-1", "Echo")
        .node("Prompt-2", "Echo")
        .node("LM-3", "Concat")
        .node("ChatOutput-4", "Echo")
        .edge("ChatInput-1", "out", "LM-3", "parts")
        .edge("Prompt-2", "out", "LM-3", "parts")
        .edge("LM-3", "out", "ChatOutput-4", "input_value")
        .data();
    let (g, _) = engine(&fx).build_graph(&data, &Default::default()).unwrap();
    let s = sort_vertices(&g, None, None).unwrap();
    let ids: Vec<Vec<&str>> = s.layers.iter().map(|l| l.iter().map(|&v| g.vertices[v].id.as_str()).collect()).collect();
    assert_eq!(ids, vec![vec!["ChatInput-1"], vec!["Prompt-2"], vec!["LM-3"], vec!["ChatOutput-4"]]);
}

#[test]
fn multiple_chat_inputs_are_rejected_when_sorting() {
    let fx = setup();
    let data = Fb::new(&fx.registry).node("ChatInput-1", "Echo").node("ChatInput-2", "Echo").data();
    let (g, _) = engine(&fx).build_graph(&data, &Default::default()).unwrap();
    assert!(matches!(sort_vertices(&g, None, None), Err(FlowError::MultipleChatInputs)));
}

#[test]
fn edge_validation_duplicates_and_structural_errors() {
    let fx = setup();
    // Message output into a Table/Data handle input: incompatible
    let bad = Fb::new(&fx.registry).node("Echo-1", "Echo").node("Loop-1", "Loop");
    let mut bad = bad;
    let sh = bad.source_handle("Echo-1", "out");
    let th = TargetHandle::field("data", "Loop-1", &["Table", "Data", "DataFrame"], "other");
    let bad = bad.push_edge("Echo-1", "Loop-1", sh, th).data();
    let err = Graph::from_flow(&bad, &fx.registry, &BuildOptions::default()).unwrap_err();
    assert!(matches!(err, FlowError::InvalidEdge { .. }));
    let g = Graph::from_flow(&bad, &fx.registry, &BuildOptions { strict_edges: false }).unwrap();
    assert_eq!(g.report.invalid_edges.len(), 1);
    assert!(g.edges.is_empty());
    // Data/JSON and DataFrame/Table interchangeability on a real edge
    let ok = Fb::new(&fx.registry).node("MakeList-1", "MakeList").node("Loop-1", "Loop").edge("MakeList-1", "out", "Loop-1", "data").data();
    assert!(Graph::from_flow(&ok, &fx.registry, &BuildOptions::default()).is_ok());
    // duplicates are removed, first wins
    let dup = Fb::new(&fx.registry).node("Echo-1", "Echo").node("Upper-1", "Upper").edge("Echo-1", "out", "Upper-1", "input_value").edge("Echo-1", "out", "Upper-1", "input_value").data();
    let g = Graph::from_flow(&dup, &fx.registry, &BuildOptions::default()).unwrap();
    assert_eq!(g.edges.len(), 1);
    assert_eq!(g.report.dropped_edges.len(), 1);
    // edge to a missing node is structural
    let mut missing = Fb::new(&fx.registry).node("Echo-1", "Echo").node("Upper-1", "Upper").edge("Echo-1", "out", "Upper-1", "input_value").data();
    missing.edges[0].target = "Ghost-1".into();
    assert!(matches!(Graph::from_flow(&missing, &fx.registry, &BuildOptions::default()), Err(FlowError::Graph(_))));
    // duplicate node ids too
    let dupn = Fb::new(&fx.registry).node("Echo-1", "Echo").node("Echo-1", "Echo").data();
    assert!(matches!(Graph::from_flow(&dupn, &fx.registry, &BuildOptions::default()), Err(FlowError::Graph(_))));
}

#[test]
fn cycle_detection_finds_sccs_and_self_loops() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("Echo-1", "Echo")
        .node("Append-1", "Append")
        .node("Append-2", "Append")
        .node("Append-3", "Append")
        .edge("Echo-1", "out", "Append-1", "input_value")
        .edge("Append-1", "out", "Append-2", "input_value")
        .edge("Append-2", "out", "Append-1", "input_value")
        .edge("Append-3", "out", "Append-3", "input_value")
        .data();
    let (g, _) = engine(&fx).build_graph(&data, &Default::default()).unwrap();
    let names: Vec<&str> = g.cycle_vertices.iter().map(|&v| g.vertices[v].id.as_str()).collect();
    assert_eq!(names, ["Append-1", "Append-2", "Append-3"]);
    assert!(!g.cycle_vertices.contains(&g.vertex_index("Echo-1").unwrap()));
}

#[test]
fn handle_codec_round_trips_awkward_values() {
    let h = SourceHandle::new("Weird\"Type", "id-1", "na\\me ünï", &["A", "B"]);
    for style in [crate::handle::HandleStyle::Compact, crate::handle::HandleStyle::Spaced] {
        let s = crate::handle::encode_source_handle(&h, style);
        assert!(!s.contains('"'));
        assert_eq!(crate::handle::decode_source_handle(&s).unwrap(), h);
    }
}

// ------------------------------------------------------------------------------------------
// Registry, templates, tools
// ------------------------------------------------------------------------------------------

#[test]
fn registry_aliases_catalog_and_node_resolution() {
    let fx = setup();
    let r = &fx.registry;
    assert_eq!(r.canonical_name("Prompt"), Some("Prompt Template"));
    assert_eq!(r.canonical_name("PromptComponent"), Some("Prompt Template"));
    assert_eq!(r.canonical_name("prompt template"), Some("Prompt Template"));
    assert_eq!(r.canonical_name("Nope"), None);
    assert!(r.get("Echo").is_some());
    let all = r.all_types();
    assert_eq!(all["test"]["Echo"]["template"]["_type"], "Component");
    assert_eq!(all["test"]["Echo"]["outputs"][0]["types"], json!(["Message"]));
    assert_eq!(all["input_output"]["ChatInput"]["display_name"], "Chat Input");
    assert!(all["flow_controls"]["Loop"]["outputs"][0]["allows_loop"].as_bool().unwrap());
    // resolution falls back to metadata.component_class_name, then module tail, then id prefix
    let mut nd = NodeData { component: "SomethingRenamed".to_owned().into(), ..NodeData::default() };
    assert!(r.resolve_for_node("Foo-1", &nd).is_none());
    nd.node = Maybe::Value(FrontendNode { metadata: Maybe::Value(json!({"component_class_name": "Echo"})), ..FrontendNode::default() });
    assert_eq!(r.resolve_for_node("Foo-1", &nd).unwrap().0, "Echo");
    nd.node = Maybe::Value(FrontendNode { metadata: Maybe::Value(json!({"module": "lfx.components.x.Upper"})), ..FrontendNode::default() });
    assert_eq!(r.resolve_for_node("Foo-1", &nd).unwrap().0, "Upper");
    nd.node = Maybe::Absent;
    assert_eq!(r.resolve_for_node("Append-9", &nd).unwrap().0, "Append");
}

#[tokio::test]
async fn component_tool_mode_exposes_outputs_as_tools_with_metadata() {
    let fx = setup();
    let tpl = fx.registry.template("Calc").unwrap().clone();
    let mut node = fx.registry.frontend_node("Calc").unwrap();
    set_tool_mode(&mut node, &tpl, true);
    assert!(node.tool_mode.is_true());
    assert_eq!(node.outputs().len(), 1);
    assert_eq!(node.outputs()[0].name_str(), "component_as_tool");
    assert_eq!(node.outputs()[0].method_str(), "to_toolkit");
    assert_eq!(node.outputs()[0].types_slice(), ["Tool"]);
    let meta = node.field(TOOLS_METADATA_FIELD).unwrap();
    let rows = meta.value.get().unwrap().as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["name"], "add");
    assert_eq!(rows[0]["status"], true);
    assert_eq!(rows[0]["args"], json!(["a", "b"]));
    let nd = NodeData { node: Maybe::Value(node.clone()), ..NodeData::default() };
    let ctx = ComponentContext::standalone("Calc-1", Default::default());
    let tools = component_toolkit(fx.registry.get("Calc").unwrap(), &nd, &ctx);
    assert_eq!(tools.iter().map(|t| t.name()).collect::<Vec<_>>(), ["add", "neg"]);
    let spec = tools[0].spec();
    assert_eq!(spec.description, "Add two numbers");
    assert_eq!(spec.parameters["properties"]["a"]["type"], "integer");
    assert_eq!(spec.parameters["required"], json!(["a"]));
    let out = tools[0].call(json!({"a": 2, "b": 3}), &ToolContext::default()).await.unwrap();
    assert_eq!(out.content, "5");
    assert!(tools[0].call(json!({"zzz": 1}), &ToolContext::default()).await.is_err());
    // metadata can rename, re-describe and disable
    let mut node2 = node;
    node2.field_mut(TOOLS_METADATA_FIELD).unwrap().value = Maybe::Value(json!([
        {"name": "add", "description": "Sum numbers", "tags": ["add"], "status": true},
        {"name": "neg", "status": false}]));
    let nd2 = NodeData { node: Maybe::Value(node2), ..NodeData::default() };
    let tools = component_toolkit(fx.registry.get("Calc").unwrap(), &nd2, &ctx);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].spec().description, "Sum numbers");
    // switching tool mode off restores the registry outputs
    let mut n3 = fx.registry.frontend_node("Calc").unwrap();
    set_tool_mode(&mut n3, &tpl, true);
    set_tool_mode(&mut n3, &tpl, false);
    assert_eq!(n3.outputs().len(), 2);
    assert!(n3.field(TOOLS_METADATA_FIELD).is_none());
}

#[tokio::test]
async fn tool_mode_vertex_feeds_a_consumer_and_orphan_tools_are_not_scheduled() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("Calc-1", "Calc")
        .node("Calc-2", "Calc")
        .node("ToolUser-1", "ToolUser")
        .node("ChatOutput-1", "Echo")
        .tool_mode("Calc-1")
        .tool_mode("Calc-2")
        .edge("Calc-1", "component_as_tool", "ToolUser-1", "tools")
        .edge("ToolUser-1", "out", "ChatOutput-1", "input_value")
        .data();
    let s = engine(&fx).build(&data, RunRequest::default()).await.unwrap();
    assert_eq!(built_text(&s, "ChatOutput-1"), "9");
    assert!(!s.vertex_results.contains_key("Calc-2"), "orphan tool vertex must be skipped");
    // ... unless it is the explicit start component
    let s = engine(&fx).build(&data, RunRequest { start_component_id: Some("Calc-2".into()), ..RunRequest::default() }).await.unwrap();
    assert!(s.vertex_results.contains_key("Calc-2"));
}

#[tokio::test]
async fn flow_as_tool_derives_its_schema_and_maps_arguments_to_tweaks() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("ChatInput-1", "Greeter")
        .node("ChatOutput-1", "Echo")
        .edge("ChatInput-1", "out", "ChatOutput-1", "input_value")
        .data();
    let mut flow = FlowDoc::from_graph("Greet Flow", data);
    flow.description = "Greets people".to_owned().into();
    let engine = Arc::new(engine(&fx));
    let tool = FlowTool::new(engine.clone(), Arc::new(flow), None, None);
    let spec = tool.spec();
    assert_eq!(spec.name, "greet_flow");
    assert_eq!(spec.description, "Greets people");
    let props = spec.parameters["properties"].as_object().unwrap();
    assert!(props.contains_key("input_value") && props.contains_key("session_id") && props.contains_key("greeting"));
    assert!(!props.contains_key("shout"), "advanced fields are not part of the schema");
    let out = tool.call(json!({"input_value": "Bob", "greeting": "Hey"}), &ToolContext::default()).await.unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content, "Hey, Bob");
    let out = tool.call(json!({"input_value": "Bob"}), &ToolContext::default()).await.unwrap();
    assert_eq!(out.content, "Hello, Bob");
    assert!(tool.call(json!({"bogus": 1}), &ToolContext::default()).await.is_err());
}

#[tokio::test]
async fn flow_tool_reports_run_failures_as_error_output() {
    let fx = setup();
    let data = Fb::new(&fx.registry).node("ChatInput-1", "Failing").node("ChatOutput-1", "Echo").edge("ChatInput-1", "out", "ChatOutput-1", "input_value").data();
    let tool = FlowTool::new(Arc::new(engine(&fx)), Arc::new(FlowDoc::from_graph("Broken", data)), Some("broken"), Some("d"));
    let out = tool.call(json!({}), &ToolContext::default()).await.unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("boom"));
}

#[test]
fn import_accepts_envelopes_bare_graphs_and_component_exports() {
    let flow: Value = serde_json::from_str(include_str!("../tests/fixtures/starter_like.json")).unwrap();
    let items = parse_import(json!({"flows": [flow.clone(), flow.clone()]})).unwrap();
    assert_eq!(items.len(), 2);
    assert!(matches!(items[0], ImportItem::Flow(_)));
    let bare = flow["data"].clone();
    let items = parse_import(bare).unwrap();
    let ImportItem::Flow(f) = &items[0] else { panic!() };
    assert_eq!(f.data.nodes.len(), 5);
    let comp = json!({"name": "My comp", "is_component": true, "data": {"id": "X-1", "type": "X", "node": {}}});
    assert!(matches!(parse_import(comp).unwrap()[0], ImportItem::Component(_)));
    assert!(parse_import(json!([1])).is_err());
}

#[test]
fn flow_value_type_names_and_core_conversions() {
    assert_eq!(FlowValue::Data(Data::default()).type_names(), ["Data", "JSON"]);
    assert_eq!(FlowValue::Table(Table::default()).type_names(), ["DataFrame", "Table"]);
    assert!(types_compatible(&FlowValue::Table(Table::default()).type_names(), &["Table".to_owned()]));
    let tool: nexura_core::DynTool = Arc::new(nexura_core::FnTool::new(nexura_core::ToolSpec::new("t", "d", json!({})), |_, _| async { Ok(nexura_core::ToolOutput::text("x")) }));
    let v = FlowValue::Tools(vec![tool]);
    assert_eq!(v.type_names(), ["Tool"]);
    assert_eq!(v.to_json()[0]["name"], "t");
    assert!(v.to_text().is_err());
}
