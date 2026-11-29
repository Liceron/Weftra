//! Prepared-state cache: per-run tweaks and inputs, invalidation on flow changes, isolation of
//! concurrent runs and the cache key.

use super::*;
use crate::prepared::PreparedCache;
use crate::reconcile::NOTE_UNKNOWN_FIELD;
use crate::tweaks::{TweakReport, Tweaks};

/// `ChatInput-1 (Echo) -> Append-1 -> ChatOutput-1 (Upper)`.
fn chain(fx: &Fixture, literal: &str) -> FlowData {
    Fb::new(&fx.registry)
        .node("ChatInput-1", "Echo")
        .node("Append-1", "Append")
        .node("ChatOutput-1", "Upper")
        .val("ChatInput-1", "input_value", json!(literal))
        .edge("ChatInput-1", "out", "Append-1", "input_value")
        .edge("Append-1", "out", "ChatOutput-1", "input_value")
        .data()
}

fn any_out() -> RunRequest {
    RunRequest { output_type: "any".into(), ..RunRequest::default() }
}

fn input_field(data: &FlowData) -> Value {
    data.nodes[0].data.frontend().field("input_value").unwrap().value.get().cloned().unwrap()
}

#[tokio::test]
async fn tweaks_apply_per_run_and_never_reach_the_cached_state() {
    let fx = setup();
    let data = chain(&fx, "orig");
    let before = data.clone();
    let e = engine(&fx);
    let tw = |v: Value| RunRequest { tweaks: tweaks_from_value(&json!({"ChatInput-1": {"input_value": v}})), ..any_out() };

    assert_eq!(text_of(&e.run(&data, any_out()).await.unwrap(), "ChatOutput-1"), "ORIGX");
    assert_eq!(text_of(&e.run(&data, tw(json!("one"))).await.unwrap(), "ChatOutput-1"), "ONEX");
    // an attribute patch replaces the whole field on the run's copy only
    assert_eq!(text_of(&e.run(&data, tw(json!({"value": "two", "advanced": true}))).await.unwrap(), "ChatOutput-1"), "TWOX");
    // by display name, then no tweaks again: the cached graph still has the stored value
    let by_name = RunRequest { tweaks: tweaks_from_value(&json!({"Append": {"input_value": "ignored, fed by an edge"}})), ..any_out() };
    assert_eq!(text_of(&e.run(&data, by_name).await.unwrap(), "ChatOutput-1"), "ORIGX");
    assert_eq!(text_of(&e.run(&data, any_out()).await.unwrap(), "ChatOutput-1"), "ORIGX");

    assert_eq!(e.prepared.len(), 1, "one flow, one entry");
    assert_eq!((e.prepared.misses(), e.prepared.hits()), (1, 4));
    assert_eq!(data, before, "the caller's flow data is never modified");

    // the tweak report is per run as well
    let (_, r) = e.build_graph(&data, &tweaks_from_value(&json!({"ChatInput-1": {"input_value": "x", "nope": 1}, "Ghost": {"a": 1}}))).unwrap();
    assert_eq!(r.applied, vec![("ChatInput-1".to_owned(), "input_value".to_owned())]);
    assert_eq!(r.ignored.len(), 2);
    let (g, r) = e.build_graph(&data, &Tweaks::new()).unwrap();
    assert_eq!(r, TweakReport::default());
    assert_eq!(g.vertices[0].node.frontend().field("input_value").unwrap().value, Maybe::Value(json!("orig")));
}

#[tokio::test]
async fn per_run_inputs_and_sessions_do_not_leak_between_runs() {
    let fx = setup();
    let data = chain(&fx, "stored");
    let e = engine(&fx);
    let with_input = RunRequest { input_value: Some("typed".into()), session_id: Some("s-1".into()), ..any_out() };
    let r = e.run(&data, with_input).await.unwrap();
    assert_eq!(text_of(&r, "ChatOutput-1"), "TYPEDX");
    assert_eq!(r.session_id, "s-1");
    let r = e.run(&data, any_out()).await.unwrap();
    assert_eq!(text_of(&r, "ChatOutput-1"), "STOREDX", "the previous run's input must not stick");
    assert_ne!(r.session_id, "s-1");
    assert_eq!(e.prepared.hits(), 1);
}

