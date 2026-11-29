mod common;
use common::*;
use nexura_connectors::SlackConnector;
use nexura_core::http::{Method, MockResponse};
use serde_json::json;

fn h() -> H {
    harness("slack_bot_token", "xoxb-secret-token-123456")
}

#[tokio::test]
async fn post_message_exact_request() {
    let h = h();
    h.mock.push(MockResponse::json(200, json!({"ok": true, "channel": "C1", "ts": "1.2"})));
    let out = ok(run(&h, &SlackConnector::new(), &cfg(), "post_message", json!({"channel": "C1", "text": "hi", "thread_ts": "9.9"}), true).await);
    assert_eq!(out["data"], json!({"channel": "C1", "ts": "1.2"}));
    assert_eq!(out["operation"], "post_message");
    assert_eq!(out["write"], true);
    let r = only_request(&h);
    assert_eq!(r.method, Method::Post);
    assert_eq!(r.url, "https://slack.com/api/chat.postMessage");
    assert_eq!(r.header_value("authorization"), Some("Bearer xoxb-secret-token-123456"));
    assert_eq!(r.header_value("idempotency-key"), Some("idem-1"));
    assert_eq!(r.header_value("content-type"), Some("application/json"));
    let b = r.json_body().unwrap();
    assert_eq!(b["channel"], "C1");
    assert_eq!(b["text"], "hi");
    assert_eq!(b["thread_ts"], "9.9");
    // client_msg_id is a UUIDv5 derived from the idempotency key (stable across replays)
    let id = b["client_msg_id"].as_str().unwrap();
    assert_eq!(id, uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, b"idem-1").to_string());
}

#[tokio::test]
async fn write_requires_approval_and_params_validate_first() {
    let h = h();
    let c = SlackConnector::new();
    let (code, msg) = fail_code(run(&h, &c, &cfg(), "post_message", json!({"channel": "C1", "text": "hi"}), false).await);
    assert_eq!(code, "APPROVAL_REQUIRED");
    assert!(msg.contains("'approved' input grants nothing"));
    assert!(h.mock.requests().is_empty());
    // an `approved` field in params is not a way around it (and is rejected as unknown)
    let (code, _) = fail_code(run(&h, &c, &cfg(), "post_message", json!({"channel": "C1", "text": "hi", "approved": true}), false).await);
    assert_eq!(code, "INVALID_PARAMS");
    let (code, msg) = fail_code(run(&h, &c, &cfg(), "post_message", json!({"channel": "C".repeat(65), "text": ""}), true).await);
    assert_eq!(code, "INVALID_PARAMS");
    assert!(msg.contains("channel: String should have at most 64") && msg.contains("text: String should have at least 1"), "{msg}");
    let (code, _) = fail_code(run(&h, &c, &cfg(), "nope", json!({}), true).await);
    assert_eq!(code, "INVALID_PARAMS");
}

#[tokio::test]
async fn slack_ok_false_maps_to_codes() {
    for (err, code) in [("invalid_auth", "AUTH_FAILED"), ("channel_not_found", "UPSTREAM_ERROR"), ("weird", "UPSTREAM_ERROR")] {
        let h = h();
        h.mock.push(MockResponse::json(200, json!({"ok": false, "error": err})));
        let (c, _) = fail_code(run(&h, &SlackConnector::new(), &cfg(), "post_message", json!({"channel": "C1", "text": "x"}), true).await);
        assert_eq!(c, code, "{err}");
    }
}

