//! Tests of the spec-10 engine additions: group ungrouping, template reconciliation, refresh plumbing,
//! default fields, the terminal `output` event.

use super::*;
use crate::graph::ungroup;
use crate::reconcile::{reconcile_flow, reconcile_node, NOTE_ADDED_FIELD, NOTE_SELECTED_OUTPUT, NOTE_UNKNOWN_FIELD};

/// Turn `inner` into a group node: `fields` = `(group field, inner id, inner field, value)`,
/// `outputs` = `(group output, inner id, inner output)`.
fn group(reg: &Arc<ComponentRegistry>, id: &str, inner: FlowData, fields: &[(&str, &str, &str, Option<Value>)], outputs: &[(&str, &str, &str)]) -> NodeDoc {
    let mut fe = FrontendNode { display_name: "Group".to_owned().into(), ..FrontendNode::default() };
    for (gf, iid, ifield, value) in fields {
        let n = inner.nodes.iter().find(|n| n.id == *iid).expect("inner node");
        let mut f = n.data.frontend().field(ifield).expect("inner field").clone();
        f.proxy = Maybe::Value(json!({"id": iid, "field": ifield}));
        if let Some(v) = value {
            f.value = Maybe::Value(v.clone());
        }
        fe.template_mut().insert((*gf).to_owned(), TemplateEntry::Field(Box::new(f)));
    }
    let mut outs = Vec::new();
    for (go, iid, iout) in outputs {
        let n = inner.nodes.iter().find(|n| n.id == *iid).expect("inner node");
        let mut o = n.data.frontend().outputs().iter().find(|o| o.name_str() == *iout).expect("inner output").clone();
        o.name = (*go).to_owned().into();
        o.extra.insert("proxy".into(), json!({"id": iid, "name": iout}));
        outs.push(o);
    }
    fe.outputs = Maybe::Value(outs);
    fe.extra.insert("flow".into(), json!({"data": serde_json::to_value(&inner).unwrap(), "name": "group"}));
    let _ = reg;
    NodeDoc {
        id: id.into(),
        node_type: "genericNode".to_owned().into(),
        position: Maybe::Absent,
        data: NodeData { id: id.to_owned().into(), component: "GroupNode".to_owned().into(), node: Maybe::Value(fe), ..NodeData::default() },
        extra: Map::new(),
    }
}

fn edge_into_group(fb: Fb, s: &str, out: &str, gid: &str, gfield: &str, proxy: Value) -> Fb {
    let mut fb = fb;
    let sh = fb.source_handle(s, out);
    let mut th = TargetHandle::field(gfield, gid, &["Message"], "str");
    th.proxy = Maybe::Value(proxy);
    fb.push_edge(s, gid, sh, th)
}

fn edge_out_of_group(fb: Fb, gid: &str, gout: &str, t: &str, field: &str) -> Fb {
    let mut fb = fb;
    let sh = SourceHandle::new("GroupNode", gid, gout, &["Message"]);
    let f = fb.nd(t).data.frontend().field(field).unwrap().clone();
    let its: Vec<&str> = f.input_types_slice().iter().map(String::as_str).collect();
    let th = TargetHandle::field(field, t, &its, f.type_name());
    fb.push_edge(gid, t, sh, th)
}

fn inner_upper_append(fx: &Fixture) -> FlowData {
    Fb::new(&fx.registry).node("Upper-1", "Upper").node("Append-1", "Append").edge("Upper-1", "out", "Append-1", "input_value").data()
}

