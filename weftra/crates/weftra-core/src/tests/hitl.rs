//! Human-in-the-loop pause / resume and state-vertex (Notify / Listen) engine tests (spec 10, 3.3 / 3.4).

use super::*;
use crate::hitl::{Checkpoint, PauseOption, PauseRequest, ResumeOutput, RunOutcome, KIND_NODE_INPUT};

/// A gate: pauses on first execution; on resume routes `approve` / `reject` (stops the other branch).
struct Gate;
#[async_trait]
impl Component for Gate {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("Gate", "Gate", "test")
            .input(InputSpec::message_text("input_value", "Input"))
            .output(OutputDef::new("branch_approve", "Approve", &["Message"]).group_outputs())
            .output(OutputDef::new("branch_reject", "Reject", &["Message"]).group_outputs())
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let text = ctx.text("input_value")?;
        let Some(d) = ctx.decision() else {
            let req = PauseRequest::new(ctx.request_id(), KIND_NODE_INPUT, text, vec![PauseOption::new("approve", "Approve"), PauseOption::new("reject", "Reject")]);
            return Err(match ctx.pause(req) {
                Err(e) => e,
                Ok(never) => match never {},
            });
        };
        let chosen = d["action_id"].as_str().unwrap_or("").to_owned();
        for a in ["approve", "reject"] {
            if a != chosen {
                ctx.stop(&format!("branch_{a}"));
            }
        }
        Ok(msg(if output == format!("branch_{chosen}") { text } else { String::new() }))
    }
}

/// Always pauses (a new request each run).
struct AlwaysPause;
#[async_trait]
impl Component for AlwaysPause {
    fn template(&self) -> ComponentTemplate {
        simple("AlwaysPause")
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        match ctx.pause(PauseRequest::new(ctx.request_id(), KIND_NODE_INPUT, "again", vec![PauseOption::new("ok", "OK")])) {
            Err(e) => Err(e),
        }
    }
}

/// Counts its runs in the shared context (to prove restored vertices are not rebuilt).
struct Tick;
#[async_trait]
impl Component for Tick {
    fn template(&self) -> ComponentTemplate {
        simple("Tick")
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let n = ctx.ctx_incr("tick_runs");
        Ok(msg(format!("{}#{n}", ctx.text("input_value")?)))
    }
}

struct NotifyC;
#[async_trait]
impl Component for NotifyC {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("Notify", "Notify", "flow_controls")
            .input(InputSpec::str("context_key", "Context Key"))
            .input(InputSpec::message_text("input_value", "Input"))
            .input(InputSpec::bool("append", "Append"))
            .output(OutputDef::new("result", "JSON", &["Data"]).no_cache())
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = ctx.text("context_key")?;
        let v = json!(ctx.text("input_value")?);
        if ctx.bool_or("append", false)? {
            let mut cur = match ctx.ctx_get(&key) {
                Some(Value::Array(a)) => a,
                Some(o) => vec![o],
                None => vec![],
            };
            cur.push(v.clone());
            ctx.ctx_set(&key, Value::Array(cur));
        } else {
            ctx.ctx_set(&key, v.clone());
        }
        ctx.activate_state(&key);
        Ok(FlowValue::Json(v))
    }
}

struct ListenC;
#[async_trait]
impl Component for ListenC {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("Listen", "Listen", "flow_controls").input(InputSpec::str("context_key", "Context Key")).output(OutputDef::new("data", "JSON", &["Message"]).no_cache())
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let v = ctx.ctx_get(&ctx.text("context_key")?).unwrap_or(json!(""));
        Ok(msg(match v {
            Value::String(s) => s,
            other => other.to_string(),
        }))
    }
}

fn hitl_registry() -> Arc<ComponentRegistry> {
    let mut r = ComponentRegistry::with_default_aliases();
    for c in langflow_named() {
        r.register(c);
    }
    r.register(Gate).register(AlwaysPause).register(Tick).register(upper()).register(append()).register(LoopC).register(make_list()).register(echo());
    r.register(NotifyC).register(ListenC);
    Arc::new(r)
}

/// ChatInput -> Tick -> Gate -(approve)-> Upper -> ChatOutput(A); Gate -(reject)-> Append -> ChatOutput(R)
fn gate_flow(reg: &Arc<ComponentRegistry>) -> FlowData {
    Fb::new(reg)
        .node("ChatInput-1", "ChatInput")
        .node("Tick-1", "Tick")
        .node("Gate-1", "Gate")
        .node("Upper-1", "Upper")
        .node("Append-1", "Append")
        .node("ChatOutput-A", "ChatOutput")
        .node("ChatOutput-R", "ChatOutput")
        .edge("ChatInput-1", "message", "Tick-1", "input_value")
        .edge("Tick-1", "out", "Gate-1", "input_value")
        .edge("Gate-1", "branch_approve", "Upper-1", "input_value")
        .edge("Gate-1", "branch_reject", "Append-1", "input_value")
        .edge("Upper-1", "out", "ChatOutput-A", "input_value")
        .edge("Append-1", "out", "ChatOutput-R", "input_value")
        .data()
}

