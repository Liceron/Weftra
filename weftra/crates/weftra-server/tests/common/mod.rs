//! Shared harness of the HTTP tests: the real router driven with `tower::ServiceExt::oneshot` over an
//! in-memory SQLite database and a registry of small test components.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::Router;
use weftra_core::component::{Component, ComponentContext, ComponentTemplate, InputSpec, OutputDef};
use weftra_core::error::ComponentError;
use weftra_core::handle::{HandleStyle, EDGE_PREFIX_REACTFLOW};
use weftra_core::hitl::{PauseOption, PauseRequest, KIND_NODE_INPUT};
use weftra_core::value::{FlowValue, LfMessage};
use weftra_core::wire::{EdgeData, EdgeDoc, FlowData, Maybe, NodeData, NodeDoc, SourceHandle, TargetHandle};
use weftra_core::ComponentRegistry;
pub use weftra_server::{build_router, AppState, ServerConfig};
use serde_json::{json, Map, Value};
use tower::ServiceExt;

// ---------------------------------------------------------------------------------------------
// Test components
// ---------------------------------------------------------------------------------------------

pub fn msg(t: impl Into<String>) -> FlowValue {
    FlowValue::Message(LfMessage::new(t))
}

pub fn simple(name: &str) -> ComponentTemplate {
    ComponentTemplate::new(name, name, "test").input(InputSpec::message_text("input_value", "Input").tool_mode()).output(OutputDef::new("out", "Out", &["Message"]))
}

#[derive(Clone, Copy)]
enum Kind {
    ChatInput,
    ChatOutput,
    Echo,
    Upper,
    Greeter,
    Chatty,
    Slow,
    Webhook,
    SecretUser,
    Gate,
    VarReader,
}

pub struct Comp(Kind);