#[tokio::test]
async fn ratelimited_on_write_is_not_retried() {
    let h = h();
    h.mock.push(MockResponse::json(200, json!({"ok": false, "error": "ratelimited"})).with_header("retry-after", "7"));
    let o = run(&h, &SlackConnector::new(), &cfg(), "post_message", json!({"channel": "C1", "text": "x"}), true).await;
    match o {
        nexura_connectors::Outcome::Failure { code, retryable, retry_after_seconds, .. } => {
            assert_eq!(code.as_str(), "RATE_LIMITED");
            assert!(retryable);
            assert!(retry_after_seconds.unwrap() >= 7.0);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(h.mock.requests().len(), 1);
}

#[tokio::test]
async fn write_5xx_and_transport_errors_are_indeterminate() {
    let h = h();
    h.mock.push(MockResponse::text(502, "bad gateway"));
    let o = run(&h, &SlackConnector::new(), &cfg(), "post_message", json!({"channel": "C1", "text": "x"}), true).await;
    assert!(matches!(o, nexura_connectors::Outcome::Indeterminate { .. }), "{o:?}");
    assert_eq!(h.mock.requests().len(), 1);
    // no scripted response -> the mock transport errors -> transport failure during a write
    let h2 = self::h();
    let o = run(&h2, &SlackConnector::new(), &cfg(), "post_message", json!({"channel": "C1", "text": "x"}), true).await;
    match o {
        nexura_connectors::Outcome::Indeterminate { message } => assert!(message.contains("write outcome unknown"), "{message}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn list_channels_paginates_with_cursor_and_limit() {
    let h = h();
    h.mock.push(MockResponse::json(200, json!({"ok": true, "channels": [{"id": "C1"}, {"id": "C2"}], "response_metadata": {"next_cursor": "NEXT"}})));
    h.mock.push(MockResponse::json(200, json!({"ok": true, "channels": [{"id": "C3"}], "response_metadata": {"next_cursor": ""}})));
    let out = ok(run(&h, &SlackConnector::new(), &cfg(), "list_channels", json!({"limit": 2}), false).await);
    assert_eq!(out["data"].as_array().unwrap().len(), 3);
    assert_eq!(out["truncated"], false);
    assert!(out.get("next_cursor").is_none());
    let reqs = h.mock.requests();
    assert_eq!(reqs[0].url, "https://slack.com/api/conversations.list?limit=2");
    assert_eq!(reqs[1].url, "https://slack.com/api/conversations.list?limit=2&cursor=NEXT");
    assert_eq!(reqs[0].method, Method::Get);
    assert!(reqs[0].header_value("idempotency-key").is_none());
}

#[tokio::test]
async fn max_pages_truncates_with_native_cursor_and_max_items_gives_resume_cursor() {
    let h = h();
    for i in 0..3 {
        h.mock.push(MockResponse::json(200, json!({"ok": true, "messages": [{"i": i}, {"i": i}], "response_metadata": {"next_cursor": format!("c{i}")}})));
    }
    let mut c = cfg();
    c.max_pages = Some(2);
    let out = ok(run(&h, &SlackConnector::new(), &c, "read_history", json!({"channel": "C1"}), false).await);
    assert_eq!(out["data"].as_array().unwrap().len(), 4);
    assert_eq!(out["truncated"], true);
    assert_eq!(out["next_cursor"], "c1");
    assert_eq!(h.mock.requests().len(), 2);

    // max_items stopping inside a page yields a lossless partial cursor that resumes there
    let h = self::h();
    h.mock.push(MockResponse::json(200, json!({"ok": true, "messages": [{"i": 0}, {"i": 1}, {"i": 2}]})));
    let out = ok(run(&h, &SlackConnector::new(), &cfg(), "read_history", json!({"channel": "C1", "max_items": 2}), false).await);
    assert_eq!(out["data"].as_array().unwrap().len(), 2);
    let cur = out["next_cursor"].as_str().unwrap().to_string();
    assert!(cur.starts_with("nexura-page-v1:"));
    h.mock.push(MockResponse::json(200, json!({"ok": true, "messages": [{"i": 0}, {"i": 1}, {"i": 2}]})));
    let out = ok(run(&h, &SlackConnector::new(), &cfg(), "read_history", json!({"channel": "C1", "cursor": cur}), false).await);
    assert_eq!(out["data"], json!([{"i": 2}]));
}

#[tokio::test]
async fn read_5xx_is_retried_with_retry_after_cap_and_then_succeeds() {
    let h = h();
    h.mock.push(MockResponse::json(200, json!({"ok": false, "error": "ratelimited"})).with_header("retry-after", "2"));
    h.mock.push(MockResponse::json(200, json!({"ok": true, "channels": []})));
    let out = ok(run(&h, &SlackConnector::new(), &cfg(), "list_channels", json!({}), false).await);
    assert_eq!(out["data"], json!([]));
    assert_eq!(h.mock.requests().len(), 2);
    let waits = h.sleeper.waits();
    assert_eq!(waits.len(), 1);
    assert!(waits[0].as_secs_f64() >= 2.0 && waits[0].as_secs_f64() < 3.0, "{waits:?}");
}

#[tokio::test]
async fn secrets_never_leak_in_errors() {
    let h = h();
    h.mock.push(MockResponse::text(400, "boom xoxb-secret-token-123456 and Bearer xoxb-secret-token-123456"));
    let (code, msg) = fail_code(run(&h, &SlackConnector::new(), &cfg(), "post_message", json!({"channel": "C1", "text": "x"}), true).await);
    assert!(code == "UPSTREAM_ERROR" || code == "INDETERMINATE_EFFECT");
    assert!(!msg.contains("xoxb-secret"), "{msg}");
}
