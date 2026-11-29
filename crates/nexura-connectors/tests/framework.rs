//! Framework behaviour: manifest, tools, approval, credentials, SSRF, HTTP limits and retries.
mod common;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::*;
use nexura_connectors::security::StaticResolver;
use nexura_connectors::{as_tools, build_manifest, http_connectors, AirtableConnector, ConnectorConfig, EffectClass, GitHubConnector, Outcome, SlackConnector};
use nexura_core::error::{NexuraError, Result as CoreResult};
use nexura_core::http::{HttpRequest, HttpResponse, HttpTransport, Method, MockResponse};
use nexura_core::tool::{ToolContext, ToolEffect};
use serde_json::{json, Value};

// ---- manifest -------------------------------------------------------------------------------------

#[test]
fn manifest_matches_the_python_builder() {
    let m = build_manifest(&SlackConnector::new());
    assert_eq!(m["module_id"], "nexura.connectors.slack");
    assert_eq!((m["version"].clone(), m["kind"].clone(), m["schema_version"].clone()), (json!("1.0.0"), json!("integration"), json!(1)));
    assert_eq!(m["input_schema"]["properties"]["operation"]["enum"], json!(["list_channels", "post_message", "read_history"]));
    assert_eq!(m["input_schema"]["required"], json!(["operation"]));
    assert_eq!(m["input_schema"]["properties"]["approved"], json!({"type": "boolean"}));
    assert_eq!(m["output_schema"]["required"], json!(["operation", "write"]));
    assert_eq!(m["effect_policy"], "non_idempotent_write");
    assert_eq!(m["write_operations"], json!(["post_message"]));
    assert_eq!(m["capabilities"], json!({"network": true, "streaming": false, "reads": true, "writes": true, "requires_approval": true}));
    assert_eq!((m["timeout_seconds"].clone(), m["output_limit_bytes"].clone()), (json!(30.0), json!(10_000_000)));
    assert_eq!(m["verification_status"], "mock_verified");
    assert_eq!(m["required_credential_types"], json!(["slack_bot_token"]));
    assert_eq!(m["config_schema"]["properties"]["timeout_seconds"], json!({"type": "number", "minimum": 0.1, "maximum": 120}));
    assert_eq!(m["config_schema"]["properties"]["max_retries"]["maximum"], 3);
    assert_eq!(m["config_schema"]["properties"]["max_pages"]["maximum"], 10);
    assert!(m["description"].as_str().unwrap().contains("Operations: post_message (write), list_channels (read), read_history (read). Writes need a human approval"));
    assert_eq!(m["display"]["group"], "connectors");
    assert_eq!(m["display"]["examples"][0], json!({"operation": "post_message", "write": true, "effect_class": "non_idempotent"}));
    // optional credential: webhook lists no required credential types
    let w = build_manifest(&nexura_connectors::WebhookConnector::new());
    assert_eq!(w["required_credential_types"], json!([]));
}

#[test]
fn every_connector_declares_ops_with_params_schema() {
    let all = http_connectors();
    assert_eq!(all.len(), 11);
    let mut total_writes = 0;
    for c in &all {
        assert!(c.module_id().starts_with("nexura.connectors."));
        let m = build_manifest(c.as_ref());
        assert_eq!(m["write_operations"].as_array().unwrap().len(), c.ops().iter().filter(|o| o.write).count());
        for op in c.ops() {
            let s = op.params.json_schema();
            assert_eq!(s["additionalProperties"], false, "{}.{}", c.module_id(), op.name);
            if op.write {
                total_writes += 1;
                assert_ne!(op.effect, EffectClass::Pure);
            } else {
                assert_eq!(op.effect, EffectClass::Pure);
            }
        }
    }
    assert_eq!(total_writes, 17);
}

// ---- tools --------------------------------------------------------------------------------------------

fn tool_ctx(approved: bool) -> ToolContext {
    ToolContext { approval_granted: approved, tool_call_id: Some("call_1".into()), ..Default::default() }
}