#[tokio::test]
async fn one_level_group_is_ungrouped_and_runs() {
    let fx = setup();
    let g = group(&fx.registry, "Group-1", inner_upper_append(&fx), &[("input_value_Upper-1", "Upper-1", "input_value", None)], &[("Append-1_out", "Append-1", "out")]);
    let mut fb = Fb::new(&fx.registry).node("ChatInput-1", "ChatInput").node("ChatOutput-1", "ChatOutput");
    fb.nodes.push(g);
    let fb = edge_into_group(fb, "ChatInput-1", "message", "Group-1", "input_value_Upper-1", json!({"id": "Upper-1", "field": "input_value"}));
    let fb = edge_out_of_group(fb, "Group-1", "Append-1_out", "ChatOutput-1", "input_value");
    let data = fb.data();
    // structural expansion
    let mut d = data.clone();
    assert_eq!(ungroup(&mut d).unwrap(), 1);
    let ids: Vec<&str> = d.nodes.iter().map(|n| n.id.as_str()).collect();
    assert!(ids.contains(&"Upper-1") && ids.contains(&"Append-1") && !ids.contains(&"Group-1"));
    assert_eq!(d.nodes.iter().find(|n| n.id == "Upper-1").unwrap().extra["parent_node_id"], "Group-1");
    let into = d.edges.iter().find(|e| e.source == "ChatInput-1").unwrap();
    assert_eq!(into.target, "Upper-1");
    assert_eq!(into.resolve().unwrap().target.param(), "input_value");
    let out = d.edges.iter().find(|e| e.target == "ChatOutput-1").unwrap();
    assert_eq!(out.source, "Append-1");
    assert_eq!(out.resolve().unwrap().source.name_str(), "out");
    assert_eq!(d.edges.len(), 3);
    // the engine ungroups before building; the group output feeds ChatOutput
    let resp = engine(&fx).run(&data, RunRequest::with_input("abc")).await.unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "ABCx");
    // tweaks addressed to inner node ids still apply
    let mut req = RunRequest::with_input("abc");
    req.tweaks = crate::tweaks::tweaks_from_value(&json!({"ChatInput-1": {"input_value": "zz"}}));
    req.input_value = None;
    let resp = engine(&fx).run(&data, req).await.unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "ZZx");
}

#[tokio::test]
async fn nested_groups_and_proxied_field_values() {
    let fx = setup();
    // inner group: Greeter (greeting proxied with a value) -> Upper
    let inner = Fb::new(&fx.registry).node("Greeter-1", "Greeter").node("Upper-1", "Upper").edge("Greeter-1", "out", "Upper-1", "input_value").data();
    let g1 = group(
        &fx.registry,
        "Group-in",
        inner,
        &[("input_value_Greeter-1", "Greeter-1", "input_value", None), ("greeting_Greeter-1", "Greeter-1", "greeting", Some(json!("Hey")))],
        &[("Upper-1_out", "Upper-1", "out")],
    );
    // outer group holds the inner group and an Append after it
    let mut ofb = Fb::new(&fx.registry).node("Append-1", "Append");
    ofb.nodes.push(g1);
    let ofb = edge_out_of_group(ofb, "Group-in", "Upper-1_out", "Append-1", "input_value");
    let outer_inner = ofb.data();
    let mut g2 = group(&fx.registry, "Group-out", outer_inner.clone(), &[], &[("Append-1_out", "Append-1", "out")]);
    // the outer group's input field proxies the inner group's field
    let gin = outer_inner.nodes.iter().find(|n| n.id == "Group-in").unwrap();
    let mut f = gin.data.frontend().field("input_value_Greeter-1").unwrap().clone();
    f.proxy = Maybe::Value(json!({"id": "Group-in", "field": "input_value_Greeter-1"}));
    g2.data.frontend_mut().template_mut().insert("in".into(), TemplateEntry::Field(Box::new(f)));
    let mut fb = Fb::new(&fx.registry).node("ChatInput-1", "ChatInput").node("ChatOutput-1", "ChatOutput");
    fb.nodes.push(g2);
    let fb = edge_into_group(fb, "ChatInput-1", "message", "Group-out", "in", json!({"id": "Group-in", "field": "input_value_Greeter-1"}));
    let fb = edge_out_of_group(fb, "Group-out", "Append-1_out", "ChatOutput-1", "input_value");
    let data = fb.data();
    let mut d = data.clone();
    assert_eq!(ungroup(&mut d).unwrap(), 2);
    assert!(d.nodes.iter().all(|n| !crate::graph::is_group_node(n)));
    assert_eq!(d.nodes.iter().find(|n| n.id == "Greeter-1").unwrap().data.frontend().field("greeting").unwrap().value, Maybe::Value(json!("Hey")));
    let resp = engine(&fx).run(&data, RunRequest::with_input("bob")).await.unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "HEY, BOBx");
}

#[test]
fn group_edge_with_a_missing_proxy_is_an_error() {
    let fx = setup();
    let g = group(&fx.registry, "Group-1", inner_upper_append(&fx), &[], &[("Append-1_out", "Append-1", "out")]);
    let mut fb = Fb::new(&fx.registry).node("ChatInput-1", "ChatInput");
    fb.nodes.push(g);
    let fb = edge_into_group(fb, "ChatInput-1", "message", "Group-1", "x", json!({"id": "Ghost-1", "field": "input_value"}));
    let mut d = fb.data();
    assert!(matches!(ungroup(&mut d), Err(FlowError::Graph(_))));
}