#[tokio::test]
async fn a_changed_flow_misses_the_cache_and_runs_its_new_content() {
    let fx = setup();
    let mut data = chain(&fx, "first");
    let e = engine(&fx);
    assert_eq!(text_of(&e.run(&data, any_out()).await.unwrap(), "ChatOutput-1"), "FIRSTX");

    // mutated in place (same allocation, same ids): the new value must show
    data.nodes[0].data.frontend_mut().field_mut("input_value").unwrap().value = Maybe::Value(json!("second"));
    assert_eq!(text_of(&e.run(&data, any_out()).await.unwrap(), "ChatOutput-1"), "SECONDX");
    assert_eq!(e.prepared.misses(), 2);

    // a structural change: the Append step is cut out
    data.nodes.retain(|n| n.id != "Append-1");
    data.edges.clear();
    let data = {
        let mut fb = Fb::new(&fx.registry);
        fb.nodes = data.nodes;
        fb.edge("ChatInput-1", "out", "ChatOutput-1", "input_value").data()
    };
    assert_eq!(text_of(&e.run(&data, any_out()).await.unwrap(), "ChatOutput-1"), "SECOND");
    assert_eq!(e.prepared.misses(), 3);

    // changing back to an earlier content hits that entry again
    let first = chain(&fx, "first");
    assert_eq!(text_of(&e.run(&first, any_out()).await.unwrap(), "ChatOutput-1"), "FIRSTX");
    assert_eq!((e.prepared.misses(), e.prepared.hits()), (3, 1));
    assert_eq!(input_field(&first), json!("first"));
}

#[tokio::test]
async fn reconcile_warnings_are_emitted_on_every_run() {
    let fx = setup();
    let mut data = chain(&fx, "w");
    let extra = InputSpec::str("legacy_field", "Legacy").to_template_field();
    data.nodes[1].data.frontend_mut().template_mut().insert("legacy_field".into(), TemplateEntry::Field(Box::new(extra)));
    let e = engine(&fx);
    for _ in 0..2 {
        let sink = Arc::new(VecSink::default());
        let s = e.build(&data, RunRequest { events: sink.clone(), ..RunRequest::default() }).await.unwrap();
        assert!(s.report.reconciled.iter().any(|n| n.kind == NOTE_UNKNOWN_FIELD && n.node_id == "Append-1"));
        let warned = sink.events().iter().any(|ev| matches!(ev, BuildEvent::Warning { message } if message.contains("legacy_field")));
        assert!(warned, "the reconcile warning must be sent on a cache hit too");
    }
    // with tweaks the notes are carried over to the run's own graph
    let (g, _) = e.build_graph(&data, &tweaks_from_value(&json!({"ChatInput-1": {"input_value": "t"}}))).unwrap();
    assert!(g.report.reconciled.iter().any(|n| n.kind == NOTE_UNKNOWN_FIELD));
    assert_eq!(e.prepared.misses(), 1);
}

#[tokio::test]
async fn engines_share_entries_only_with_the_same_registry_and_settings() {
    let fx = setup();
    let data = chain(&fx, "s");
    let shared = Arc::new(PreparedCache::default());
    let a = engine(&fx).with_prepared_cache(shared.clone());
    let b = engine(&fx).with_prepared_cache(shared.clone());
    let mut no_reconcile = engine(&fx).with_prepared_cache(shared.clone());
    no_reconcile.reconcile = false;
    let mut lenient = engine(&fx).with_prepared_cache(shared.clone());
    lenient.strict_edges = false;
    let other_registry = FlowEngine::new(setup().registry).with_prepared_cache(shared.clone());

    for e in [&a, &b, &no_reconcile, &lenient, &other_registry] {
        assert_eq!(text_of(&e.run(&data, any_out()).await.unwrap(), "ChatOutput-1"), "SX");
    }
    // a and b share one entry; each other engine has its own
    assert_eq!((shared.misses(), shared.hits(), shared.len()), (4, 1, 4));
}

#[tokio::test]
async fn the_cache_is_bounded_and_can_be_disabled() {
    let fx = setup();
    let e = engine(&fx).with_prepared_cache(Arc::new(PreparedCache::new(2)));
    let flows: Vec<FlowData> = ["a", "b", "c"].iter().map(|v| chain(&fx, v)).collect();
    for f in &flows {
        e.run(f, any_out()).await.unwrap();
    }
    assert_eq!(e.prepared.len(), 2);
    // "a" was evicted (least recently used); "c" is still there
    e.run(&flows[2], any_out()).await.unwrap();
    assert_eq!(e.prepared.hits(), 1);
    assert_eq!(text_of(&e.run(&flows[0], any_out()).await.unwrap(), "ChatOutput-1"), "AX");
    assert_eq!(e.prepared.misses(), 4);

    let off = engine(&fx).with_prepared_cache(Arc::new(PreparedCache::new(0)));
    for _ in 0..2 {
        assert_eq!(text_of(&off.run(&flows[1], any_out()).await.unwrap(), "ChatOutput-1"), "BX");
    }
    assert!(off.prepared.is_empty());
    assert_eq!(off.prepared.misses(), 2);
    e.prepared.clear();
    assert!(e.prepared.is_empty());
}