#[tokio::test]
async fn write_tools_require_approval_and_carry_effect_classes() {
    let h = harness("slack_bot_token", "xoxb-secret-token-123456");
    let tools = as_tools(Arc::new(SlackConnector::new()), h.env.clone(), cfg());
    let by: std::collections::HashMap<String, _> = tools.iter().map(|t| (t.name(), t.clone())).collect();
    assert_eq!(by.len(), 3);
    let post = &by["slack_post_message"];
    assert!(post.requires_approval());
    assert_eq!(post.effect(), ToolEffect::NonIdempotent);
    assert!(post.side_effecting());
    assert!(!by["slack_list_channels"].requires_approval());
    assert_eq!(by["slack_list_channels"].effect(), ToolEffect::Pure);
    let spec = post.spec();
    assert_eq!(spec.parameters["properties"]["text"]["maxLength"], 4000);
    assert_eq!(spec.parameters["required"], json!(["channel", "text"]));
    assert!(spec.description.contains("requires approval"));
    // the credential reference is bound at construction and not part of the model-visible schema
    assert!(spec.parameters["properties"].get("credential_ref").is_none());
    assert!(spec.parameters["properties"].get("base_url").is_none());

    // calling without an approval grant is refused inside the tool, before any HTTP
    let err = post.call(json!({"channel": "C1", "text": "x"}), &tool_ctx(false)).await.unwrap_err();
    match err {
        NexuraError::ToolExecution { message, .. } => assert!(message.starts_with("APPROVAL_REQUIRED"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert!(h.mock.requests().is_empty());

    h.mock.push(MockResponse::json(200, json!({"ok": true, "channel": "C1", "ts": "1.1"})));
    let out = post.call(json!({"channel": "C1", "text": "x"}), &tool_ctx(true)).await.unwrap();
    assert!(!out.is_error);
    assert_eq!(out.value.unwrap()["data"]["ts"], "1.1");
    let key1 = h.mock.last_request().unwrap().header_value("idempotency-key").unwrap().to_string();
    assert_eq!(key1.len(), 64);
    // same call id -> same key (a crash replay is deduplicated); different call id -> different key
    h.mock.push(MockResponse::json(200, json!({"ok": true, "channel": "C1", "ts": "1.2"})));
    post.call(json!({"channel": "C1", "text": "x"}), &tool_ctx(true)).await.unwrap();
    assert_eq!(h.mock.last_request().unwrap().header_value("idempotency-key").unwrap(), key1);
    h.mock.push(MockResponse::json(200, json!({"ok": true})));
    let mut other = tool_ctx(true);
    other.tool_call_id = Some("call_2".into());
    post.call(json!({"channel": "C1", "text": "x"}), &other).await.unwrap();
    assert_ne!(h.mock.last_request().unwrap().header_value("idempotency-key").unwrap(), key1);
}

#[tokio::test]
async fn tool_failures_and_indeterminate_effects_are_mapped() {
    let h = harness("slack_bot_token", "xoxb-secret-token-123456");
    let tools = as_tools(Arc::new(SlackConnector::new()), h.env.clone(), cfg());
    let post = tools.iter().find(|t| t.name() == "slack_post_message").unwrap();
    // invalid params -> error output the model can read and fix
    let out = post.call(json!({"channel": "C1"}), &tool_ctx(true)).await.unwrap();
    assert!(out.is_error);
    assert!(out.content.starts_with("INVALID_PARAMS:"), "{}", out.content);
    assert_eq!(out.value.unwrap()["code"], "INVALID_PARAMS");
    // write with an unknown outcome -> Err so the engine can pause (effect_unknown)
    h.mock.push(MockResponse::text(500, "x"));
    let err = post.call(json!({"channel": "C1", "text": "x"}), &tool_ctx(true)).await.unwrap_err();
    assert!(err.to_string().contains("INDETERMINATE_EFFECT"), "{err}");
    // reads on the same connector are plain tool outputs
    let list = tools.iter().find(|t| t.name() == "slack_list_channels").unwrap();
    h.mock.push(MockResponse::json(200, json!({"ok": true, "channels": [{"id": "C1"}]})));
    let out = list.call(json!({}), &tool_ctx(false)).await.unwrap();
    assert!(out.content.contains("C1"));
}

#[tokio::test]
async fn model_arguments_cannot_reach_config() {
    let h = harness("github_token", "ghp_abcdefghijklmnopqrstuvwxyz0123456789");
    let tools = as_tools(Arc::new(GitHubConnector::new()), h.env.clone(), cfg());
    let get = tools.iter().find(|t| t.name() == "github_get_repo").unwrap();
    for extra in [json!({"owner": "o", "repo": "r", "base_url": "https://evil.example"}), json!({"owner": "o", "repo": "r", "credential_ref": "other"}), json!({"owner": "o", "repo": "r", "allowed_hosts": ["evil.example"]})] {
        let out = get.call(extra, &tool_ctx(false)).await.unwrap();
        assert!(out.is_error && out.content.starts_with("INVALID_PARAMS"), "{}", out.content);
    }
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn exec_context_hosts_extend_the_operator_allow_list() {
    let h = harness("jira_basic", "a@b.c:token-abc");
    let c = cfg().base_url("https://ctx.atlassian.net");
    let tools = as_tools(Arc::new(nexura_connectors::JiraConnector::new()), h.env.clone(), c);
    let get = tools.iter().find(|t| t.name() == "jira_get_issue").unwrap();
    let out = get.call(json!({"key": "AB-1"}), &tool_ctx(false)).await.unwrap();
    assert!(out.is_error && out.content.starts_with("SSRF_BLOCKED"));
    let mut ctx = tool_ctx(false);
    ctx.exec.metadata.insert("connector_allowed_hosts".into(), json!(["ctx.atlassian.net"]));
    h.mock.push(MockResponse::json(200, json!({"key": "AB-1"})));
    let out = get.call(json!({"key": "AB-1"}), &ctx).await.unwrap();
    assert!(!out.is_error, "{}", out.content);
}

// ---- credentials ---------------------------------------------------------------------------------------

#[tokio::test]
async fn credential_reference_rules() {
    let h = harness("slack_bot_token", "xoxb-secret-token-123456");
    let s = SlackConnector::new();
    let p = json!({"channel": "C1", "text": "x"});
    for r in ["xoxb-literal-token-1", "ghp_literaltoken", "has space", "-lead", "", "sk-abc"] {
        let c = ConnectorConfig::with_ref(r);
        let (code, _) = fail_code(run(&h, &s, &c, "post_message", p.clone(), true).await);
        assert_eq!(code, "MISSING_CREDENTIAL", "{r:?}");
    }
    let (code, _) = fail_code(run(&h, &s, &ConnectorConfig::default(), "post_message", p.clone(), true).await);
    assert_eq!(code, "MISSING_CREDENTIAL");
    let (code, msg) = fail_code(run(&h, &s, &ConnectorConfig::with_ref("nope"), "post_message", p.clone(), true).await);
    assert_eq!((code.as_str(), msg.contains("did not resolve")), ("MISSING_CREDENTIAL", true));
    // wrong stored type
    let wrong = harness("github_token", "ghp_abcdefghijklmnopqrstuvwxyz0123456789");
    let (code, msg) = fail_code(run(&wrong, &s, &cfg(), "post_message", p, true).await);
    assert_eq!(code, "MISSING_CREDENTIAL");
    assert!(msg.contains("has type 'github_token' but this connector needs 'slack_bot_token'"), "{msg}");
    assert!(h.mock.requests().is_empty() && wrong.mock.requests().is_empty());
}

// ---- SSRF -----------------------------------------------------------------------------------------------

#[tokio::test]
async fn base_url_must_be_default_host_or_operator_allowed() {
    let h = harness("airtable_token", "patABCDEF.123456");
    let a = AirtableConnector::new();
    let p = json!({"base_id": "a", "table": "t", "record_id": "r"});
    for url in ["https://evil.example/v0", "https://127.0.0.1/v0", "https://169.254.169.254/v0", "http://api.airtable.com/v0"] {
        let c = cfg().base_url(url);
        let (code, _) = fail_code(run(&h, &a, &c, "get_record", p.clone(), false).await);
        assert_eq!(code, "SSRF_BLOCKED", "{url}");
    }
    // the connector's own host with a different path is fine
    h.mock.push(MockResponse::json(200, json!({"id": "r"})));
    ok(run(&h, &a, &cfg().base_url("https://api.airtable.com/v0"), "get_record", p.clone(), false).await);
    // an operator allow-list admits an internal gateway, but not metadata addresses
    let h2 = harness_with("airtable_token", "patABCDEF.123456", &["gw.corp.example", "169.254.169.254"]);
    h2.mock.push(MockResponse::json(200, json!({"id": "r"})));
    ok(run(&h2, &a, &cfg().base_url("https://gw.corp.example/v0"), "get_record", p.clone(), false).await);
    let (code, _) = fail_code(run(&h2, &a, &cfg().base_url("https://169.254.169.254/v0"), "get_record", p, false).await);
    assert_eq!(code, "SSRF_BLOCKED");
}

#[tokio::test]
async fn injected_resolver_blocks_dns_rebinding_to_private_addresses() {
    let resolver = StaticResolver::new().with("api.airtable.com", &["10.0.0.7"]);
    let h = harness("airtable_token", "patABCDEF.123456");
    let env = h.env.clone().with_resolver(Arc::new(resolver));
    let out = nexura_connectors::invoke(&AirtableConnector::new(), &env, &cfg(), &ctx(false), &json!({"operation": "get_record", "params": {"base_id": "a", "table": "t", "record_id": "r"}})).await;
    let (code, msg) = fail_code(out);
    assert_eq!(code, "SSRF_BLOCKED");
    assert!(msg.contains("private or loopback"), "{msg}");
    assert!(h.mock.requests().is_empty(), "nothing is sent to a host that resolves privately");
}

#[tokio::test]
async fn operator_env_allow_list_is_honoured() {
    // unique host name so parallel tests are unaffected by the process-wide variable
    // SAFETY: only this test touches this variable name.
    unsafe { std::env::set_var("NEXURA_CONNECTOR_ALLOWED_HOSTS", "envgw.corp.example, other.example") };
    let h = harness("airtable_token", "patABCDEF.123456");
    h.mock.push(MockResponse::json(200, json!({"id": "r"})));
    ok(run(&h, &AirtableConnector::new(), &cfg().base_url("https://envgw.corp.example/v0"), "get_record", json!({"base_id": "a", "table": "t", "record_id": "r"}), false).await);
    unsafe { std::env::remove_var("NEXURA_CONNECTOR_ALLOWED_HOSTS") };
}

#[tokio::test]
async fn credentials_are_not_sent_to_another_origin() {
    // Link-style absolute URLs are checked against the base origin by the HTTP layer
    let h = harness("github_token", "ghp_abcdefghijklmnopqrstuvwxyz0123456789");
    h.mock.push(MockResponse::json(200, json!([])).with_header("link", r#"<https://evil.example/repos/o/r/issues?page=2>; rel="next""#));
    let (code, _) = fail_code(run(&h, &GitHubConnector::new(), &cfg(), "list_issues", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(code, "SSRF_BLOCKED");
    assert_eq!(h.mock.requests().len(), 1);
}

// ---- HTTP limits & retries -------------------------------------------------------------------------------

fn at_params() -> Value {
    json!({"base_id": "a", "table": "t", "record_id": "r"})
}

#[tokio::test]
async fn redirects_are_refused_not_followed() {
    let h = harness("airtable_token", "patABCDEF.123456");
    h.mock.push(MockResponse::text(302, "").with_header("location", "https://evil.example/"));
    let (code, msg) = fail_code(run(&h, &AirtableConnector::new(), &cfg(), "get_record", at_params(), false).await);
    assert_eq!(code, "UPSTREAM_ERROR");
    assert!(msg.contains("redirect (302) refused"));
    assert_eq!(h.mock.requests().len(), 1);
}

#[tokio::test]
async fn reads_retry_5xx_up_to_max_retries_with_capped_retry_after() {
    let h = harness("airtable_token", "patABCDEF.123456");
    for _ in 0..3 {
        h.mock.push(MockResponse::text(503, "down").with_header("retry-after", "100"));
    }
    let (code, msg) = fail_code(run(&h, &AirtableConnector::new(), &cfg(), "get_record", at_params(), false).await);
    assert_eq!(code, "UPSTREAM_ERROR");
    assert!(msg.contains("HTTP 503"));
    assert_eq!(h.mock.requests().len(), 3, "1 + max_retries(2)");
    assert!(h.sleeper.waits().iter().all(|w| *w <= Duration::from_secs(5)), "{:?}", h.sleeper.waits());

    let h = harness("airtable_token", "patABCDEF.123456");
    h.mock.push(MockResponse::text(500, "x"));
    let mut c = cfg();
    c.max_retries = Some(0);
    fail_code(run(&h, &AirtableConnector::new(), &c, "get_record", at_params(), false).await);
    assert_eq!(h.mock.requests().len(), 1);
    // max_retries is clamped to 3
    let h = harness("airtable_token", "patABCDEF.123456");
    for _ in 0..10 {
        h.mock.push(MockResponse::text(500, "x"));
    }
    c.max_retries = Some(99);
    fail_code(run(&h, &AirtableConnector::new(), &c, "get_record", at_params(), false).await);
    assert_eq!(h.mock.requests().len(), 4);
}

#[tokio::test]
async fn airtable_write_5xx_is_a_plain_upstream_error_and_never_retried() {
    let h = harness("airtable_token", "patABCDEF.123456");
    h.mock.push(MockResponse::text(500, "boom"));
    let (code, _) = fail_code(run(&h, &AirtableConnector::new(), &cfg(), "create_records", json!({"base_id": "a", "table": "t", "records": [{"fields": {}}]}), true).await);
    assert_eq!(code, "UPSTREAM_ERROR");
    assert_eq!(h.mock.requests().len(), 1);
}

#[tokio::test]
async fn upstream_429_maps_to_rate_limited() {
    let h = harness("airtable_token", "patABCDEF.123456");
    let mut c = cfg();
    c.max_retries = Some(0);
    h.mock.push(MockResponse::text(429, "slow down").with_header("retry-after", "3"));
    match run(&h, &AirtableConnector::new(), &c, "get_record", at_params(), false).await {
        Outcome::Failure { code, retryable, .. } => {
            assert_eq!(code.as_str(), "RATE_LIMITED");
            assert!(retryable);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn caller_supplied_idempotency_key_header_is_not_overwritten() {
    let h = harness("webhook_url", "x");
    h.mock.push(MockResponse::text(200, ""));
    let c = ConnectorConfig::default();
    ok(run(&h, &nexura_connectors::WebhookConnector::new(), &c, "send", json!({"url": "https://hooks.example.com/x", "payload": {}, "headers": {"idempotency-key": "mine"}}), true).await);
    let r = only_request(&h);
    let keys: Vec<_> = r.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("idempotency-key")).collect();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].1, "mine");
}

struct Hang;

#[async_trait]
impl HttpTransport for Hang {
    async fn send(&self, _req: HttpRequest) -> CoreResult<HttpResponse> {
        futures::future::pending().await
    }
}

#[tokio::test]
async fn timeouts_map_to_timeout_for_reads_and_indeterminate_for_writes() {
    let creds = Arc::new(nexura_connectors::StaticCredentials::new().with("cred1", "airtable_token", "patABCDEF.123456"));
    let env = nexura_connectors::ConnectorEnv::new(creds).with_transport(Arc::new(Hang)).with_sleeper(Arc::new(nexura_connectors::env::RecordingSleeper::default()));
    let mut c = cfg();
    c.timeout_seconds = Some(0.1);
    c.max_retries = Some(0);
    let o = nexura_connectors::invoke(&AirtableConnector::new(), &env, &c, &ctx(false), &json!({"operation": "get_record", "params": at_params()})).await;
    let (code, _) = fail_code(o);
    assert_eq!(code, "TIMEOUT");
    let o = nexura_connectors::invoke(&AirtableConnector::new(), &env, &c, &ctx(true), &json!({"operation": "create_records", "params": {"base_id": "a", "table": "t", "records": [{"fields": {}}]}})).await;
    match o {
        Outcome::Indeterminate { message } => assert!(message.contains("write outcome unknown"), "{message}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn response_size_cap_is_enforced_while_streaming_and_hard_capped() {
    let h = harness("airtable_token", "patABCDEF.123456");
    let big = "x".repeat(2_000_001);
    h.mock.push(MockResponse { status: 200, headers: vec![], chunks: vec![big[..1_000_000].to_string().into(), big[1_000_000..].to_string().into()] });
    let (code, _) = fail_code(run(&h, &AirtableConnector::new(), &cfg(), "get_record", at_params(), false).await);
    assert_eq!(code, "RESPONSE_TOO_LARGE");
}

#[tokio::test]
async fn non_json_bodies_are_upstream_errors() {
    let h = harness("airtable_token", "patABCDEF.123456");
    h.mock.push(MockResponse::text(200, "<html>not json</html>"));
    let (code, _) = fail_code(run(&h, &AirtableConnector::new(), &cfg(), "get_record", at_params(), false).await);
    assert_eq!(code, "UPSTREAM_ERROR");
}

#[tokio::test]
async fn token_like_strings_in_outputs_are_scrubbed() {
    let h = harness("airtable_token", "patABCDEF.123456");
    h.mock.push(MockResponse::json(200, json!({"id": "r", "echo": "token patABCDEF.123456 here"})));
    let out = ok(run(&h, &AirtableConnector::new(), &cfg(), "get_record", at_params(), false).await);
    assert!(!out.to_string().contains("patABCDEF.123456"), "{out}");
    let _ = Method::Get;
}

#[tokio::test]
async fn invalid_config_values_are_reported() {
    let h = harness("airtable_token", "patABCDEF.123456");
    let v = ConnectorConfig::from_value(&json!({"timeout_seconds": "fast"}));
    assert_eq!(v.unwrap_err().code.as_str(), "INVALID_CONFIG");
    let c = ConnectorConfig::from_value(&json!({"credential_ref": "cred1", "max_pages": 2, "region": "eu-west-1"})).unwrap();
    assert_eq!((c.max_pages, c.extra_str("region")), (Some(2), Some("eu-west-1")));
    h.mock.push(MockResponse::json(200, json!({"id": "r"})));
    ok(run(&h, &AirtableConnector::new(), &c, "get_record", at_params(), false).await);
}
