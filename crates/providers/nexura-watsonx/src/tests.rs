use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use nexura_core::context::ExecutionContext;
use nexura_core::error::NexuraError;
use nexura_core::http::{HttpRequest, HttpResponse, HttpTransport, Method, MockResponse, MockTransport};
use nexura_core::message::{Message, ToolResult};
use nexura_core::model::{collect_stream, ChatModel, EmbedPurpose, EmbeddingModel, GenerationRequest, StreamDelta, ToolChoice};
use nexura_core::tool::ToolSpec;
use serde_json::{json, Value};

use crate::{WatsonxChat, WatsonxConfig, WatsonxConfigBuilder, WatsonxEmbeddings};

const BASE: &str = "https://us-south.test";
const IAM: &str = "https://iam.test/identity/token";
const T0: i64 = 1_700_000_000_000;

fn ctx() -> ExecutionContext {
    ExecutionContext::new()
}

fn builder(mock: &MockTransport, model: &str) -> WatsonxConfigBuilder {
    WatsonxConfig::builder(model).no_env().base_url(BASE).iam_url(IAM).api_key("ibm-key").project_id("proj-1").transport(mock.clone().arc())
}

fn iam(token: &str, expires_in: i64) -> MockResponse {
    MockResponse::json(200, json!({"access_token": token, "refresh_token":"not_supported","token_type":"Bearer","expires_in": expires_in,"expiration": 0,"scope":"ibm openid"}))
}

fn ok_chat(text: &str) -> MockResponse {
    MockResponse::json(
        200,
        json!({"id":"cmpl-1","model_id":"ibm/granite","model":"ibm/granite","created":1,
        "choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],
        "usage":{"completion_tokens":2,"prompt_tokens":5,"total_tokens":7}}),
    )
}

fn req(t: &str) -> GenerationRequest {
    GenerationRequest::new(vec![Message::user(t)])
}

fn posts<'a>(rs: &'a [HttpRequest], needle: &str) -> Vec<&'a HttpRequest> {
    rs.iter().filter(|r| r.method == Method::Post && r.url.contains(needle)).collect()
}

#[tokio::test]
async fn iam_exchange_and_chat_request_shape() {
    let mock = MockTransport::new();
    mock.route(Method::Post, "/identity/token", iam("iam-tok", 3600));
    mock.push(ok_chat("hello"));
    let m = WatsonxChat::new(builder(&mock, "ibm/granite-3-8b-instruct").build().unwrap());
    let mut r = GenerationRequest::new(vec![Message::system("be brief"), Message::user("hi")]);
    r.max_tokens = Some(50);
    r.temperature = Some(0.2);
    r.top_p = Some(0.9);
    r.seed = Some(1);
    r.stop_sequences = vec!["END".into()];
    r.frequency_penalty = Some(0.5);
    r.presence_penalty = Some(0.25);
    r.reasoning_effort = Some("low".into());
    r.extra_headers.insert("x-trace".into(), "t".into());
    let out = m.generate(r, &ctx()).await.unwrap();
    assert_eq!(out.message.text(), "hello");
    assert_eq!(out.finish_reason.as_deref(), Some("stop"));
    assert_eq!(out.response_id.as_deref(), Some("cmpl-1"));
    assert_eq!(out.response_model.as_deref(), Some("ibm/granite"));
    assert_eq!(out.usage.unwrap().total_tokens, Some(7));

    let reqs = mock.requests();
    let iam_req = &reqs[0];
    assert_eq!(iam_req.url, IAM);
    assert_eq!(iam_req.header_value("content-type"), Some("application/x-www-form-urlencoded"));
    assert_eq!(iam_req.header_value("accept"), Some("application/json"));
    assert_eq!(String::from_utf8_lossy(iam_req.body.as_ref().unwrap()), "grant_type=urn%3Aibm%3Aparams%3Aoauth%3Agrant-type%3Aapikey&apikey=ibm-key");

    let chat = &reqs[1];
    assert_eq!(chat.url, "https://us-south.test/ml/v1/text/chat?version=2024-03-13");
    assert_eq!(chat.header_value("authorization"), Some("Bearer iam-tok"));
    assert_eq!(chat.header_value("accept"), Some("application/json"));
    assert_eq!(chat.header_value("content-type"), Some("application/json"));
    assert_eq!(chat.header_value("x-trace"), Some("t"));
    assert_eq!(
        chat.json_body().unwrap(),
        json!({"model_id":"ibm/granite-3-8b-instruct","project_id":"proj-1",
            "messages":[{"role":"system","content":"be brief"},{"role":"user","content":"hi"}],
            "max_tokens":50,"temperature":0.2f32,"top_p":0.9f32,"seed":1,"stop":["END"],
            "frequency_penalty":0.5,"presence_penalty":0.25,"reasoning_effort":"low"})
    );
}

