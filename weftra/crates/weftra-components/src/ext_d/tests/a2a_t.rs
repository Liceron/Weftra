use std::sync::Arc;

use async_trait::async_trait;
use weftra_core::wire::*;
use weftra_core::{FlowDoc, FlowEngine};
use serde_json::Map;

use super::*;
use crate::options::{FlowLoader, FlowSummary, StaticFlowLoader};

fn card(url: &str) -> MockResponse {
    json_ok(json!({"name": "Remote", "protocolVersion": "0.3.0", "url": url, "preferredTransport": "JSONRPC", "skills": []}))
}

fn reply(text: &str) -> MockResponse {
    json_ok(json!({"jsonrpc": "2.0", "id": "x", "result": {"kind": "message", "role": "agent", "messageId": "m1", "parts": [{"kind": "text", "text": text}]}}))
}

#[tokio::test]
async fn external_mode_fetches_the_card_then_sends_the_message() {
    let m = MockTransport::new();
    m.route(M::Get, "/.well-known/agent-card.json", card("https://agent.example.org/rpc"));
    m.route(M::Post, "agent.example.org/rpc", reply("hello from remote"));
    // a pasted card URL is cut back to the base URL
    let out = run(&m, "A2AAgent", "response", inp(vec![("mode", t("External")), ("agent_url", t("https://agent.example.org/.well-known/agent-card.json")), ("input_value", t("hi there")), ("api_key", secret("agent-key-1"))])).await.unwrap();
    let FlowValue::Message(msg) = out else { panic!() };
    assert_eq!(msg.text, "hello from remote");
    let card_req = get(&m, 0);
    assert_eq!(card_req.method, M::Get);
    assert_eq!(card_req.url, "https://agent.example.org/.well-known/agent-card.json");
    assert_eq!(card_req.header_value("x-api-key"), Some("agent-key-1"));
    let send = get(&m, 1);
    assert_eq!(send.url, "https://agent.example.org/rpc");
    assert_eq!(send.header_value("x-api-key"), Some("agent-key-1"));
    let b = body(&send);
    assert_eq!(b["method"], "message/send");
    assert_eq!(b["params"]["message"]["parts"][0]["text"], "hi there");
}

#[tokio::test]
async fn external_mode_errors_hide_the_key_and_private_urls_are_blocked() {
    let m = MockTransport::new();
    m.route(M::Get, "agent-card.json", MockResponse::text(500, "boom agent-key-1"));
    let e = run(&m, "A2AAgent", "response", inp(vec![("agent_url", t("https://agent.example.org")), ("input_value", t("x")), ("api_key", secret("agent-key-1"))])).await.unwrap_err().to_string();
    assert!(e.starts_with("Failed to call A2A agent at https://agent.example.org"), "{e}");
    assert!(!e.contains("agent-key-1"), "{e}");
    let m = MockTransport::new();
    let e = run(&m, "A2AAgent", "response", inp(vec![("agent_url", t("http://127.0.0.1:9000")), ("input_value", t("x"))])).await.unwrap_err().to_string();
    assert!(e.contains("SSRF Protection"), "{e}");
    assert!(m.requests().is_empty());
    let m = MockTransport::new();
    m.route(M::Get, "agent-card.json", card("https://agent.example.org/rpc"));
    m.route(M::Post, "agent.example.org/rpc", reply(""));
    let FlowValue::Message(msg) = run(&m, "A2AAgent", "response", inp(vec![("agent_url", t("https://agent.example.org")), ("input_value", t("x"))])).await.unwrap() else { panic!() };
    assert_eq!(msg.text, "No response received from the A2A agent.");
}

struct Loader {
    flows: StaticFlowLoader,
    published: Vec<FlowSummary>,
    users: parking_lot::Mutex<Vec<Option<String>>>,
}

