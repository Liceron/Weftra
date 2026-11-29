#![allow(dead_code)]
//! Test helpers: a scripted chat model and an HttpTransport that calls an axum Router in-process.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::Request;
use axum::Router;
use bytes::Bytes;
use futures::StreamExt;
use nexura_core::http::{HttpRequest, HttpResponse, HttpTransport};
use nexura_core::{ChatModel, ExecutionContext, GenerationRequest, Message, ModelResponse, NexuraError, ProviderCapabilities, Result, ToolCall};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tower::ServiceExt;

#[allow(clippy::large_enum_variant)]
pub enum Turn {
    Reply(ModelResponse),
    Hang,
}

pub struct ScriptedModel {
    script: Mutex<VecDeque<Turn>>,
    pub calls: Mutex<usize>,
}

impl ScriptedModel {
    pub fn new(turns: Vec<Turn>) -> Arc<Self> {
        Arc::new(Self { script: Mutex::new(turns.into()), calls: Mutex::new(0) })
    }
}

pub fn say(t: &str) -> Turn {
    Turn::Reply(ModelResponse::text(t))
}

pub fn say_json(v: Value) -> Turn {
    Turn::Reply(ModelResponse::text(v.to_string()))
}

pub fn call_tool(id: &str, name: &str, args: Value) -> Turn {
    Turn::Reply(ModelResponse {
        message: Message::assistant_tool_calls(None, vec![ToolCall::new(id, name, args)]),
        usage: None,
        finish_reason: Some("tool_calls".into()),
        response_id: None,
        response_model: None,
    })
}

#[async_trait]
impl ChatModel for ScriptedModel {
    fn model_id(&self) -> &str {
        "scripted:test"
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities { can_tools: true, ..Default::default() }
    }
    async fn generate(&self, _r: GenerationRequest, _c: &ExecutionContext) -> Result<ModelResponse> {
        *self.calls.lock() += 1;
        let turn = self.script.lock().pop_front();
        match turn {
            Some(Turn::Reply(r)) => Ok(r),
            Some(Turn::Hang) => {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Err(NexuraError::Other("unreachable".into()))
            }
            None => Err(NexuraError::Other("scripted model exhausted".into())),
        }
    }
}

/// One recorded request: url, headers, JSON body.
pub type Seen = (String, Vec<(String, String)>, Option<Value>);

/// Calls an axum router in-process through tower's `oneshot`.
#[derive(Clone)]
pub struct RouterTransport {
    pub router: Router,
    pub seen: Arc<Mutex<Vec<Seen>>>,
}

impl RouterTransport {
    pub fn new(router: Router) -> Self {
        Self { router, seen: Arc::new(Mutex::new(vec![])) }
    }
}

#[async_trait]
impl HttpTransport for RouterTransport {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse> {
        self.seen.lock().push((req.url.clone(), req.headers.clone(), req.json_body()));
        let mut b = Request::builder().method(req.method.as_str()).uri(&req.url);
        for (k, v) in &req.headers {
            b = b.header(k, v);
        }
        let body = Body::from(req.body.clone().unwrap_or_default());
        let resp = self.router.clone().oneshot(b.body(body).map_err(|e| NexuraError::Http(e.to_string()))?).await.unwrap_or_else(|e| match e {});
        let status = resp.status().as_u16();
        let headers = resp.headers().iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string())).collect();
        let stream = resp.into_body().into_data_stream().map(|r: std::result::Result<Bytes, _>| r.map_err(|e| NexuraError::Http(e.to_string())));
        Ok(HttpResponse { status, headers, body: Box::pin(stream) })
    }
}

/// Raw JSON-RPC call against the router; returns (status, content-type, body bytes).
pub async fn raw_rpc(router: &Router, body: &Value, headers: &[(&str, &str)]) -> (u16, String, Vec<u8>) {
    let mut b = Request::builder().method("POST").uri("http://agent.test/").header("content-type", "application/json");
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let resp = router.clone().oneshot(b.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let status = resp.status().as_u16();
    let ct = resp.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap().to_vec();
    (status, ct, bytes)
}

pub async fn rpc_json(router: &Router, method: &str, params: Value) -> Value {
    let (_, _, b) = raw_rpc(router, &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}), &[]).await;
    serde_json::from_slice(&b).unwrap_or_else(|_| panic!("not json: {}", String::from_utf8_lossy(&b)))
}