#[tokio::test]
async fn failed_preparations_are_not_cached() {
    let fx = setup();
    let mut data = chain(&fx, "x");
    data.edges[0].target = "Missing-1".into();
    let e = engine(&fx);
    for _ in 0..2 {
        assert!(matches!(e.run(&data, any_out()).await, Err(FlowError::Graph(_))));
    }
    // a group node that cannot be expanded gets no entry at all
    let mut grouped = chain(&fx, "g");
    grouped.nodes[1].data.frontend_mut().extra.insert("flow".into(), json!({"no_data": true}));
    for _ in 0..2 {
        assert!(matches!(e.run(&grouped, any_out()).await, Err(FlowError::Graph(_))));
    }
    assert_eq!(e.prepared.len(), 1);
    assert_eq!(e.prepared.misses(), 3);
}

/// `MakeList-1 -> Echo-1.input_value` with a handle that accepts `DataFrame` while the target field
/// itself only takes `Message`: invalid unless a tweak patches the field's `input_types`.
fn edge_fixed_by_a_tweak(fx: &Fixture) -> FlowData {
    let mut fb = Fb::new(&fx.registry).node("MakeList-1", "MakeList").node("Echo-1", "Echo");
    let sh = fb.source_handle("MakeList-1", "out");
    let th = TargetHandle::field("input_value", "Echo-1", &["DataFrame"], "str");
    fb.push_edge("MakeList-1", "Echo-1", sh, th).data()
}

#[test]
fn a_tweak_that_validates_an_edge_works_on_a_cold_and_a_warm_cache() {
    let fx = setup();
    let data = edge_fixed_by_a_tweak(&fx);
    let fix = tweaks_from_value(&json!({"Echo-1": {"input_value": {"input_types": ["Message", "DataFrame"]}}}));
    // a tweaked run builds only its own graph, never the untweaked one
    let e = engine(&fx);
    let (g, r) = e.build_graph(&data, &fix).unwrap();
    assert_eq!(r.applied.len(), 1);
    assert_eq!(g.edges.len(), 1);
    assert!(matches!(e.build_graph(&data, &Tweaks::new()), Err(FlowError::InvalidEdge { .. })));
    assert!(e.build_graph(&data, &fix).is_ok());
    assert!(matches!(e.build_graph(&data, &Tweaks::new()), Err(FlowError::InvalidEdge { .. })));
    assert_eq!((e.prepared.len(), e.prepared.misses()), (1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_runs_of_one_flow_get_isolated_state() {
    let fx = setup();
    let data = Arc::new(chain(&fx, "stored"));
    let e = Arc::new(engine(&fx));
    let mut set = tokio::task::JoinSet::new();
    for i in 0..32 {
        let (e, data) = (e.clone(), data.clone());
        set.spawn(async move {
            let sink = Arc::new(VecSink::default());
            let mut req = RunRequest { session_id: Some(format!("session-{i}")), events: sink.clone(), ..any_out() };
            let expected = match i % 3 {
                0 => {
                    req.input_value = Some(format!("input{i}"));
                    format!("INPUT{i}X")
                }
                1 => {
                    req.tweaks = tweaks_from_value(&json!({"ChatInput-1": {"input_value": format!("tweak{i}")}}));
                    format!("TWEAK{i}X")
                }
                _ => "STOREDX".to_owned(),
            };
            let r = e.run(&data, req).await.unwrap();
            assert_eq!(text_of(&r, "ChatOutput-1"), expected, "run {i}");
            assert_eq!(r.session_id, format!("session-{i}"));
            // every event of the run went to the run's own sink
            let ends = sink.events().iter().filter(|ev| matches!(ev, BuildEvent::EndVertex { .. })).count();
            assert_eq!(ends, 3, "run {i}");
        });
    }
    while let Some(r) = set.join_next().await {
        r.unwrap();
    }
    assert_eq!(e.prepared.hits() + e.prepared.misses(), 32);
    assert_eq!(e.prepared.len(), 1, "concurrent first runs keep a single entry");
    assert_eq!(input_field(&data), json!("stored"));
    // and the cached graph is still the untweaked one
    let (g, _) = e.build_graph(&data, &Tweaks::new()).unwrap();
    assert_eq!(g.vertices[0].node.frontend().field("input_value").unwrap().value, Maybe::Value(json!("stored")));
}

#[tokio::test]
async fn an_inactive_sink_gets_the_same_run_response() {
    use crate::events::{EventSink, NullSink};
    assert!(!NullSink.is_active());
    assert!(VecSink::default().is_active());
    let fx = setup();
    let data = chain(&fx, "q");
    let e = engine(&fx);
    let quiet = e.run(&data, RunRequest { session_id: Some("s".into()), ..any_out() }).await.unwrap();
    let loud = e.run(&data, RunRequest { session_id: Some("s".into()), events: Arc::new(VecSink::default()), ..any_out() }).await.unwrap();
    let strip = |r: &RunResponse| {
        let mut j = serde_json::to_value(r).unwrap();
        for o in j["outputs"][0]["outputs"].as_array_mut().unwrap() {
            for k in ["timedelta", "duration"] {
                o.as_object_mut().unwrap().remove(k);
            }
        }
        j
    };
    assert_eq!(strip(&quiet), strip(&loud));
}