#[async_trait]
impl FlowLoader for Loader {
    async fn load_flow(&self, id_or_name: &str) -> Result<Arc<FlowDoc>, ComponentError> {
        self.flows.load_flow(id_or_name).await
    }
    async fn list_a2a(&self, user: Option<&str>) -> Result<Vec<FlowSummary>, ComponentError> {
        self.users.lock().push(user.map(str::to_owned));
        Ok(self.published.clone())
    }
}

/// A flow that echoes its chat input.
fn echo_flow(reg: &crate::ComponentRegistry) -> FlowDoc {
    let node = |id: &str, ty: &str| NodeDoc {
        id: id.into(),
        node_type: "genericNode".to_owned().into(),
        position: Maybe::Absent,
        data: NodeData { id: id.to_owned().into(), component: ty.to_owned().into(), node: Maybe::Value(reg.frontend_node(ty).unwrap()), ..NodeData::default() },
        extra: Map::new(),
    };
    let (a, b) = (node("ChatInput-i", "ChatInput"), node("ChatOutput-i", "ChatOutput"));
    let sh = {
        let o = a.data.frontend().outputs().iter().find(|o| o.name_str() == "message").unwrap().clone();
        let types: Vec<&str> = o.types_slice().iter().map(String::as_str).collect();
        SourceHandle::new("ChatInput", "ChatInput-i", "message", &types)
    };
    let f = b.data.frontend().field("input_value").unwrap().clone();
    let its: Vec<&str> = f.input_types_slice().iter().map(String::as_str).collect();
    let th = TargetHandle::field("input_value", "ChatOutput-i", &its, f.type_name());
    let mut e = EdgeDoc { id: Maybe::Absent, source: "ChatInput-i".into(), target: "ChatOutput-i".into(), source_handle: Maybe::Absent, target_handle: Maybe::Absent, data: Maybe::Value(EdgeData { source_handle: sh.into(), target_handle: th.into(), extra: Map::new() }), extra: Map::new() };
    e.canonicalize(weftra_core::handle::EDGE_PREFIX_REACTFLOW, weftra_core::handle::HandleStyle::Compact).unwrap();
    let mut doc = FlowDoc::from_graph("echo", FlowData { nodes: vec![a, b], edges: vec![e], viewport: Maybe::Absent, extra: Map::new() });
    doc.id = Maybe::Value("echo-id".into());
    doc
}

#[tokio::test]
async fn internal_mode_runs_a_published_flow_of_the_run_user() {
    let o0 = BuiltinOptions::default();
    let reg0 = builtin_registry(o0);
    let doc = echo_flow(&reg0);
    let loader = Arc::new(Loader { flows: StaticFlowLoader::new().with_flow(doc), published: vec![FlowSummary { id: "echo-id".into(), name: "Echo agent".into() }], users: Default::default() });
    let opts = BuiltinOptions::default().with_flows(loader.clone());
    let reg = Arc::new(builtin_registry(opts.clone()));
    let engine = Arc::new(FlowEngine::new(reg.clone()));
    opts.engine.bind(&engine);
    let comp = reg.get("A2AAgent").unwrap();
    let mk = |name: &str| ComponentContext::standalone("A2AAgent-1", inp(vec![("mode", t("Internal")), ("agent_name_selected", t(name)), ("input_value", t("ping"))])).with_user_id("u1").with_session_id("sess-1");
    let FlowValue::Message(msg) = comp.run_output("response", &mk("Echo agent")).await.unwrap() else { panic!() };
    assert_eq!(msg.text, "ping");
    assert_eq!(loader.users.lock().as_slice(), [Some("u1".to_owned())]);
    // an unpublished flow is refused
    let e = comp.run_output("response", &mk("Other")).await.unwrap_err().to_string();
    assert!(e.contains("is not published as an A2A agent"), "{e}");
    let e = comp.run_output("response", &ComponentContext::standalone("A2AAgent-1", inp(vec![("mode", t("Internal")), ("input_value", t("x"))]))).await.unwrap_err().to_string();
    assert_eq!(e, "Select an A2A agent to call.");
}