#[test]
fn reconciliation_adds_keeps_and_reports() {
    let fx = setup();
    let mut data = Fb::new(&fx.registry).node("Greeter-1", "Greeter").val("Greeter-1", "greeting", json!("Yo")).data();
    let node = &mut data.nodes[0];
    let fe = node.data.frontend_mut();
    // drop a registry field, add an unknown one, change registry metadata, corrupt the outputs
    fe.template_mut().shift_remove("shout");
    let mut unknown = InputSpec::str("legacy_field", "Legacy").to_template_field();
    unknown.value = Maybe::Value(json!("kept"));
    fe.template_mut().insert("legacy_field".into(), TemplateEntry::Field(Box::new(unknown)));
    fe.field_mut("greeting").unwrap().advanced = true.into();
    fe.field_mut("greeting").unwrap().load_from_db = Maybe::Value(true);
    node.data.selected_output = "gone".to_owned().into();
    let tpl = fx.registry.template("Greeter").unwrap().clone();
    let notes = reconcile_node(&mut data.nodes[0], &tpl);
    let kinds: Vec<(&str, Option<&str>)> = notes.iter().map(|n| (n.kind.as_str(), n.field.as_deref())).collect();
    assert!(kinds.contains(&(NOTE_ADDED_FIELD, Some("shout"))));
    assert!(kinds.contains(&(NOTE_UNKNOWN_FIELD, Some("legacy_field"))));
    assert!(kinds.contains(&(NOTE_SELECTED_OUTPUT, Some("gone"))));
    let fe = data.nodes[0].data.frontend();
    // stored value + load_from_db win, metadata from the registry
    let g = fe.field("greeting").unwrap();
    assert_eq!(g.value, Maybe::Value(json!("Yo")));
    assert!(g.is_load_from_db());
    assert!(!g.advanced.is_true());
    assert!(fe.field("shout").is_some());
    assert_eq!(fe.field("legacy_field").unwrap().value, Maybe::Value(json!("kept")));
    assert_eq!(fe.field_order.as_slice().last().map(String::as_str), Some("legacy_field"));
    assert_eq!(data.nodes[0].data.selected_output.as_str(), Some("out"));
    // nothing to report on a fresh node; the whole-flow helper visits registered nodes
    let mut fresh = Fb::new(&fx.registry).node("Echo-1", "Echo").data();
    assert!(reconcile_flow(&mut fresh, &fx.registry).is_empty());
}

#[test]
fn reconciliation_keeps_dynamic_outputs() {
    struct Dyn;
    #[async_trait]
    impl Component for Dyn {
        fn template(&self) -> ComponentTemplate {
            ComponentTemplate::new("Dyn", "Dyn", "test").with_dynamic_outputs().input(InputSpec::str("routes", "Routes")).output(OutputDef::new("branch_a", "A", &["Message"]))
        }
        async fn run_output(&self, _o: &str, _c: &ComponentContext) -> Result<FlowValue, ComponentError> {
            Ok(FlowValue::Null)
        }
    }
    let tpl = Dyn.template();
    let mut fe = tpl.to_frontend_node();
    fe.outputs = Maybe::Value(vec![OutputDef::new("branch_x", "X", &["Message"]).to_output_spec(), OutputDef::new("branch_y", "Y", &["Message"]).to_output_spec()]);
    let mut node = NodeDoc { id: "Dyn-1".into(), node_type: Maybe::Absent, position: Maybe::Absent, data: NodeData { component: "Dyn".to_owned().into(), node: Maybe::Value(fe), ..NodeData::default() }, extra: Map::new() };
    reconcile_node(&mut node, &tpl);
    let names: Vec<&str> = node.data.frontend().outputs().iter().map(|o| o.name_str()).collect();
    assert_eq!(names, ["branch_x", "branch_y"]);
}