#[tokio::test]
async fn api_key_is_percent_encoded_in_iam_form() {
    let mock = MockTransport::new();
    mock.route(Method::Post, "/identity/token", iam("t", 3600));
    mock.push(ok_chat("x"));
    let m = WatsonxChat::new(builder(&mock, "m").api_key("a+b/c=d&e").build().unwrap());
    m.generate(req("x"), &ctx()).await.unwrap();
    let body = String::from_utf8_lossy(mock.requests()[0].body.as_ref().unwrap()).to_string();
    assert!(body.ends_with("&apikey=a%2Bb%2Fc%3Dd%26e"), "{body}");
}

#[tokio::test]
async fn space_id_max_completion_tokens_version_override() {
    let mock = MockTransport::new();
    mock.push(ok_chat("x"));
    let cfg = WatsonxConfig::builder("m")
        .no_env()
        .base_url(BASE)
        .token("pre-issued")
        .space_id("space-9")
        .api_version("2025-01-01")
        .use_max_completion_tokens(true)
        .transport(mock.clone().arc())
        .build()
        .unwrap();
    let mut r = req("x");
    r.max_tokens = Some(10);
    WatsonxChat::new(cfg).generate(r, &ctx()).await.unwrap();
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1, "no IAM call with a pre-issued token");
    assert_eq!(reqs[0].url, "https://us-south.test/ml/v1/text/chat?version=2025-01-01");
    assert_eq!(reqs[0].header_value("authorization"), Some("Bearer pre-issued"));
    let b = reqs[0].json_body().unwrap();
    assert_eq!(b["space_id"], "space-9");
    assert!(b.get("project_id").is_none());
    assert_eq!(b["max_completion_tokens"], 10);
    assert!(b.get("max_tokens").is_none());
}

#[tokio::test]
async fn zen_api_key_header() {
    let mock = MockTransport::new();
    mock.push(ok_chat("x"));
    let cfg = WatsonxConfig::builder("m").no_env().base_url("https://cpd.test").zen_api_key("zen-xyz").project_id("p").transport(mock.clone().arc()).build().unwrap();
    WatsonxChat::new(cfg).generate(req("x"), &ctx()).await.unwrap();
    assert_eq!(mock.last_request().unwrap().header_value("authorization"), Some("ZenApiKey zen-xyz"));
}

#[tokio::test]
async fn token_cached_and_refreshed_on_expiry() {
    let mock = MockTransport::new();
    mock.route(Method::Post, "/identity/token", iam("tok-1", 3600));
    mock.route(Method::Post, "/identity/token", iam("tok-2", 3600));
    for _ in 0..3 {
        mock.push(ok_chat("x"));
    }
    let clock = Arc::new(AtomicI64::new(T0));
    let c2 = clock.clone();
    let m = WatsonxChat::new(builder(&mock, "m").clock(Arc::new(move || c2.load(Ordering::SeqCst))).build().unwrap());
    m.generate(req("a"), &ctx()).await.unwrap();
    clock.store(T0 + 3_000_000, Ordering::SeqCst); // 50 min: still valid (expires in 60 min, refresh window is the last minute)
    m.generate(req("b"), &ctx()).await.unwrap();
    assert_eq!(posts(&mock.requests(), "/identity/token").len(), 1);
    clock.store(T0 + 3_545_000, Ordering::SeqCst); // inside the last minute
    m.generate(req("c"), &ctx()).await.unwrap();
    let reqs = mock.requests();
    assert_eq!(posts(&reqs, "/identity/token").len(), 2);
    let chats = posts(&reqs, "/text/chat");
    assert_eq!(chats[1].header_value("authorization"), Some("Bearer tok-1"));
    assert_eq!(chats[2].header_value("authorization"), Some("Bearer tok-2"));
}

