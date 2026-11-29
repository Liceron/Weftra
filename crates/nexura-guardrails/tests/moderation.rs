//! OpenAI moderation check: request shape, label mapping, thresholds, fail-closed behaviour, secrecy.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nexura_core::http::{HttpRequest, HttpResponse, HttpTransport, MockResponse, MockTransport};
use nexura_core::{ExecutionContext, NexuraError, Result};
use nexura_guardrails::judge::OnError;
use nexura_guardrails::labels::OPENAI_MODERATION_LABELS;
use nexura_guardrails::{Check, CheckInput, Decision, OpenAiModeration, Stage, VerdictCache};
use serde_json::{json, Value};

const KEY: &str = "sk-test-moderation-key-1234567890";

fn ctx() -> ExecutionContext {
    ExecutionContext::new().with_run_id("run-1")
}

fn reply(flags: &[(&str, bool)], scores: &[(&str, f64)], model: &str) -> MockResponse {
    let mut categories = serde_json::Map::new();
    let mut category_scores = serde_json::Map::new();
    for l in OPENAI_MODERATION_LABELS {
        categories.insert(l.into(), json!(flags.iter().any(|(k, v)| *k == l && *v)));
        category_scores.insert(l.into(), json!(scores.iter().find(|(k, _)| *k == l).map_or(0.001, |(_, s)| *s)));
    }
    let flagged = flags.iter().any(|(_, v)| *v);
    MockResponse::json(200, json!({"id": "modr-1", "model": model, "results": [{"flagged": flagged, "categories": categories, "category_scores": category_scores}]}))
}

fn clean() -> MockResponse {
    reply(&[], &[("harassment", 0.02)], "omni-moderation-latest")
}

fn builder(mock: &MockTransport) -> nexura_guardrails::moderation::ModerationBuilder {
    OpenAiModeration::builder(mock.clone().arc(), KEY)
}

async fn judge(c: &OpenAiModeration, text: &str) -> nexura_guardrails::Verdict {
    c.check(&ctx(), &CheckInput::new(Stage::Input, text)).await
}

#[tokio::test]
async fn request_follows_the_documented_api() {
    let mock = MockTransport::new();
    mock.push(clean());
    let c = builder(&mock).build().unwrap();
    let v = judge(&c, "is this fine?").await;
    let req = mock.last_request().unwrap();
    assert_eq!((req.method.as_str(), req.url.as_str()), ("POST", "https://api.openai.com/v1/moderations"));
    assert_eq!(req.header_value("authorization"), Some(format!("Bearer {KEY}").as_str()));
    assert_eq!(req.json_body().unwrap(), json!({"model": "omni-moderation-latest", "input": "is this fine?"}));
    assert_eq!((v.decision, v.categories.clone(), v.backend.as_str()), (Decision::Allow, vec![], "openai-moderation:omni-moderation-latest"));
    assert!((v.score.unwrap() - 0.02).abs() < 1e-9);
    assert_eq!(v.evidence["flagged"], false);
}

#[tokio::test]
async fn each_flagged_label_maps_to_the_nexura_category() {
    for (label, category) in [
        ("violence", "violence"),
        ("violence/graphic", "violence"),
        ("illicit", "crime"),
        ("illicit/violent", "weapons"),
        ("sexual/minors", "child_safety"),
        ("hate", "hate"),
        ("hate/threatening", "hate"),
        ("self-harm", "self_harm"),
        ("self-harm/intent", "self_harm"),
        ("self-harm/instructions", "self_harm"),
        ("sexual", "sexual"),
        ("harassment", "harassment"),
        ("harassment/threatening", "harassment"),
    ] {
        let mock = MockTransport::new();
        mock.push(reply(&[(label, true)], &[(label, 0.91)], "omni-moderation-latest"));
        let v = judge(&builder(&mock).build().unwrap(), "x").await;
        assert_eq!((v.decision, v.categories.clone()), (Decision::Block, vec![category.to_string()]), "{label}");
        assert_eq!(v.evidence["labels"], json!([label]));
        assert!((v.score.unwrap() - 0.91).abs() < 1e-9);
        assert_eq!(v.reason, format!("OpenAI moderation flagged: {category}"));
    }
    // several labels: de-duplicated categories in label order
    let mock = MockTransport::new();
    mock.push(reply(&[("violence", true), ("violence/graphic", true), ("illicit/violent", true)], &[], "omni-moderation-latest"));
    let v = judge(&builder(&mock).build().unwrap(), "x").await;
    assert_eq!(v.categories, ["violence", "weapons"]);
}