/// A component whose outputs follow the `choices` field and that hides `extra` unless `show_extra`.
struct Refreshing;
#[async_trait]
impl Component for Refreshing {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("Refreshing", "Refreshing", "test")
            .with_dynamic_outputs()
            .input(InputSpec::str("choices", "Choices").value(json!("a")).real_time_refresh().tool_mode())
            .input(InputSpec::bool("show_extra", "Show extra").real_time_refresh())
            .input(InputSpec::str("extra", "Extra"))
            .output(OutputDef::new("branch_a", "a", &["Message"]))
    }
    async fn run_output(&self, o: &str, _c: &ComponentContext) -> Result<FlowValue, ComponentError> {
        Ok(msg(o))
    }
    fn update_build_config(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        if field == "show_extra" {
            node.field_mut("extra").ok_or_else(|| ComponentError::build("no extra"))?.show = value.as_bool().unwrap_or(false).into();
        }
        Ok(())
    }
    fn update_outputs(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        if field == "choices" {
            let outs = value.as_str().unwrap_or("").split(',').map(|c| OutputDef::new(&format!("branch_{c}"), c, &["Message"]).to_output_spec()).collect();
            node.outputs = Maybe::Value(outs);
        }
        Ok(())
    }
}

#[test]
fn refresh_node_runs_build_config_outputs_and_tool_mode() {
    let mut r = ComponentRegistry::new();
    r.register(Refreshing);
    let node = r.frontend_node("Refreshing").unwrap();
    let n = r.refresh_node("Refreshing", node, "show_extra", &json!(false), None).unwrap();
    assert!(!n.field("extra").unwrap().show.is_true());
    assert_eq!(n.field("show_extra").unwrap().value, Maybe::Value(json!(false)));
    let n = r.refresh_node("Refreshing", n, "choices", &json!("x,y"), None).unwrap();
    let names: Vec<&str> = n.outputs().iter().map(|o| o.name_str()).collect();
    assert_eq!(names, ["branch_x", "branch_y"]);
    assert_eq!(n.field("choices").unwrap().value, Maybe::Value(json!("x,y")));
    // tool mode on: the synthetic toolset output replaces the outputs; off restores the registry outputs
    let n = r.refresh_node("Refreshing", n, "", &Value::Null, Some(true)).unwrap();
    assert_eq!(n.outputs()[0].name_str(), crate::registry::TOOL_OUTPUT_NAME);
    assert!(n.field(TOOLS_METADATA_FIELD).is_some());
    let n = r.refresh_node("Refreshing", n, "", &Value::Null, Some(false)).unwrap();
    assert_eq!(n.outputs()[0].name_str(), "branch_a");
    assert!(r.refresh_node("Nope", n, "x", &Value::Null, None).is_err());
}

#[tokio::test]
async fn refresh_node_async_defaults_to_the_sync_hooks() {
    let mut r = ComponentRegistry::new();
    r.register(Refreshing);
    let node = r.frontend_node("Refreshing").unwrap();
    let n = r.refresh_node_async("Refreshing", node, "show_extra", &json!(false), None).await.unwrap();
    assert!(!n.field("extra").unwrap().show.is_true());
    let n = r.refresh_node_async("Refreshing", n, "choices", &json!("p,q"), Some(false)).await.unwrap();
    let names: Vec<&str> = n.outputs().iter().map(|o| o.name_str()).collect();
    assert_eq!(names, ["branch_p", "branch_q"]);
    assert!(r.refresh_node_async("Nope", n, "x", &Value::Null, None).await.is_err());
}

#[tokio::test]
async fn end_vertex_output_meta_drives_terminal_output_events() {
    let fx = setup();
    let data = Fb::new(&fx.registry).node("ChatInput-1", "ChatInput").node("ChatOutput-1", "ChatOutput").edge("ChatInput-1", "message", "ChatOutput-1", "input_value").data();
    let sink = Arc::new(VecSink::new());
    engine(&fx).run(&data, RunRequest { events: sink.clone(), ..RunRequest::with_input("hello") }).await.unwrap();
    let outputs: Vec<BuildEvent> = sink.events().iter().filter_map(crate::events::terminal_output).collect();
    assert_eq!(outputs.len(), 1);
    let BuildEvent::Output(v) = &outputs[0] else { panic!() };
    assert_eq!(v["component_id"], "ChatOutput-1");
    assert_eq!(v["type"], "message");
    assert_eq!(v["status"], "completed");
    assert_eq!(v["display_name"], "Chat Output");
    assert_eq!(v["content"], "hello");
}