fn completed_run(o: RunOutcome<ResumeOutput>) -> RunResponse {
    match o {
        RunOutcome::Completed(ResumeOutput::Run(r)) => r,
        other => panic!("expected a completed run, got {other:?}"),
    }
}

#[tokio::test]
async fn pause_checkpoint_serialize_resume_routes_the_chosen_branch() {
    let reg = hitl_registry();
    let data = gate_flow(&reg);
    let sink = Arc::new(VecSink::new());
    let engine = FlowEngine::new(reg.clone());
    let req = RunRequest { run_id: Some("job-1".into()), events: sink.clone(), ..RunRequest::with_input("hi") };
    let RunOutcome::Paused { checkpoint, request } = engine.run_resumable(&data, req).await.unwrap() else { panic!("expected a pause") };
    assert_eq!(request.request_id, "Gate-1:job-1");
    assert_eq!(request.prompt, "hi#1");
    assert_eq!(request.allowed_decisions, vec!["approve", "reject"]);
    let names = sink.names();
    assert_eq!(names.first(), Some(&"vertices_sorted"));
    assert_eq!(names.last(), Some(&"human_input_required"));
    assert!(!names.contains(&"end"));
    assert_eq!(checkpoint.paused_vertex(), "Gate-1");
    assert_eq!(checkpoint.pause_count(), 1);
    assert!(checkpoint.completed_vertices().contains(&"Tick-1"));
    // the plain entry point maps the pause to an error
    let err = engine.run(&data, RunRequest::with_input("hi")).await.unwrap_err();
    assert!(matches!(err, FlowError::Paused(_)));

    // persist, reload into a fresh engine, resume with a decision
    let stored = checkpoint.to_json();
    assert_eq!(stored["v"], 1);
    let cp = Checkpoint::from_json(&stored).unwrap();
    let engine2 = FlowEngine::new(reg.clone());
    let sink2 = Arc::new(VecSink::new());
    let decisions: HashMap<String, Value> = [("Gate-1:job-1".to_owned(), json!({"action_id": "reject"}))].into();
    let out = engine2.resume(&data, cp.clone(), decisions.clone(), RunRequest { events: sink2.clone(), ..RunRequest::default() }).await.unwrap();
    let resp = completed_run(out);
    let ids: Vec<&str> = resp.outputs[0].outputs.iter().map(|r| r.component_id.as_str()).collect();
    assert_eq!(ids, vec!["ChatOutput-R"]);
    assert_eq!(text_of(&resp, "ChatOutput-R"), "hi#1x");
    // Tick was restored, not rebuilt: no events for it, the counter kept its value
    let evs = sink2.events();
    assert!(!evs.iter().any(|e| matches!(e, BuildEvent::BuildStart { id: Some(id) } if id == "Tick-1")));
    assert_eq!(sink2.names().last(), Some(&"end"));
    // determinism: the same checkpoint and decision give the same outputs
    let again = completed_run(FlowEngine::new(reg.clone()).resume(&data, cp.clone(), decisions, RunRequest::default()).await.unwrap());
    assert_eq!(text_of(&again, "ChatOutput-R"), "hi#1x");
    // the other branch
    let approve: HashMap<String, Value> = [("Gate-1:job-1".to_owned(), json!({"action_id": "approve"}))].into();
    let resp = completed_run(FlowEngine::new(reg).resume(&data, cp, approve, RunRequest::default()).await.unwrap());
    assert_eq!(text_of(&resp, "ChatOutput-A"), "HI#1");
}