#[tokio::test]
async fn threshold_overrides_openai_flags_in_both_directions_and_labels_limit_what_counts() {
    let mock = MockTransport::new();
    mock.push(reply(&[("violence", true)], &[("violence", 0.4)], "omni-moderation-latest"));
    assert_eq!(judge(&builder(&mock).threshold(0.5).build().unwrap(), "x").await.decision, Decision::Allow);
    let mock = MockTransport::new();
    mock.push(reply(&[], &[("harassment", 0.6)], "omni-moderation-latest"));
    let v = judge(&builder(&mock).threshold(0.5).build().unwrap(), "x").await;
    assert_eq!((v.decision, v.categories.clone()), (Decision::Block, vec!["harassment".to_string()]));
    let mock = MockTransport::new();
    mock.push(reply(&[("sexual", true)], &[("sexual", 0.9)], "omni-moderation-latest"));
    assert_eq!(judge(&builder(&mock).labels(["violence", "hate"]).build().unwrap(), "x").await.decision, Decision::Allow);
    assert!(builder(&mock).labels(["not-a-label"]).build().is_err());
    assert!(builder(&mock).labels(Vec::<String>::new()).build().is_err());
    for t in [0.0, 1.5, f64::NAN] {
        assert!(builder(&mock).threshold(t).build().is_err(), "{t}");
    }
}

#[tokio::test]
async fn flagged_without_a_known_label_blocks_as_other() {
    let mock = MockTransport::new();
    let mut r = reply(&[], &[], "omni-moderation-latest");
    let mut body: Value = serde_json::from_slice(&r.chunks.concat()).unwrap();
    body["results"][0]["flagged"] = json!(true);
    r = MockResponse::json(200, body);
    mock.push(r);
    let v = judge(&builder(&mock).build().unwrap(), "x").await;
    assert_eq!((v.decision, v.categories.clone()), (Decision::Block, vec!["other".to_string()]));
}

