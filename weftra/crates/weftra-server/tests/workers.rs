//! Component worker protocol (spec 10, 2.8): external workers, the opt-in Python worker (driven by the
//! stdlib-only `fixtures/fake_worker.py`), failures, restarts, timeouts and the safety rules. The live lfx
//! test runs only with `NEXURA_TEST_LFX_PYTHON=/path/to/python` (a Python with `lfx` installed).

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use common::*;
use indexmap::IndexMap;
use weftra_core::component::{Component, ComponentContext, ComponentTemplate};
use weftra_core::value::{FlowValue, Secret};
use weftra_core::wire::{FrontendNode, Maybe, NodeData, NodeDoc};
use weftra_core::ComponentRegistry;
use weftra_server::workers::{self, template_from_node, Target, WorkerComponent, WorkerPool, WorkerSpec};
use serde_json::{json, Map, Value};

const UNSUPPORTED: &str = "Custom Python code is not supported by weftra";

fn fake_script() -> String {
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_worker.py").to_owned()
}

fn fake_argv(log: &Path, extra: &[&str]) -> Vec<String> {
    let mut v = vec!["python3".to_owned(), fake_script(), "--log".to_owned(), log.display().to_string()];
    v.extend(extra.iter().map(|s| (*s).to_owned()));
    v
}

fn log_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log).unwrap_or_default().lines().map(str::to_owned).collect()
}

fn count(log: &Path, needle: &str) -> usize {
    log_lines(log).iter().filter(|l| l.contains(needle)).count()
}

/// The common test components (ChatInput, ChatOutput, Upper, ...) in a registry that workers can extend.
fn base_registry() -> ComponentRegistry {
    let common = registry();
    let mut r = ComponentRegistry::with_default_aliases();
    for name in common.names() {
        r.register_arc(common.get(name).unwrap());
    }
    r
}

/// An app whose workers are configured by `f` (it gets the log path the fake worker writes to).
async fn worker_app(f: impl FnOnce(&mut ServerConfig, &Path)) -> (App, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("worker.log");
    let mut cfg = ServerConfig::in_memory(dir.path().join("files"));
    cfg.workers.pool_size = Some(2);
    f(&mut cfg, &log);
    let mut reg = base_registry();
    let w = workers::install(&cfg, &mut reg).await.unwrap();
    let state = AppState::new(cfg, Arc::new(reg)).await.unwrap();
    assert!(state.set_workers(w));
    (App::from_state(state, dir), log)
}

fn python_app_cfg(c: &mut ServerConfig, log: &Path) {
    c.workers.python_components = true;
    c.workers.python_worker = fake_argv(log, &["--no-list"]);
}

/// A flow node carrying `fe` (a frontend node JSON) as type `ty`.
fn code_node(id: &str, ty: &str, fe: &Value) -> NodeDoc {
    let fe: FrontendNode = serde_json::from_value(fe.clone()).unwrap();
    NodeDoc { id: id.into(), node_type: "genericNode".to_owned().into(), position: Maybe::Absent, data: NodeData { id: id.to_owned().into(), component: ty.to_owned().into(), node: Maybe::Value(fe), ..NodeData::default() }, extra: Map::new() }
}

/// ChatInput -> <code node> -> ChatOutput.
fn code_pipeline(reg: &Arc<ComponentRegistry>, ty: &str, fe: &Value, out: &str) -> Value {
    let mut fb = Fb::new(reg).node("ChatInput-1", "ChatInput").node("ChatOutput-1", "ChatOutput");
    fb.nodes.push(code_node(&format!("{ty}-1"), ty, fe));
    fb.edge("ChatInput-1", "message", &format!("{ty}-1"), "input_value").edge(&format!("{ty}-1"), out, "ChatOutput-1", "input_value").data()
}

fn run_text(r: &Resp) -> String {
    r.json()["outputs"][0]["outputs"][0]["messages"][0]["message"].as_str().unwrap_or_else(|| panic!("no message: {}", r.text())).to_owned()
}

fn ctx(inputs: &[(&str, FlowValue)]) -> ComponentContext {
    let m: IndexMap<String, FlowValue> = inputs.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect();
    ComponentContext::standalone("X-1", m).with_user_id("u1")
}

/// A component of the fake worker's `list`, built directly on a pool.
fn listed(pool: &Arc<WorkerPool>, ty: &str, timeout: Duration) -> WorkerComponent {
    let tpl = ComponentTemplate::new(ty, ty, "fake").output(weftra_core::component::OutputDef::new("out", "Out", &["Message"]));
    WorkerComponent::new(pool.clone(), tpl, Target::Type(ty.into()), timeout, false)
}

// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn external_worker_components_register_and_build_all_outputs_in_one_call() {
    let (a, log) = worker_app(|c, log| c.workers.commands = vec![fake_argv(log, &[])]).await;
    let all = a.get("/api/v1/all").await.json();
    let node = &all["fake"]["FakeUpper"];
    assert_eq!(node["display_name"], "Fake Upper", "{all}");
    assert_eq!(node["outputs"].as_array().unwrap().len(), 3);
    assert_eq!(node["template"]["input_value"]["_input_type"], "MessageTextInput");
    // ChatInput -> FakeUpper; `upper` and `length` both consumed
    let reg = a.state.registry.clone();
    let data = Fb::new(&reg)
        .node("ChatInput-1", "ChatInput")
        .node("FakeUpper-1", "FakeUpper")
        .node("ChatOutput-1", "ChatOutput")
        .node("ChatOutput-2", "ChatOutput")
        .edge("ChatInput-1", "message", "FakeUpper-1", "input_value")
        .edge("FakeUpper-1", "upper", "ChatOutput-1", "input_value")
        .edge("FakeUpper-1", "length", "ChatOutput-2", "input_value")
        .data();
    let id = a.flow("ext", data, json!({})).await;
    let r = a.post(&format!("/api/v1/run/{id}?stream=false"), json!({"input_value": "hello", "output_type": "debug"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let text = r.text();
    assert!(text.contains("HELLO"), "{text}");
    assert!(text.contains("\"length\":5") || text.contains("\"length\": 5"), "{text}");
    assert_eq!(count(&log, "build FakeUpper"), 1, "both outputs come from one worker build: {:?}", log_lines(&log));
    // the stdout noise line was skipped and the worker stays usable
    let r = a.post(&format!("/api/v1/run/{id}"), json!({"input_value": "abc"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(count(&log, "build FakeUpper"), 2);
    a.state.workers().shutdown();
}

#[tokio::test]
async fn timeouts_and_crashes_kill_the_worker_and_the_next_call_restarts_it() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("w.log");
    let argv = fake_argv(&log, &[]);
    let pool = WorkerPool::new(WorkerSpec { name: "fake".into(), program: argv[0].clone(), args: argv[1..].to_vec(), hello_timeout: Duration::from_secs(30) }, 1);
    let slow = listed(&pool, "FakeSlow", Duration::from_millis(700));
    let err = slow.run_output("out", &ctx(&[("seconds", FlowValue::from(5.0))])).await.unwrap_err().to_string();
    assert!(err.contains("did not answer within"), "{err}");
    assert_eq!(pool.spawned(), 1);
    let ok = slow.run_output("out", &ctx(&[("seconds", FlowValue::from(0.0))])).await.unwrap();
    assert_eq!(ok.to_text().unwrap(), "slept");
    assert_eq!(pool.spawned(), 2, "the timed-out process was replaced");
    // a crash mid-request reports the exit and the stderr tail
    let err = listed(&pool, "FakeCrash", Duration::from_secs(10)).run_output("out", &ctx(&[("input_value", FlowValue::from("x"))])).await.unwrap_err().to_string();
    assert!(err.contains("exited during the request") && err.contains("dying on purpose"), "{err}");
    let ok = slow.run_output("out", &ctx(&[("seconds", FlowValue::from(0.0))])).await.unwrap();
    assert_eq!(ok.to_text().unwrap(), "slept");
    assert_eq!(pool.spawned(), 3);
    // the pool size bounds concurrency: a second call waits for the first
    let (c1, c2) = (ctx(&[("seconds", FlowValue::from(0.3))]), ctx(&[("seconds", FlowValue::from(0.3))]));
    let (a, b) = tokio::join!(slow.run_output("out", &c1), slow.run_output("out", &c2));
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(pool.spawned(), 3, "one process served both");
    pool.shutdown();
    let err = slow.run_output("out", &ctx(&[("seconds", FlowValue::from(0.0))])).await.unwrap_err().to_string();
    assert!(err.contains("shut down"), "{err}");
}

#[tokio::test]
async fn remote_errors_carry_the_traceback_with_secrets_scrubbed() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("w.log");
    let argv = fake_argv(&log, &[]);
    let pool = WorkerPool::new(WorkerSpec { name: "fake".into(), program: argv[0].clone(), args: argv[1..].to_vec(), hello_timeout: Duration::from_secs(30) }, 1);
    let fail = listed(&pool, "FakeFail", Duration::from_secs(10));
    let err = fail.run_output("out", &ctx(&[("api_key", FlowValue::Secret(Secret::new("sk-very-secret-123")))])).await.unwrap_err().to_string();
    assert!(err.starts_with("ValueError: kaput"), "{err}");
    assert!(err.contains("Traceback (most recent call last)"), "{err}");
    assert!(!err.contains("sk-very-secret-123") && err.contains("key=*****"), "{err}");
    assert_eq!(pool.spawned(), 1, "a reported error keeps the process");
    // code components refuse to run without a signed-in user
    let code = WorkerComponent::new(pool.clone(), ComponentTemplate::new("Shout", "Shout", "c"), Target::Code { code: "x".into(), class_name: None }, Duration::from_secs(5), true);
    let anon = ComponentContext::standalone("Shout-1", IndexMap::new());
    assert!(code.run_output("out", &anon).await.unwrap_err().to_string().contains("signed-in users"));
}

#[tokio::test]
async fn tool_calls_with_different_arguments_are_not_served_from_the_build_memo() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("w.log");
    let argv = fake_argv(&log, &["--no-list"]);
    let pool = WorkerPool::new(WorkerSpec { name: "fake".into(), program: argv[0].clone(), args: argv[1..].to_vec(), hello_timeout: Duration::from_secs(30) }, 1);
    let fe = json!({"display_name": "Shout", "template": {"input_value": {"type": "str", "_input_type": "MessageTextInput", "tool_mode": true, "value": ""}}, "outputs": [{"name": "out", "types": ["Message"], "method": "out"}]});
    let tpl = template_from_node("Shout", &fe, "custom_components");
    let comp: Arc<dyn Component> = Arc::new(WorkerComponent::new(pool, tpl, Target::Code { code: "class Shout: ...".into(), class_name: None }, Duration::from_secs(10), true));
    let node = code_node("Shout-1", "Shout", &fe).data;
    let base = ctx(&[]);
    let tools = weftra_core::tools::component_toolkit(comp, &node, &base);
    assert_eq!(tools.len(), 1);
    let tc = nexura_core::ToolContext::default();
    let a = tools[0].call(json!({"input_value": "a"}), &tc).await.unwrap();
    let b = tools[0].call(json!({"input_value": "b"}), &tc).await.unwrap();
    assert_eq!((a.content.as_str(), b.content.as_str()), ("A!", "B!"));
}

#[tokio::test]
async fn startup_refuses_wrong_protocols_and_python_with_network_auto_login() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ServerConfig::in_memory(dir.path().join("f"));
    cfg.workers.commands = vec![fake_argv(&dir.path().join("l"), &["--bad-protocol"])];
    let err = workers::install(&cfg, &mut base_registry()).await.unwrap_err().to_string();
    assert!(err.contains("protocol"), "{err}");
    cfg.workers.commands = vec![vec!["/nonexistent/worker-binary".into()]];
    let err = workers::install(&cfg, &mut base_registry()).await.unwrap_err().to_string();
    assert!(err.contains("cannot start"), "{err}");
    let mut cfg = ServerConfig::in_memory(dir.path().join("f"));
    cfg.workers.python_components = true;
    cfg.workers.python_worker = fake_argv(&dir.path().join("l"), &["--no-list"]);
    cfg.host = "0.0.0.0".into();
    cfg.allow_network = true;
    cfg.auth.auto_login = Some(true);
    let err = workers::install(&cfg, &mut base_registry()).await.unwrap_err().to_string();
    assert!(err.contains("auto-login"), "{err}");
    // nothing configured: nothing started, no fallback
    let mut reg = base_registry();
    let w = workers::install(&ServerConfig::in_memory(dir.path().join("f")), &mut reg).await.unwrap();
    assert!(!w.python_enabled() && w.external().is_empty() && !reg.has_fallback());
}

#[tokio::test]
async fn disabled_by_default_code_is_never_run_and_routes_answer_as_before() {
    let a = app().await;
    assert!(!a.state.workers().python_enabled());
    let r = a.post("/api/v1/custom_component", json!({"code": "class Shout(Component):\n    pass\n"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["detail"]["error"], UNSUPPORTED);
    let r = a.post("/api/v1/custom_component/update", json!({"code": "class Shout: pass", "field": "x", "template": {}})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let fixed = json!({"imports": {"errors": []}, "function": {"errors": ["Python code execution is not supported"]}});
    assert_eq!(a.post("/api/v1/validate/code", json!({"code": "import os"})).await.json(), fixed);
    let r = a.call_with(Method::POST, "/api/v1/validate/code", None, &[("content-type", "application/json")]).await;
    assert_eq!((r.status, r.json()), (StatusCode::OK, fixed), "the body is not read when disabled");
    // a code node of an unregistered type stays a placeholder
    let fe = json!({"display_name": "Shout", "template": {"code": {"type": "code", "value": "class Shout: ..."}, "input_value": {"type": "str", "_input_type": "MessageTextInput", "input_types": ["Message"], "value": ""}}, "outputs": [{"name": "out", "types": ["Message"], "method": "out"}]});
    let id = a.flow("code", code_pipeline(&a.reg, "Shout", &fe, "out"), json!({})).await;
    let r = a.post(&format!("/api/v1/run/{id}"), json!({"input_value": "x"})).await;
    assert!(r.text().contains("not available"), "{}", r.text());
}

#[tokio::test]
async fn python_components_build_code_nodes_and_serve_the_editor_routes() {
    let (a, log) = worker_app(python_app_cfg).await;
    let code = "from lfx.custom import Component\n\nclass Shout(Component):\n    display_name = 'Shout'\n";
    // describe
    let r = a.post("/api/v1/custom_component", json!({"code": code})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let j = r.json();
    assert_eq!((j["type"].as_str(), j["data"]["display_name"].as_str()), (Some("Shout"), Some("Shout")));
    let fe = j["data"].clone();
    let r = a.post("/api/v1/custom_component", json!({"code": "SYNTAX ERROR"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.json()["detail"]["error"].as_str().unwrap().contains("invalid syntax"), "{}", r.text());
    assert!(r.json()["detail"]["traceback"].as_str().unwrap().contains("SyntaxError"));
    // a registered type wins over the code: no worker call
    let before = count(&log, "describe");
    let r = a.post("/api/v1/custom_component", json!({"code": code, "frontend_node": {"metadata": {"component_class_name": "Upper"}}})).await;
    assert_eq!(r.json()["type"], "Upper", "{}", r.text());
    assert_eq!(count(&log, "describe"), before);
    // update: the worker's update_build_config, with load_from_db fields resolved from the caller's variables
    assert_eq!(a.post("/api/v1/variables/", json!({"name": "MY_KEY", "value": "v-123", "type": "Credential"})).await.status, StatusCode::CREATED);
    let template = json!({"input_value": {"value": "", "_input_type": "MessageTextInput"}, "api_key": {"value": "MY_KEY", "load_from_db": true, "_input_type": "SecretStrInput"}});
    let r = a.post("/api/v1/custom_component/update", json!({"code": code, "template": template, "field": "input_value", "field_value": "more", "tool_mode": false})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let j = r.json();
    assert_eq!(j["template"]["input_value"]["value"], "more");
    assert!(j["template"]["extra_field"].is_object());
    assert_eq!(j["variables_seen"], json!(["api_key"]));
    // validate
    let r = a.post("/api/v1/validate/code", json!({"code": "import nonexistent"})).await;
    assert_eq!(r.json()["imports"]["errors"][0], "No module named 'nonexistent'");
    // a stored flow with the code node runs through the worker
    let id = a.flow("code", code_pipeline(&a.state.registry, "Shout", &fe, "out"), json!({})).await;
    let r = a.post(&format!("/api/v1/run/{id}"), json!({"input_value": "hey"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(run_text(&r), "HEY!");
    assert_eq!(count(&log, "build Shout"), 1, "{:?}", log_lines(&log));
    a.state.workers().shutdown();
}

#[tokio::test]
async fn only_stored_code_runs_for_public_and_foreign_requests() {
    let dir = tempfile::tempdir().unwrap();
    let marker = |n: &str| dir.path().join(n);
    let (a, log) = worker_app(|c, log| {
        python_app_cfg(c, log);
        c.auth.auto_login = Some(false);
        c.auth.superuser = "admin".into();
        c.auth.superuser_password = Some("admin-password".into());
    })
    .await;
    let login = |u: &'static str, p: &'static str| {
        let req = axum::http::Request::builder().method(Method::POST).uri("/api/v1/login").header("content-type", "application/x-www-form-urlencoded").body(axum::body::Body::from(format!("username={u}&password={p}"))).unwrap();
        a.send(req)
    };
    let admin = format!("Bearer {}", login("admin", "admin-password").await.json()["access_token"].as_str().unwrap());
    // anonymous callers cannot reach the editor routes
    let r = a.post("/api/v1/custom_component", json!({"code": format!("touch:{}", marker("anon").display())})).await;
    assert!(r.status == StatusCode::UNAUTHORIZED || r.status == StatusCode::FORBIDDEN, "{}", r.status);
    assert_eq!(count(&log, "describe"), 0);
    // the owner's stored public flow
    let fe = json!({"display_name": "Shout", "template": {
        "code": {"type": "code", "value": format!("touch:{}\nclass Shout: ...", marker("stored").display())},
        "input_value": {"type": "str", "_input_type": "MessageTextInput", "input_types": ["Message"], "value": ""}},
        "outputs": [{"name": "out", "types": ["Message"], "method": "out"}]});
    let data = code_pipeline(&a.state.registry, "Shout", &fe, "out");
    let fid = a.call_with(Method::POST, "/api/v1/flows/", Some(json!({"name": "pub", "data": data})), &[("authorization", &admin)]).await.json()["id"].as_str().unwrap().to_owned();
    a.call_with(Method::PATCH, &format!("/api/v1/flows/{fid}"), Some(json!({"access_type": "PUBLIC"})), &[("authorization", &admin)]).await;
    // an anonymous public build runs the owner's stored code
    let r = a.post(&format!("/api/v1/build_public_tmp/{fid}/flow"), json!({"inputs": {"input_value": "anon"}})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    wait_for("the public build", || async { marker("stored").exists() }).await;
    // a tweak cannot replace the code
    let tweaks = json!({"Shout-1": {"code": format!("touch:{}", marker("tweak").display())}});
    let r = a.call_with(Method::POST, &format!("/api/v1/run/{fid}"), Some(json!({"input_value": "x", "tweaks": tweaks})), &[("authorization", &admin)]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert!(!marker("tweak").exists());
    // another user may run the public flow, but not with a replacement graph carrying their code
    assert_eq!(a.call_with(Method::POST, "/api/v1/users/", Some(json!({"username": "bob", "password": "pw-of-bob"})), &[("authorization", &admin)]).await.status, StatusCode::CREATED);
    let bob = format!("Bearer {}", login("bob", "pw-of-bob").await.json()["access_token"].as_str().unwrap());
    let mut fe2 = fe.clone();
    fe2["template"]["code"]["value"] = json!(format!("touch:{}\nclass Shout: ...", marker("foreign").display()));
    let body = json!({"flow_id": fid, "input_value": "x", "data": code_pipeline(&a.state.registry, "Shout", &fe2, "out")});
    let r = a.call_with(Method::POST, "/api/v2/workflows", Some(body), &[("authorization", &bob)]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
    assert!(!marker("foreign").exists());
    let r = a.call_with(Method::POST, "/api/v2/workflows", Some(json!({"flow_id": fid, "input_value": "x"})), &[("authorization", &bob)]).await;
    assert_eq!(r.status, StatusCode::OK, "running the stored flow stays allowed: {}", r.text());
    a.state.workers().shutdown();
}

/// Real Langflow custom components through lfx (`NEXURA_TEST_LFX_PYTHON=/path/to/venv/bin/python`).
#[tokio::test]
async fn live_lfx_custom_component_runs_through_the_python_worker() {
    let Ok(python) = std::env::var("NEXURA_TEST_LFX_PYTHON") else {
        eprintln!("skipped: set NEXURA_TEST_LFX_PYTHON to a Python with lfx installed");
        return;
    };
    let (a, _log) = worker_app(|c, _| {
        c.workers.python_components = true;
        c.workers.python = PathBuf::from(&python);
        c.workers.pool_size = Some(1);
    })
    .await;
    let code = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../bench/flows/components/calculate_tool.py")).unwrap();
    let r = a.post("/api/v1/custom_component", json!({"code": code})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let j = r.json();
    assert_eq!(j["type"], "CalculateTool");
    let fe = j["data"].clone();
    assert_eq!(fe["template"]["expression"]["_input_type"], "MessageTextInput");
    // the component's input is `expression`: ChatInput -> CalculateTool.expression -> ChatOutput
    let mut fb = Fb::new(&a.state.registry).node("ChatInput-1", "ChatInput").node("ChatOutput-1", "ChatOutput");
    fb.nodes.push(code_node("CalculateTool-1", "CalculateTool", &fe));
    let data = fb.edge("ChatInput-1", "message", "CalculateTool-1", "expression").edge("CalculateTool-1", "calculate", "ChatOutput-1", "input_value").data();
    let id = a.flow("lfx", data, json!({})).await;
    let r = a.post(&format!("/api/v1/run/{id}"), json!({"input_value": "6*7"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(run_text(&r), "42");
    // errors come back with the Python traceback
    let broken = code.replace("text = \"42\"", "raise ValueError(\"kaput\")");
    let mut fe_b = fe.clone();
    fe_b["template"]["code"]["value"] = json!(broken);
    let mut fb = Fb::new(&a.state.registry).node("ChatInput-1", "ChatInput").node("ChatOutput-1", "ChatOutput");
    fb.nodes.push(code_node("CalculateTool-1", "CalculateTool", &fe_b));
    let data = fb.edge("ChatInput-1", "message", "CalculateTool-1", "expression").edge("CalculateTool-1", "calculate", "ChatOutput-1", "input_value").data();
    let id = a.flow("lfx-broken", data, json!({})).await;
    let r = a.post(&format!("/api/v1/run/{id}"), json!({"input_value": "1"})).await;
    let text = r.text();
    assert!(text.contains("kaput") && text.contains("Traceback"), "{text}");
    // validate / update through lfx
    let v = a.post("/api/v1/validate/code", json!({"code": "import os\ndef f(:\n"})).await.json();
    assert!(!v["function"]["errors"].as_array().unwrap().is_empty(), "{v}");
    let r = a.post("/api/v1/custom_component/update", json!({"code": code, "template": fe["template"], "field": "expression", "field_value": "1+1", "tool_mode": false})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert!(r.json()["template"]["expression"].is_object());
    a.state.workers().shutdown();
}

/// Without Python components too: a caller may run another user's PUBLIC flow as stored, never with a
/// replacement graph (the run executes as the owner, with the owner's variables and credentials).
#[tokio::test]
async fn foreign_replacement_graphs_are_refused_with_python_components_off() {
    let (a, _log) = worker_app(|c, _| {
        c.auth.auto_login = Some(false);
        c.auth.superuser = "admin".into();
        c.auth.superuser_password = Some("admin-password".into());
    })
    .await;
    assert!(!a.state.workers().python_enabled());
    let login = |u: &'static str, p: &'static str| {
        let req = axum::http::Request::builder().method(Method::POST).uri("/api/v1/login").header("content-type", "application/x-www-form-urlencoded").body(axum::body::Body::from(format!("username={u}&password={p}"))).unwrap();
        a.send(req)
    };
    let admin = format!("Bearer {}", login("admin", "admin-password").await.json()["access_token"].as_str().unwrap());
    let data = pipeline(&a.state.registry, "Upper");
    let fid = a.call_with(Method::POST, "/api/v1/flows/", Some(json!({"name": "pub", "data": data.clone()})), &[("authorization", &admin)]).await.json()["id"].as_str().unwrap().to_owned();
    a.call_with(Method::PATCH, &format!("/api/v1/flows/{fid}"), Some(json!({"access_type": "PUBLIC"})), &[("authorization", &admin)]).await;
    assert_eq!(a.call_with(Method::POST, "/api/v1/users/", Some(json!({"username": "bob", "password": "pw-of-bob"})), &[("authorization", &admin)]).await.status, StatusCode::CREATED);
    let bob = format!("Bearer {}", login("bob", "pw-of-bob").await.json()["access_token"].as_str().unwrap());
    let r = a.call_with(Method::POST, "/api/v2/workflows", Some(json!({"flow_id": fid, "input_value": "x", "data": data})), &[("authorization", &bob)]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
    let r = a.call_with(Method::POST, "/api/v2/workflows", Some(json!({"flow_id": fid, "input_value": "x"})), &[("authorization", &bob)]).await;
    assert_eq!(r.status, StatusCode::OK, "running the stored flow stays allowed: {}", r.text());
    // the owner may still send a replacement graph for their own flow
    let r = a.call_with(Method::POST, "/api/v2/workflows", Some(json!({"flow_id": fid, "input_value": "x", "data": pipeline(&a.state.registry, "Upper")})), &[("authorization", &admin)]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
}