struct SlowIam(MockTransport);

#[async_trait]
impl HttpTransport for SlowIam {
    async fn send(&self, req: HttpRequest) -> nexura_core::Result<HttpResponse> {
        if req.url.contains("/identity/token") {
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        self.0.send(req).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_calls_share_one_iam_exchange() {
    let mock = MockTransport::new();
    mock.route(Method::Post, "/identity/token", iam("tok-1", 3600));
    mock.route_always(Method::Post, "/text/chat", ok_chat("x"));
    let m = Arc::new(WatsonxChat::new(builder(&mock, "m").transport(Arc::new(SlowIam(mock.clone()))).build().unwrap()));
    let hs: Vec<_> = (0..8)
        .map(|i| {
            let m = m.clone();
            tokio::spawn(async move { m.generate(req(&format!("q{i}")), &ExecutionContext::new()).await.unwrap() })
        })
        .collect();
    for h in hs {
        h.await.unwrap();
    }
    assert_eq!(posts(&mock.requests(), "/identity/token").len(), 1);
    assert_eq!(posts(&mock.requests(), "/text/chat").len(), 8);
}

#[tokio::test]
async fn unauthorized_drops_token_and_retries_once() {
    let mock = MockTransport::new();
    mock.route(Method::Post, "/identity/token", iam("tok-1", 3600));
    mock.route(Method::Post, "/identity/token", iam("tok-2", 3600));
    mock.push(MockResponse::json(401, json!({"errors":[{"code":"authentication_token_expired","message":"expired"}],"trace":"t","status_code":401})));
    mock.push(ok_chat("fine"));
    let m = WatsonxChat::new(builder(&mock, "m").build().unwrap());
    assert_eq!(m.generate(req("x"), &ctx()).await.unwrap().message.text(), "fine");
    let chats = posts(&mock.requests(), "/text/chat").into_iter().map(|r| r.header_value("authorization").unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(chats, vec!["Bearer tok-1", "Bearer tok-2"]);
}

#[tokio::test]
async fn iam_failure_redacts_api_key() {
    let mock = MockTransport::new();
    mock.push(MockResponse::json(400, json!({"errorCode":"BXNIM0415E","errorMessage":"Provided API key ibm-key could not be found."})));
    let m = WatsonxChat::new(builder(&mock, "m").build().unwrap());
    let e = m.generate(req("x"), &ctx()).await.unwrap_err();
    assert!(!e.to_string().contains("ibm-key"));
    assert!(e.to_string().contains("could not be found"));
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn tools_choice_and_tool_loop() {
    let mock = MockTransport::new();
    mock.route_always(Method::Post, "/identity/token", iam("t", 3600));
    mock.push(MockResponse::json(
        200,
        json!({"id":"c","choices":[{"index":0,"message":{"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}),
    ));
    mock.push(ok_chat("sunny"));
    let m = WatsonxChat::new(builder(&mock, "m").build().unwrap());
    let mut tool = ToolSpec::new("get_weather", "weather", json!({"type":"object","properties":{"city":{"type":"string","additionalProperties":false}},"additionalProperties":false}));
    tool.strict = Some(true);
    let mut r = req("weather?").with_tools(vec![tool.clone()]);
    r.tool_choice = Some(ToolChoice::Required);
    let out = m.generate(r, &ctx()).await.unwrap();
    let b = posts(&mock.requests(), "/text/chat")[0].json_body().unwrap();
    assert_eq!(
        b["tools"],
        json!([{"type":"function","function":{"name":"get_weather","description":"weather","parameters":{"type":"object","properties":{"city":{"type":"string"}}}}}])
    );
    assert_eq!(b["tool_choice_option"], "required");
    assert!(b.get("tool_choice").is_none());
    assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(out.message.tool_calls[0].name, "get_weather");
    assert_eq!(out.message.tool_calls[0].arguments, json!({"city":"Paris"}));

    let result = ToolResult { tool_call_id: "call_1".into(), name: "get_weather".into(), content: "{\"t\":20}".into(), is_error: false };
    let mut r2 = GenerationRequest::new(vec![Message::user("weather?"), out.message.clone(), Message::tool(&result)]).with_tools(vec![tool]);
    r2.tool_choice = Some(ToolChoice::Tool("get_weather".into()));
    m.generate(r2, &ctx()).await.unwrap();
    let b = posts(&mock.requests(), "/text/chat")[1].json_body().unwrap();
    assert_eq!(b["tool_choice"], json!({"type":"function","function":{"name":"get_weather"}}));
    assert!(b.get("tool_choice_option").is_none());
    assert_eq!(
        b["messages"],
        json!([
            {"role":"user","content":"weather?"},
            {"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}"}}]},
            {"role":"tool","tool_call_id":"call_1","content":"{\"t\":20}"}
        ])
    );
}

#[tokio::test]
async fn schema_response_format_and_unknown_tool_choice() {
    let mock = MockTransport::new();
    mock.push(ok_chat("{}"));
    let m = WatsonxChat::new(builder(&mock, "m").token("t").build().unwrap());
    let r = req("x").with_schema("out", json!({"type":"object"}));
    m.generate(r, &ctx()).await.unwrap();
    assert_eq!(mock.last_request().unwrap().json_body().unwrap()["response_format"], json!({"type":"json_schema","json_schema":{"name":"out","schema":{"type":"object"}}}));
    let mut bad = req("x").with_tools(vec![ToolSpec::new("f", "d", json!({"type":"object"}))]);
    bad.tool_choice = Some(ToolChoice::Tool("nope".into()));
    assert!(matches!(m.generate(bad, &ctx()).await, Err(NexuraError::Validation(_))));
}

#[tokio::test]
async fn deployment_model_uses_deployment_path_and_no_scope() {
    let mock = MockTransport::new();
    mock.push(ok_chat("x"));
    mock.push(MockResponse::sse(&[(None, r#"{"choices":[{"delta":{"content":"a"}}]}"#), (None, r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#)]));
    let cfg = WatsonxConfig::builder("deployment/dep-123").no_env().base_url(BASE).token("t").transport(mock.clone().arc()).build().unwrap();
    let m = WatsonxChat::new(cfg);
    m.generate(req("x"), &ctx()).await.unwrap();
    let r = &mock.requests()[0];
    assert_eq!(r.url, "https://us-south.test/ml/v1/deployments/dep-123/text/chat?version=2024-03-13");
    let b = r.json_body().unwrap();
    assert!(b.get("model_id").is_none() && b.get("project_id").is_none() && b.get("space_id").is_none());
    collect_stream(m.stream(req("x"), &ctx()).await.unwrap()).await.unwrap();
    assert_eq!(mock.last_request().unwrap().url, "https://us-south.test/ml/v1/deployments/dep-123/text/chat_stream?version=2024-03-13");
}

#[tokio::test]
async fn stream_text_tool_calls_and_usage() {
    let mock = MockTransport::new();
    mock.push(MockResponse::sse(&[
        (Some("message"), r#"{"id":"s1","model_id":"ibm/granite","choices":[{"index":0,"delta":{"role":"assistant","content":"Hel"}}]}"#),
        (Some("message"), r#"{"id":"s1","choices":[{"index":0,"delta":{"content":"lo"}}]}"#),
        (Some("message"), r#"{"id":"s1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_9","type":"function","function":{"name":"f","arguments":"{\"a\":"}}]}}]}"#),
        (Some("message"), r#"{"id":"s1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]},"finish_reason":"tool_calls"}]}"#),
        (Some("message"), r#"{"id":"s1","choices":[],"usage":{"prompt_tokens":4,"completion_tokens":3,"total_tokens":7}}"#),
    ]));
    let m = WatsonxChat::new(builder(&mock, "m").token("t").build().unwrap());
    let s = m.stream(req("x"), &ctx()).await.unwrap();
    let r = collect_stream(s).await.unwrap();
    assert_eq!(r.message.text(), "Hello");
    assert_eq!(r.message.tool_calls[0].id, "call_9");
    assert_eq!(r.message.tool_calls[0].arguments, json!({"a":1}));
    assert_eq!(r.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(r.usage.unwrap().total_tokens, Some(7));
    assert_eq!(r.response_id.as_deref(), Some("s1"));
    let http = mock.last_request().unwrap();
    assert_eq!(http.url, "https://us-south.test/ml/v1/text/chat_stream?version=2024-03-13");
    assert_eq!(http.header_value("accept"), Some("text/event-stream"));
    assert_eq!(http.json_body().unwrap()["project_id"], "proj-1");
}

#[tokio::test]
async fn truncated_stream_is_an_error_but_done_marker_is_fine() {
    let mock = MockTransport::new();
    mock.push(MockResponse::sse(&[(None, r#"{"choices":[{"delta":{"content":"a"}}]}"#)]));
    mock.push(MockResponse::sse(&[(None, r#"{"choices":[{"delta":{"content":"a"}}]}"#), (None, "[DONE]")]));
    let m = WatsonxChat::new(builder(&mock, "m").token("t").build().unwrap());
    assert!(collect_stream(m.stream(req("x"), &ctx()).await.unwrap()).await.is_err());
    let deltas: Vec<_> = m.stream(req("x"), &ctx()).await.unwrap().map(|d| d.unwrap()).collect().await;
    assert!(matches!(deltas.last().unwrap(), StreamDelta::Finish { .. }));
}

#[tokio::test]
async fn embeddings_request_response_and_batching() {
    let mock = MockTransport::new();
    mock.route_always(Method::Post, "/identity/token", iam("t", 3600));
    mock.push(MockResponse::json(200, json!({"model_id":"ibm/slate","results":[{"embedding":[1.0,2.0]},{"embedding":[3.0,4.0]}],"created_at":"x","input_token_count":6})));
    mock.push(MockResponse::json(200, json!({"model_id":"ibm/slate","results":[{"embedding":[5.0,6.0]}],"input_token_count":2})));
    let e = WatsonxEmbeddings::new(builder(&mock, "ibm/slate-125m-english-rtrvr").build().unwrap()).with_batch_size(2).with_truncate_input_tokens(128);
    let texts: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
    let r = e.embed(&texts, EmbedPurpose::Query, &ctx()).await.unwrap();
    assert_eq!(r.vectors, vec![vec![1.0, 2.0], vec![3.0, 4.0], vec![5.0, 6.0]]);
    assert_eq!(r.usage.unwrap().prompt_tokens, Some(8));
    let reqs = mock.requests();
    let embs = posts(&reqs, "/text/embeddings");
    assert_eq!(embs[0].url, "https://us-south.test/ml/v1/text/embeddings?version=2024-03-13");
    assert_eq!(embs[0].header_value("authorization"), Some("Bearer t"));
    assert_eq!(
        embs[0].json_body().unwrap(),
        json!({"model_id":"ibm/slate-125m-english-rtrvr","project_id":"proj-1","inputs":["a","b"],"parameters":{"truncate_input_tokens":128}})
    );
    assert_eq!(embs[1].json_body().unwrap()["inputs"], json!(["c"]));
}

#[tokio::test]
async fn error_mapping() {
    let mock = MockTransport::new();
    mock.push(MockResponse::json(429, json!({"errors":[{"code":"too_many_requests","message":"slow"}]})).with_header("retry-after", "8"));
    mock.push(MockResponse::json(500, json!({"errors":[{"code":"internal","message":"boom bearer-secret"}]})));
    mock.push(MockResponse::json(400, json!({"errors":[{"code":"invalid_request_entity","message":"bad model"}],"status_code":400})));
    let m = WatsonxChat::new(builder(&mock, "m").token("bearer-secret").build().unwrap());
    let e = m.generate(req("x"), &ctx()).await.unwrap_err();
    assert_eq!(e.retry_after(), Some(Duration::from_secs(8)));
    assert!(e.is_retryable());
    let e = m.generate(req("x"), &ctx()).await.unwrap_err();
    assert!(matches!(e, NexuraError::ProviderServer { status: 500, .. }));
    assert!(!e.to_string().contains("bearer-secret"));
    match m.generate(req("x"), &ctx()).await.unwrap_err() {
        NexuraError::ProviderClient { status: 400, code, .. } => assert_eq!(code.as_deref(), Some("invalid_request_entity")),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn attachments_images_and_cancellation() {
    let mock = MockTransport::new();
    mock.push(ok_chat("x"));
    let m = WatsonxChat::new(builder(&mock, "m").token("t").build().unwrap());
    let msg = Message::user("look").with_attachment(nexura_core::Attachment::base64("image/png", "AAAA"));
    m.generate(GenerationRequest::new(vec![msg]), &ctx()).await.unwrap();
    let b: Value = mock.last_request().unwrap().json_body().unwrap();
    assert_eq!(b["messages"][0]["content"], json!([{"type":"text","text":"look"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}]));
    let c = ctx();
    c.cancel.cancel();
    assert!(matches!(m.generate(req("x"), &c).await, Err(NexuraError::Cancelled)));
}

// ---- bounded embedding concurrency -----------------------------------------------------------

/// Serves scripted responses in request order (via an inner [`MockTransport`]), then sleeps less
/// for every later request so later batches finish first; records the peak number in flight.
#[derive(Default)]
struct DelayedTransport {
    inner: MockTransport,
    issued: std::sync::atomic::AtomicU64,
    in_flight: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl nexura_core::http::HttpTransport for DelayedTransport {
    async fn send(&self, req: nexura_core::http::HttpRequest) -> nexura_core::error::Result<nexura_core::http::HttpResponse> {
        use std::sync::atomic::Ordering::SeqCst;
        let n = self.issued.fetch_add(1, SeqCst);
        let resp = self.inner.send(req).await;
        let now = self.in_flight.fetch_add(1, SeqCst) + 1;
        self.peak.fetch_max(now, SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(80u64.saturating_sub(n * 10))).await;
        self.in_flight.fetch_sub(1, SeqCst);
        resp
    }
}

fn delayed() -> std::sync::Arc<DelayedTransport> {
    let dt = std::sync::Arc::new(DelayedTransport::default());
    dt.inner.route_always(Method::Post, "/identity/token", iam("t", 3600));
    dt
}

fn embed_texts(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("t{i}")).collect()
}

#[tokio::test]
async fn embed_batches_run_concurrently_in_input_order() {
    let dt = delayed();
    for i in 0..5 {
        dt.inner.push(MockResponse::json(200, json!({"results": [{"embedding": [i as f64]}]})));
    }
    let e = WatsonxEmbeddings::new(builder(&dt.inner, "m").transport(dt.clone()).build().unwrap()).with_batch_size(1);
    let r = e.embed(&embed_texts(5), EmbedPurpose::Document, &ctx()).await.unwrap();
    assert_eq!(r.vectors, (0..5).map(|i| vec![i as f32]).collect::<Vec<_>>());
    let sent: Vec<_> = dt.inner.requests().into_iter().filter(|q| q.url.contains("/text/embeddings")).collect();
    assert_eq!(sent.len(), 5);
    assert_eq!(dt.inner.requests().iter().filter(|q| q.url.contains("/identity/token")).count(), 1, "one IAM exchange shared by all batches");
    assert_eq!(dt.peak.load(std::sync::atomic::Ordering::SeqCst), 4);
}

#[tokio::test]
async fn embed_max_concurrency_one_is_sequential() {
    let dt = delayed();
    for i in 0..3 {
        dt.inner.push(MockResponse::json(200, json!({"results": [{"embedding": [i as f64]}]})));
    }
    let e = WatsonxEmbeddings::new(builder(&dt.inner, "m").transport(dt.clone()).build().unwrap()).with_batch_size(1).with_max_concurrency(1);
    let r = e.embed(&embed_texts(3), EmbedPurpose::Document, &ctx()).await.unwrap();
    assert_eq!(r.vectors, vec![vec![0.0], vec![1.0], vec![2.0]]);
    assert_eq!(dt.peak.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn embed_first_failing_batch_in_input_order_wins() {
    let dt = delayed();
    // batch 3 (500) finishes before batch 1 (429); the earlier batch's error is returned
    for (i, status) in [200u16, 429, 200, 500].into_iter().enumerate() {
        dt.inner.push(if status == 200 { MockResponse::json(200, json!({"results": [{"embedding": [i as f64]}]})) } else { MockResponse::json(status, json!({"message": "failed"})) });
    }
    let e = WatsonxEmbeddings::new(builder(&dt.inner, "m").transport(dt.clone()).build().unwrap()).with_batch_size(1);
    let err = e.embed(&embed_texts(4), EmbedPurpose::Document, &ctx()).await.unwrap_err();
    assert!(matches!(err, NexuraError::ProviderRateLimited { .. }), "{err:?}");
}

/// IAM exchanges come from `iam` (scripted `tok-1`, `tok-2`, ...). Embedding calls with `tok-1` wait
/// until all four batches carry it, then get their 401s 30 ms apart, so the later 401s land after the
/// first batch already refreshed the token; calls with any other token succeed.
struct ExpiredOnce {
    iam: MockTransport,
    unauthorized: MockTransport,
    ok: MockTransport,
    gate: tokio::sync::Barrier,
    rejected: std::sync::atomic::AtomicU64,
    embed_auth: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl HttpTransport for ExpiredOnce {
    async fn send(&self, req: HttpRequest) -> nexura_core::Result<HttpResponse> {
        if req.url.contains("/identity/token") {
            return self.iam.send(req).await;
        }
        let auth = req.header_value("authorization").unwrap_or_default().to_owned();
        self.embed_auth.lock().unwrap().push(auth.clone());
        if auth == "Bearer tok-1" {
            self.gate.wait().await;
            let n = self.rejected.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(n * 30)).await;
            return self.unauthorized.send(req).await;
        }
        self.ok.send(req).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_unauthorized_batches_refresh_the_token_once() {
    let t = Arc::new(ExpiredOnce {
        iam: MockTransport::new(),
        unauthorized: MockTransport::new(),
        ok: MockTransport::new(),
        gate: tokio::sync::Barrier::new(4),
        rejected: Default::default(),
        embed_auth: Default::default(),
    });
    for tok in ["tok-1", "tok-2", "tok-3", "tok-4", "tok-5"] {
        t.iam.route(Method::Post, "/identity/token", iam(tok, 3600));
    }
    t.unauthorized.route_always(Method::Post, "/text/embeddings", MockResponse::json(401, json!({"errors":[{"code":"authentication_token_expired","message":"expired"}],"status_code":401})));
    t.ok.route_always(Method::Post, "/text/embeddings", MockResponse::json(200, json!({"results": [{"embedding": [0.5]}]})));
    let e = WatsonxEmbeddings::new(builder(&t.iam, "m").transport(t.clone()).build().unwrap()).with_batch_size(1).with_max_concurrency(4);
    let r = e.embed(&embed_texts(4), EmbedPurpose::Document, &ctx()).await.unwrap();
    assert_eq!(r.vectors, vec![vec![0.5f32]; 4]);
    // the first exchange plus exactly one refresh, however many batches saw the 401
    assert_eq!(t.iam.requests().len(), 2, "IAM exchanges");
    let mut auths = t.embed_auth.lock().unwrap().clone();
    auths.sort();
    assert_eq!(auths, [["Bearer tok-1"; 4], ["Bearer tok-2"; 4]].concat());
}