#[async_trait]
impl Component for Comp {
    fn template(&self) -> ComponentTemplate {
        match self.0 {
            Kind::ChatInput => ComponentTemplate::new("ChatInput", "Chat Input", "input_output")
                .description("Get chat inputs from the Playground.")
                .input(InputSpec::multiline("input_value", "Input Text"))
                .input(InputSpec::message_text("session_id", "Session ID"))
                .output(OutputDef::new("message", "Chat Message", &["Message"])),
            Kind::ChatOutput => ComponentTemplate::new("ChatOutput", "Chat Output", "input_output")
                .input(InputSpec::message("input_value", "Inputs").with_input_types(&["Data", "JSON", "DataFrame", "Table", "Message"]))
                .output(OutputDef::new("message", "Output Message", &["Message"])),
            Kind::Echo => simple("Echo"),
            Kind::Upper => simple("Upper"),
            Kind::Greeter => simple("Greeter").input(InputSpec::str("greeting", "Greeting").value(json!("Hello"))),
            Kind::Chatty => simple("Chatty"),
            Kind::Slow => simple("Slow").input(InputSpec::int("ms", "Millis").value(json!(20))),
            Kind::Webhook => ComponentTemplate::new("Webhook", "Webhook", "input_output").input(InputSpec::message_text("data", "Payload")).output(OutputDef::new("out", "Out", &["Message"])),
            Kind::SecretUser => ComponentTemplate::new("SecretUser", "SecretUser", "test").input(InputSpec::secret("api_key", "Key")).output(OutputDef::new("out", "Out", &["Message"])),
            Kind::VarReader => simple("VarReader"),
            Kind::Gate => ComponentTemplate::new("Gate", "Gate", "test")
                .input(InputSpec::message_text("input_value", "Input"))
                .input(InputSpec::bool("backdate", "Backdate"))
                .output(OutputDef::new("branch_approve", "Approve", &["Message"]).group_outputs())
                .output(OutputDef::new("branch_reject", "Reject", &["Message"]).group_outputs()),
        }
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        match self.0 {
            Kind::ChatInput => {
                let m = ctx.send_message(LfMessage::new(ctx.text("input_value")?).with_sender("User", "User"));
                Ok(FlowValue::Message(m))
            }
            Kind::ChatOutput => {
                let m = ctx.send_message(LfMessage::new(ctx.text("input_value")?).with_sender("Machine", "AI"));
                Ok(FlowValue::Message(m))
            }
            Kind::Echo => Ok(msg(ctx.text("input_value")?)),
            Kind::Upper => Ok(msg(ctx.text("input_value")?.to_uppercase())),
            Kind::Greeter => Ok(msg(format!("{}, {}", ctx.text("greeting")?, ctx.text("input_value")?))),
            Kind::Chatty => {
                let chunks: Vec<String> = ctx.text("input_value")?.chars().map(|c| c.to_string()).collect();
                let m = ctx.stream_message(LfMessage::new("").with_sender("Machine", "AI"), futures::stream::iter(chunks)).await?;
                Ok(FlowValue::Message(m))
            }
            Kind::Slow => {
                tokio::time::sleep(Duration::from_millis(ctx.int_or("ms", 20)? as u64)).await;
                Ok(msg(ctx.text("input_value")?))
            }
            Kind::Webhook => Ok(msg(ctx.text("data")?)),
            Kind::SecretUser => Ok(msg(format!("len={}", ctx.secret("api_key").ok_or(ComponentError::MissingInput("api_key".into()))?.expose().len()))),
            Kind::VarReader => Ok(msg(ctx.get_variable("MY_VAR").await.unwrap_or_else(|| "<unset>".into()))),
            Kind::Gate => {
                let text = ctx.text("input_value")?;
                let Some(d) = ctx.decision() else {
                    let mut req = PauseRequest::new(ctx.request_id(), KIND_NODE_INPUT, format!("approve {text}?"), vec![PauseOption::new("approve", "Approve"), PauseOption::new("reject", "Reject")]);
                    if ctx.bool_or("backdate", false)? {
                        // a pause from long ago with a 60 s window: every answer is late
                        req.timeout_seconds = 60;
                        req.fallback_action = Some("reject".into());
                        req.paused_at = "2000-01-01T00:00:00Z".into();
                    }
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
                Ok(msg(format!("{chosen}: {text}")))
            }
        }
    }
}

pub fn registry() -> Arc<ComponentRegistry> {
    let mut r = ComponentRegistry::with_default_aliases();
    for k in [Kind::ChatInput, Kind::ChatOutput, Kind::Echo, Kind::Upper, Kind::Greeter, Kind::Chatty, Kind::Slow, Kind::Webhook, Kind::SecretUser, Kind::Gate, Kind::VarReader] {
        r.register(Comp(k));
    }
    Arc::new(r)
}

// ---------------------------------------------------------------------------------------------
// Flow builder (produces the JSON the API stores)
// ---------------------------------------------------------------------------------------------

pub struct Fb {
    pub reg: Arc<ComponentRegistry>,
    pub nodes: Vec<NodeDoc>,
    pub edges: Vec<EdgeDoc>,
}

impl Fb {
    pub fn new(reg: &Arc<ComponentRegistry>) -> Self {
        Self { reg: reg.clone(), nodes: vec![], edges: vec![] }
    }
    pub fn node(mut self, id: &str, ty: &str) -> Self {
        let fe = self.reg.frontend_node(ty).unwrap_or_else(|| panic!("unknown component {ty}"));
        self.nodes.push(NodeDoc {
            id: id.into(),
            node_type: "genericNode".to_owned().into(),
            position: Maybe::Absent,
            data: NodeData { id: id.to_owned().into(), component: ty.to_owned().into(), node: Maybe::Value(fe), ..NodeData::default() },
            extra: Map::new(),
        });
        self
    }
    pub fn nd(&mut self, id: &str) -> &mut NodeDoc {
        self.nodes.iter_mut().find(|n| n.id == id).unwrap()
    }
    pub fn val(mut self, id: &str, field: &str, v: Value) -> Self {
        self.nd(id).data.frontend_mut().field_mut(field).unwrap().value = Maybe::Value(v);
        self
    }
    pub fn load_from_db(mut self, id: &str, field: &str) -> Self {
        self.nd(id).data.frontend_mut().field_mut(field).unwrap().load_from_db = Maybe::Value(true);
        self
    }
    pub fn edge(mut self, s: &str, out: &str, t: &str, field: &str) -> Self {
        let n = self.nd(s);
        let o = n.data.frontend().outputs().iter().find(|o| o.name_str() == out).unwrap().clone();
        let types: Vec<&str> = o.types_slice().iter().map(String::as_str).collect();
        let sh = SourceHandle::new(&n.component_type(), s, out, &types);
        let f = self.nd(t).data.frontend().field(field).unwrap().clone();
        let its: Vec<&str> = f.input_types_slice().iter().map(String::as_str).collect();
        let th = TargetHandle::field(field, t, &its, f.type_name());
        let mut e = EdgeDoc {
            id: Maybe::Absent,
            source: s.into(),
            target: t.into(),
            source_handle: Maybe::Absent,
            target_handle: Maybe::Absent,
            data: Maybe::Value(EdgeData { source_handle: sh.into(), target_handle: th.into(), extra: Map::new() }),
            extra: Map::new(),
        };
        e.canonicalize(EDGE_PREFIX_REACTFLOW, HandleStyle::Compact).unwrap();
        self.edges.push(e);
        self
    }
    pub fn data(self) -> Value {
        serde_json::to_value(FlowData { nodes: self.nodes, edges: self.edges, viewport: Maybe::Absent, extra: Map::new() }).unwrap()
    }
}

/// ChatInput -> Gate; approve -> Echo -> ChatOutput-A, reject -> Upper -> ChatOutput-R.
pub fn gated(reg: &Arc<ComponentRegistry>, backdate: bool) -> Value {
    Fb::new(reg)
        .node("ChatInput-1", "ChatInput")
        .node("Gate-1", "Gate")
        .val("Gate-1", "backdate", json!(backdate))
        .node("Echo-1", "Echo")
        .node("Upper-1", "Upper")
        .node("ChatOutput-A", "ChatOutput")
        .node("ChatOutput-R", "ChatOutput")
        .edge("ChatInput-1", "message", "Gate-1", "input_value")
        .edge("Gate-1", "branch_approve", "Echo-1", "input_value")
        .edge("Gate-1", "branch_reject", "Upper-1", "input_value")
        .edge("Echo-1", "out", "ChatOutput-A", "input_value")
        .edge("Upper-1", "out", "ChatOutput-R", "input_value")
        .data()
}

/// SSE `data:` payloads of a body.
pub fn sse_data(text: &str) -> Vec<Value> {
    text.split("\n\n").filter_map(|f| f.lines().find_map(|l| l.strip_prefix("data: "))).map(|d| serde_json::from_str(d).unwrap()).collect()
}

/// SSE `id:` values of a body.
pub fn sse_ids(text: &str) -> Vec<u64> {
    text.split("\n\n").filter_map(|f| f.lines().find_map(|l| l.strip_prefix("id: "))).map(|d| d.trim().parse().unwrap()).collect()
}

/// ChatInput -> middle -> ChatOutput.
pub fn pipeline(reg: &Arc<ComponentRegistry>, middle: &str) -> Value {
    Fb::new(reg)
        .node("ChatInput-1", "ChatInput")
        .node("Mid-1", middle)
        .node("ChatOutput-1", "ChatOutput")
        .edge("ChatInput-1", "message", "Mid-1", "input_value")
        .edge("Mid-1", "out", "ChatOutput-1", "input_value")
        .data()
}

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

pub struct App {
    pub router: Router,
    pub state: AppState,
    pub reg: Arc<ComponentRegistry>,
    pub dir: tempfile::TempDir,
}

pub async fn app_with(f: impl FnOnce(&mut ServerConfig)) -> App {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ServerConfig::in_memory(dir.path().join("files"));
    f(&mut cfg);
    let state = AppState::new(cfg, registry()).await.unwrap();
    App::from_state(state, dir)
}

pub async fn app() -> App {
    app_with(|_| {}).await
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", String::from_utf8_lossy(&self.body)))
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl App {
    /// Wrap a state built by the test (the registry must be [`registry`]).
    pub fn from_state(state: AppState, dir: tempfile::TempDir) -> Self {
        App { router: build_router(state.clone()), state, reg: registry(), dir }
    }
    /// Id of the bootstrap superuser (the auto-login principal).
    pub async fn su(&self) -> String {
        self.state.superuser().await.unwrap().unwrap().id
    }
    pub async fn send(&self, req: Request<Body>) -> Resp {
        let r = self.router.clone().oneshot(req).await.unwrap();
        let status = r.status();
        let headers = r.headers().clone();
        let body = to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec();
        Resp { status, headers, body }
    }
    pub async fn call(&self, method: Method, uri: &str, body: Option<Value>) -> Resp {
        self.call_with(method, uri, body, &[]).await
    }
    pub async fn call_with(&self, method: Method, uri: &str, body: Option<Value>, headers: &[(&str, &str)]) -> Resp {
        let mut b = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let req = match body {
            Some(v) => b.header("content-type", "application/json").body(Body::from(v.to_string())).unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        self.send(req).await
    }
    pub async fn get(&self, uri: &str) -> Resp {
        self.call(Method::GET, uri, None).await
    }
    pub async fn post(&self, uri: &str, body: Value) -> Resp {
        self.call(Method::POST, uri, Some(body)).await
    }
    pub async fn multipart(&self, uri: &str, filename: &str, content: &[u8]) -> Resp {
        let boundary = "XBOUNDARYX";
        let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
        body.extend_from_slice(content);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let req = Request::builder().method(Method::POST).uri(uri).header("content-type", format!("multipart/form-data; boundary={boundary}")).body(Body::from(body)).unwrap();
        self.send(req).await
    }
    /// Create a flow and return its id.
    pub async fn flow(&self, name: &str, data: Value, extra: Value) -> String {
        let mut body = json!({"name": name, "data": data});
        if let (Value::Object(b), Value::Object(e)) = (&mut body, extra) {
            b.extend(e);
        }
        let r = self.post("/api/v1/flows/", body).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
        r.json()["id"].as_str().unwrap().to_owned()
    }
}

pub fn ndjson(text: &str) -> Vec<Value> {
    text.split("\n\n").filter(|s| !s.trim().is_empty()).map(|s| serde_json::from_str(s).unwrap_or_else(|e| panic!("bad frame {s:?}: {e}"))).collect()
}

pub fn names(events: &[Value]) -> Vec<&str> {
    events.iter().map(|e| e["event"].as_str().unwrap()).collect()
}

pub async fn wait_for<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..200 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}