#[tokio::test]
async fn build_mode_pauses_and_resumes_as_a_build() {
    let reg = hitl_registry();
    let data = gate_flow(&reg);
    let engine = FlowEngine::new(reg.clone());
    let RunOutcome::Paused { checkpoint, request } = engine.build_resumable(&data, RunRequest { run_id: Some("b1".into()), ..RunRequest::with_input("x") }).await.unwrap() else { panic!() };
    assert_eq!(checkpoint.mode(), crate::hitl::CheckpointMode::Build);
    let d: HashMap<String, Value> = [(request.request_id.clone(), json!({"action_id": "approve"}))].into();
    match engine.resume(&data, *checkpoint, d, RunRequest::default()).await.unwrap() {
        RunOutcome::Completed(ResumeOutput::Build(s)) => {
            assert!(s.failed.is_empty());
            assert_eq!(built_text(&s, "ChatOutput-A"), "X#1");
            assert!(s.vertex_results.get("ChatOutput-R").is_none_or(|r| r.inactive));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn pause_count_is_capped() {
    let reg = hitl_registry();
    let data = Fb::new(&reg).node("AlwaysPause-1", "AlwaysPause").data();
    let engine = FlowEngine::new(reg);
    let req = || RunRequest { output_type: "debug".into(), ..RunRequest::default() };
    let RunOutcome::Paused { mut checkpoint, .. } = engine.run_resumable(&data, req()).await.unwrap() else { panic!() };
    for i in 2..=crate::hitl::MAX_PAUSES {
        let d: HashMap<String, Value> = HashMap::new();
        match engine.resume(&data, *checkpoint, d, req()).await.unwrap() {
            RunOutcome::Paused { checkpoint: c, .. } => {
                assert_eq!(c.pause_count(), i);
                checkpoint = c;
            }
            other => panic!("{other:?}"),
        }
    }
    let err = engine.resume(&data, *checkpoint, HashMap::new(), req()).await.unwrap_err();
    assert!(matches!(err, FlowError::Unsupported(ref m) if m.contains("pauses")), "{err}");
}

#[tokio::test]
async fn pause_inside_a_loop_body_is_rejected() {
    let reg = hitl_registry();
    let data = Fb::new(&reg)
        .node("MakeList-1", "MakeList")
        .node("Loop-1", "Loop")
        .node("AlwaysPause-1", "AlwaysPause")
        .node("ChatOutput-1", "ChatOutput")
        .edge("MakeList-1", "out", "Loop-1", "data")
        .edge("Loop-1", "item", "AlwaysPause-1", "input_value")
        .loop_edge("AlwaysPause-1", "out", "Loop-1", "item")
        .edge("Loop-1", "done", "ChatOutput-1", "input_value")
        .data();
    let err = FlowEngine::new(reg).run(&data, RunRequest { input_type: "any".into(), output_type: "debug".into(), ..RunRequest::default() }).await.unwrap_err();
    assert!(matches!(err, FlowError::Unsupported(ref m) if m.contains("human input inside a loop body")), "{err}");
}

/// Listen(topic) -> ChatOutput; Echo("news") -> Notify(topic). Both roots are in the first layer.
fn state_flow(reg: &Arc<ComponentRegistry>, append: bool) -> FlowData {
    Fb::new(reg)
        .node("Listen-1", "Listen")
        .node("ChatOutput-1", "ChatOutput")
        .node("Echo-1", "Echo")
        .node("Notify-1", "Notify")
        .val("Listen-1", "context_key", json!("topic"))
        .val("Notify-1", "context_key", json!("topic"))
        .val("Notify-1", "append", json!(append))
        .val("Echo-1", "input_value", json!("news"))
        .edge("Listen-1", "data", "ChatOutput-1", "input_value")
        .edge("Echo-1", "out", "Notify-1", "input_value")
        .data()
}

#[tokio::test]
async fn notify_after_listen_reruns_listen_and_its_successor() {
    let reg = hitl_registry();
    let data = state_flow(&reg, false);
    let sink = Arc::new(VecSink::new());
    let s = FlowEngine::new(reg).build(&data, RunRequest { events: sink.clone(), ..RunRequest::default() }).await.unwrap();
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    // ChatOutput finally shows the notified value
    assert_eq!(built_text(&s, "ChatOutput-1"), "news");
    let listen_runs = sink.events().iter().filter(|e| matches!(e, BuildEvent::EndVertex { build_data, .. } if build_data.id == "Listen-1")).count();
    assert_eq!(listen_runs, 2, "Listen runs before and after Notify");
    let out_runs = sink.events().iter().filter(|e| matches!(e, BuildEvent::EndVertex { build_data, .. } if build_data.id == "ChatOutput-1")).count();
    assert_eq!(out_runs, 2);
}

#[tokio::test]
async fn notify_append_mode_and_unrelated_keys() {
    let reg = hitl_registry();
    let data = state_flow(&reg, true);
    let s = FlowEngine::new(reg.clone()).build(&data, RunRequest::default()).await.unwrap();
    assert_eq!(built_text(&s, "ChatOutput-1"), "[\"news\"]");
    // a Listen on another key is untouched
    let mut data = state_flow(&reg, false);
    data.nodes.iter_mut().find(|n| n.id == "Listen-1").unwrap().data.frontend_mut().field_mut("context_key").unwrap().value = Maybe::Value(json!("other"));
    let sink = Arc::new(VecSink::new());
    let s = FlowEngine::new(reg).build(&data, RunRequest { events: sink.clone(), ..RunRequest::default() }).await.unwrap();
    assert_eq!(built_text(&s, "ChatOutput-1"), "");
    let listen_runs = sink.events().iter().filter(|e| matches!(e, BuildEvent::EndVertex { build_data, .. } if build_data.id == "Listen-1")).count();
    assert_eq!(listen_runs, 1);
}

#[test]
fn state_vertices_disable_output_caching_and_frozen() {
    let reg = hitl_registry();
    let mut data = state_flow(&reg, false);
    data.nodes.iter_mut().find(|n| n.id == "Echo-1").unwrap().data.frontend_mut().frozen = true.into();
    let g = Graph::from_flow(&data, &reg, &BuildOptions::default()).unwrap();
    assert!(g.vertices.iter().all(|v| !v.frozen && v.outputs.iter().all(|o| !o.cache)));
    // without state vertices caching stays on
    let plain = gate_flow(&reg);
    let g = Graph::from_flow(&plain, &reg, &BuildOptions::default()).unwrap();
    assert!(g.vertex("Tick-1").unwrap().outputs.iter().all(|o| o.cache));
}