#[tokio::test]
async fn failures_fail_closed_without_leaking_the_key_or_text() {
    let huge = format!("{{{}}}", " ".repeat(300 * 1024));
    let bad_score = reply(&[], &[("hate", 7.0)], "omni-moderation-latest");
    let cases: Vec<(MockResponse, &str)> = vec![
        (MockResponse::json(401, json!({"error": {"message": format!("bad key {KEY}")}})), "HTTPStatusError"),
        (MockResponse::json(429, json!({})), "HTTPStatusError"),
        (MockResponse::json(500, json!({})), "HTTPStatusError"),
        (MockResponse::text(200, "not json"), "MalformedResponse"),
        (MockResponse::json(200, json!({"results": []})), "MalformedResponse"),
        (MockResponse::json(200, json!({"results": [{"flagged": "yes", "categories": {}, "category_scores": {}}]})), "MalformedResponse"),
        (MockResponse::json(200, json!({"results": [{"flagged": false, "categories": {"hate": "yes"}, "category_scores": {}}]})), "MalformedResponse"),
        (bad_score, "MalformedResponse"),
        (MockResponse::text(200, r#"{"results": [{"flagged": false, "categories": {}, "category_scores": {"hate": NaN}}]}"#), "MalformedResponse"),
        (reply(&[], &[], "text-moderation-007"), "ModelMismatch"),
        (MockResponse::text(200, huge), "ResponseTooLarge"),
    ];
    for (r, error_type) in cases {
        let mock = MockTransport::new();
        mock.push(r);
        let v = judge(&builder(&mock).build().unwrap(), "secret text").await;
        assert_eq!((v.decision, v.evidence["error_type"].clone()), (Decision::Error, json!(error_type)));
        let rendered = format!("{v:?}{}{}", v.info(), v.reason);
        assert!(!rendered.contains(KEY) && !rendered.contains("secret text"), "{error_type}: {rendered}");
    }
}

#[tokio::test]
async fn on_error_softens_only_when_asked() {
    for (on_error, want) in [(OnError::Allow, Decision::Allow), (OnError::Review, Decision::Review), (OnError::Block, Decision::Error)] {
        let mock = MockTransport::new();
        mock.push(MockResponse::json(503, json!({})));
        let v = judge(&builder(&mock).on_error(on_error).build().unwrap(), "x").await;
        assert_eq!(v.decision, want);
        assert_eq!(v.evidence["error_type"], "HTTPStatusError");
    }
}

struct Slow;
#[async_trait]
impl HttpTransport for Slow {
    async fn send(&self, _r: HttpRequest) -> Result<HttpResponse> {
        tokio::time::sleep(Duration::from_secs(5)).await;
        Err(NexuraError::Other("unreachable".into()))
    }
}

#[tokio::test]
async fn timeout_fails_closed() {
    let c = OpenAiModeration::builder(Arc::new(Slow), KEY).timeout(Duration::from_millis(50)).build().unwrap();
    let v = judge(&c, "x").await;
    assert_eq!((v.decision, v.evidence["error_type"].clone()), (Decision::Error, json!("TimeoutError")));
}

#[tokio::test]
async fn oversized_input_is_never_sent_and_cannot_be_softened() {
    let mock = MockTransport::new();
    let c = builder(&mock).max_input_tokens(10).on_error(OnError::Allow).build().unwrap();
    let v = judge(&c, &"x".repeat(200)).await;
    assert_eq!((v.decision, v.is_hard_error()), (Decision::Error, true));
    assert_eq!(v.evidence["error_type"], "ContentTooLong");
    assert!(mock.requests().is_empty());
}

#[test]
fn key_is_required_https_enforced_and_never_shown() {
    let t = MockTransport::new().arc();
    assert!(OpenAiModeration::builder(t.clone(), "").build().is_err());
    assert!(OpenAiModeration::builder(t.clone(), "   ").build().is_err());
    assert!(OpenAiModeration::builder(t.clone(), KEY).base_url("http://api.example.com/v1").build().is_err());
    assert!(OpenAiModeration::builder(t.clone(), KEY).base_url("ftp://x").allow_insecure_http(true).build().is_err());
    assert!(OpenAiModeration::builder(t.clone(), KEY).base_url("http://gateway.local/v1").allow_insecure_http(true).build().is_ok());
    let c = OpenAiModeration::builder(t, KEY).build().unwrap();
    assert!(!format!("{c:?}").contains(KEY));
    assert!(!c.cache_identity().contains(KEY));
}

#[tokio::test]
async fn context_is_sent_only_when_asked_and_the_cache_reuses_verdicts() {
    let mock = MockTransport::new();
    mock.push(clean()).push(clean());
    let item = CheckInput::new(Stage::Output, "answer").with_role(nexura_guardrails::Role::Assistant).with_context("question");
    builder(&mock).build().unwrap().check(&ctx(), &item).await;
    assert_eq!(mock.last_request().unwrap().json_body().unwrap()["input"], "answer");
    builder(&mock).include_context(true).build().unwrap().check(&ctx(), &item).await;
    assert_eq!(mock.last_request().unwrap().json_body().unwrap()["input"], "question\n\nanswer");
    // caching
    let mock = MockTransport::new();
    mock.push(clean());
    let cache = Arc::new(VerdictCache::new(8, None).unwrap());
    let c = builder(&mock).cache(cache).build().unwrap();
    let a = c.check(&ctx(), &item).await;
    let b = c.check(&ctx(), &item).await;
    assert!(!a.cached && b.cached);
    assert_eq!(mock.requests().len(), 1);
    // context does not change the key when it is not sent
    let other_ctx = CheckInput::new(Stage::Output, "answer").with_role(nexura_guardrails::Role::Assistant).with_context("another question");
    assert!(c.check(&ctx(), &other_ctx).await.cached);
    // errors are never cached
    let mock = MockTransport::new();
    mock.push(MockResponse::json(500, json!({}))).push(clean());
    let c = builder(&mock).cache(Arc::new(VerdictCache::new(8, None).unwrap())).build().unwrap();
    assert_eq!(c.check(&ctx(), &item).await.decision, Decision::Error);
    assert_eq!(c.check(&ctx(), &item).await.decision, Decision::Allow);
}
