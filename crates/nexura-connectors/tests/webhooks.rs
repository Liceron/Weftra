mod common;
use common::*;
use nexura_connectors::{DiscordConnector, Outcome, TeamsConnector, WebhookConnector};
use nexura_core::http::{Method, MockResponse};
use serde_json::json;

const DISCORD: &str = "https://discord.com/api/webhooks/123456789/abcdefghijklmnop-token";
const TEAMS: &str = "https://contoso.webhook.office.com/webhookb2/aaaa-bbbb/IncomingWebhook/ccccdddd/eeee";

#[tokio::test]
async fn generic_webhook_with_url_param_strips_auth_headers_and_sets_idempotency_key() {
    let h = harness("webhook_url", "unused");
    h.mock.push(MockResponse::text(204, ""));
    let cfg = nexura_connectors::ConnectorConfig::default();
    let out = ok(run(
        &h,
        &WebhookConnector::new(),
        &cfg,
        "send",
        json!({"url": "https://hooks.example.com/in/1", "payload": {"a": 1}, "headers": {"X-Trace": "t1", "Authorization": "Bearer evil", "Cookie": "c=1", "Host": "x", "Content-Length": "9"}, "idempotency_key": "caller-key"}),
        true,
    )
    .await);
    assert_eq!(out["data"], json!({"status_code": 204}));
    let r = only_request(&h);
    assert_eq!((r.method, r.url.as_str()), (Method::Post, "https://hooks.example.com/in/1"));
    assert_eq!(r.json_body().unwrap(), json!({"a": 1}));
    assert_eq!(r.header_value("x-trace"), Some("t1"));
    for forbidden in ["authorization", "cookie", "host", "content-length"] {
        assert!(r.header_value(forbidden).is_none(), "{forbidden}");
    }
    assert_eq!(r.header_value("idempotency-key"), Some("caller-key"));
    assert_eq!(r.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("content-type")).count(), 1);
}

#[tokio::test]
async fn generic_webhook_uses_the_step_idempotency_key_and_credential_url() {
    let h = harness("webhook_url", "https://hooks.example.com/secret/abcdefgh12345");
    h.mock.push(MockResponse::text(200, "ok"));
    ok(run(&h, &WebhookConnector::new(), &cfg(), "send", json!({"payload": {"x": true}}), true).await);
    let r = only_request(&h);
    assert_eq!(r.url, "https://hooks.example.com/secret/abcdefgh12345");
    assert_eq!(r.header_value("idempotency-key"), Some("idem-1"));
}

#[tokio::test]
async fn generic_webhook_missing_url_blocked_destinations_and_size() {
    let h = harness("webhook_url", "x");
    let c = nexura_connectors::ConnectorConfig::default();
    let w = WebhookConnector::new();
    assert_eq!(fail_code(run(&h, &w, &c, "send", json!({"payload": {}}), true).await).0, "MISSING_CREDENTIAL");
    for url in ["https://127.0.0.1/hook", "https://169.254.169.254/latest", "http://hooks.example.com/x", "https://10.1.1.1/x", "https://[::1]/x"] {
        assert_eq!(fail_code(run(&h, &w, &c, "send", json!({"url": url, "payload": {}}), true).await).0, "SSRF_BLOCKED", "{url}");
    }
    let big = json!({"blob": "x".repeat(262_200)});
    let (code, msg) = fail_code(run(&h, &w, &c, "send", json!({"url": "https://hooks.example.com/x", "payload": big}), true).await);
    assert_eq!(code, "INVALID_PARAMS");
    assert!(msg.contains("request cap"), "{msg}");
    assert_eq!(fail_code(run(&h, &w, &c, "send", json!({"url": "https://hooks.example.com/x", "payload": {}}), false).await).0, "APPROVAL_REQUIRED");
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn webhook_is_never_retried_and_5xx_is_not_indeterminate_by_default() {
    let h = harness("webhook_url", "x");
    h.mock.push(MockResponse::text(500, "oops"));
    let c = nexura_connectors::ConnectorConfig::default();
    let (code, _) = fail_code(run(&h, &WebhookConnector::new(), &c, "send", json!({"url": "https://hooks.example.com/x", "payload": {}}), true).await);
    assert_eq!(code, "UPSTREAM_ERROR");
    assert_eq!(h.mock.requests().len(), 1);
    // a transport failure during a write is indeterminate
    let h = harness("webhook_url", "x");
    let o = run(&h, &WebhookConnector::new(), &c, "send", json!({"url": "https://hooks.example.com/x", "payload": {}}), true).await;
    assert!(matches!(o, Outcome::Indeterminate { .. }));
}

#[tokio::test]
async fn discord_body_disables_mentions_and_checks_host() {
    let h = harness("discord_webhook_url", DISCORD);
    h.mock.push(MockResponse::text(204, ""));
    ok(run(&h, &DiscordConnector::new(), &cfg(), "send_message", json!({"content": "hi @everyone", "username": "bot"}), true).await);
    let r = only_request(&h);
    assert_eq!(r.url, DISCORD);
    assert_eq!(r.json_body().unwrap(), json!({"content": "hi @everyone", "allowed_mentions": {"parse": []}, "username": "bot"}));
    assert_eq!(r.header_value("idempotency-key"), Some("idem-1"));

    let h = harness("discord_webhook_url", "https://evil.example.com/api/webhooks/1/abcdefghijkl");
    let (code, msg) = fail_code(run(&h, &DiscordConnector::new(), &cfg(), "send_message", json!({"content": "x"}), true).await);
    assert_eq!(code, "INVALID_PARAMS");
    assert!(msg.contains("recognised vendor host"));
    // an operator allow-list can admit a proxy host
    let h = harness_with("discord_webhook_url", "https://evil.example.com/api/webhooks/1/abcdefghijkl", &["evil.example.com"]);
    h.mock.push(MockResponse::text(204, ""));
    ok(run(&h, &DiscordConnector::new(), &cfg(), "send_message", json!({"content": "x"}), true).await);
    // limits
    let (code, _) = fail_code(run(&h, &DiscordConnector::new(), &cfg(), "send_message", json!({"content": "x".repeat(2001)}), true).await);
    assert_eq!(code, "INVALID_PARAMS");
}

#[tokio::test]
async fn teams_message_card() {
    let h = harness("teams_webhook_url", TEAMS);
    h.mock.push(MockResponse::text(200, "1"));
    ok(run(&h, &TeamsConnector::new(), &cfg(), "send_message", json!({"text": "deploy done", "title": "CI"}), true).await);
    let r = only_request(&h);
    assert_eq!(r.url, TEAMS);
    assert_eq!(r.json_body().unwrap(), json!({"@type": "MessageCard", "@context": "https://schema.org/extensions", "text": "deploy done", "title": "CI"}));
    let h = harness("teams_webhook_url", "https://example.org/x/abcdefghijkl");
    assert_eq!(fail_code(run(&h, &TeamsConnector::new(), &cfg(), "send_message", json!({"text": "x"}), true).await).0, "INVALID_PARAMS");
}

#[tokio::test]
async fn webhook_secret_url_is_redacted_from_errors() {
    let h = harness("discord_webhook_url", DISCORD);
    h.mock.push(MockResponse::text(400, "bad request for https://discord.com/api/webhooks/123456789/abcdefghijklmnop-token"));
    let (code, msg) = fail_code(run(&h, &DiscordConnector::new(), &cfg(), "send_message", json!({"content": "x"}), true).await);
    assert_eq!(code, "UPSTREAM_ERROR");
    assert!(!msg.contains("abcdefghijklmnop") && !msg.contains("123456789"), "{msg}");
}