#[tokio::test]
async fn run_context_reaches_components() {
    struct Ctx;
    #[async_trait]
    impl Component for Ctx {
        fn template(&self) -> ComponentTemplate {
            ComponentTemplate::new("Ctx", "Ctx", "test").output(OutputDef::new("out", "Out", &["Message"]))
        }
        async fn run_output(&self, _o: &str, c: &ComponentContext) -> Result<FlowValue, ComponentError> {
            Ok(msg(format!("{}|{}|{}|{}|{}|{}", c.user_id().unwrap_or("-"), c.flow_id(), c.session_id(), c.run_id(), c.files().join(","), c.model_override().unwrap_or("-"))))
        }
    }
    let mut r = ComponentRegistry::new();
    r.register(Ctx);
    let reg = Arc::new(r);
    let data = Fb::new(&reg).node("Ctx-1", "Ctx").data();
    let req = RunRequest {
        flow_id: Some("f".into()),
        session_id: Some("s".into()),
        user_id: Some("u".into()),
        run_id: Some("r".into()),
        files: vec!["a.png".into(), "b.txt".into()],
        model_override: Some("fake".into()),
        output_type: "debug".into(),
        ..RunRequest::default()
    };
    let resp = FlowEngine::new(reg).run(&data, req).await.unwrap();
    assert_eq!(resp.outputs[0].outputs[0].results["out"]["text"], "u|f|s|r|a.png,b.txt|fake");
}

/// Resolves `MultiOut` nodes for a registry that does not have them; the component computes both outputs
/// in one step and memoises the second (the out-of-process worker pattern).
struct OneShotFallback(Arc<AtomicUsize>);

struct OneShot(Arc<AtomicUsize>);

#[async_trait]
impl Component for OneShot {
    fn template(&self) -> ComponentTemplate {
        multi_out().tpl
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        if let Some(v) = ctx.memo_take(output) {
            return Ok(v);
        }
        self.0.fetch_add(1, Ordering::SeqCst);
        let (first, second) = (msg(ctx.text("a")?), msg(ctx.int_or("b", 0)?.to_string()));
        if output == "first" {
            ctx.memo_put("second", second);
            Ok(first)
        } else {
            ctx.memo_put("first", first);
            Ok(second)
        }
    }
}

impl crate::registry::ComponentFallback for OneShotFallback {
    fn resolve(&self, _node_id: &str, data: &NodeData) -> Option<(String, Arc<dyn Component>)> {
        (data.component.as_str() == Some("MultiOut")).then(|| ("MultiOut".to_owned(), Arc::new(OneShot(self.0.clone())) as Arc<dyn Component>))
    }
}

#[tokio::test]
async fn fallback_resolves_unregistered_nodes_and_memo_spans_one_build() {
    let fx = setup();
    let data = Fb::new(&fx.registry)
        .node("MultiOut-1", "MultiOut")
        .node("Concat-1", "Concat")
        .node("ChatOutput-1", "Echo")
        .edge("MultiOut-1", "first", "Concat-1", "parts")
        .edge("MultiOut-1", "second", "Concat-1", "parts")
        .edge("Concat-1", "out", "ChatOutput-1", "input_value")
        .data();
    let mut reg = ComponentRegistry::with_default_aliases();
    reg.register(concat()).register(echo());
    // without a fallback the node is a placeholder
    let mut plain = ComponentRegistry::with_default_aliases();
    plain.register(concat()).register(echo());
    assert!(FlowEngine::new(Arc::new(plain)).run(&data, RunRequest::default()).await.is_err());
    let calls = Arc::new(AtomicUsize::new(0));
    reg.set_fallback(Arc::new(OneShotFallback(calls.clone())));
    assert!(reg.has_fallback());
    let reg = Arc::new(reg);
    let resp = FlowEngine::new(reg.clone()).run(&data, RunRequest::default()).await.unwrap();
    assert_eq!(text_of(&resp, "ChatOutput-1"), "A|2");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "both outputs come from one computation");
    FlowEngine::new(reg).run(&data, RunRequest::default()).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2, "the memo does not outlive the build");
}

#[test]
fn memo_entries_are_tied_to_the_inputs_they_were_computed_from() {
    let mut inputs = indexmap::IndexMap::new();
    inputs.insert("a".to_owned(), FlowValue::Text("1".into()));
    let base = ComponentContext::standalone("X-1", inputs.clone());
    base.memo_put("out", FlowValue::Text("cached".into()));
    // same build effects, other inputs (a tool call with its own arguments): no hit
    let mut other = base.clone();
    other.inputs = Arc::new(inputs);
    assert!(other.memo_take("out").is_none());
    assert_eq!(base.memo_take("out").unwrap().to_text().unwrap(), "cached");
    assert!(base.memo_take("out").is_none(), "taking consumes the entry");
}
