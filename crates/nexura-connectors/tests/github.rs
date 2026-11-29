mod common;
use std::sync::{Arc, OnceLock};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use common::*;
use nexura_connectors::{GitHubConnector, Outcome};
use nexura_core::http::{Method, MockResponse};
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::signature::Verifier;
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde_json::{json, Value};
use sha2::Sha256;

fn h() -> H {
    harness("github_token", "ghp_abcdefghijklmnopqrstuvwxyz0123456789")
}

fn rate_limit_mock() -> MockResponse {
    MockResponse::json(403, json!({"message": "You have exceeded a secondary rate limit"})).with_header("retry-after", "3")
}

#[tokio::test]
async fn get_repo_headers_and_url() {
    let h = h();
    h.mock.push(MockResponse::json(200, json!({"full_name": "o/r"})));
    let out = ok(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(out["data"]["full_name"], "o/r");
    let r = only_request(&h);
    assert_eq!(r.url, "https://api.github.com/repos/o/r");
    assert_eq!(r.header_value("accept"), Some("application/vnd.github+json"));
    assert_eq!(r.header_value("x-github-api-version"), Some("2022-11-28"));
    assert_eq!(r.header_value("authorization"), Some("Bearer ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
}

#[tokio::test]
async fn path_injection_in_owner_or_repo_is_refused() {
    let h = h();
    let (code, _) = fail_code(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o/../x", "repo": "r"}), false).await);
    assert_eq!(code, "INVALID_PARAMS");
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn list_issues_follows_same_repo_link_headers() {
    let h = h();
    h.mock.push(
        MockResponse::json(200, json!([{"n": 1}, {"n": 2}]))
            .with_header("link", r#"<https://api.github.com/repositories/77/issues?state=open&per_page=2&page=2>; rel="next", <https://api.github.com/repositories/77/issues?page=9>; rel="last""#),
    );
    h.mock.push(MockResponse::json(200, json!([{"n": 3}])));
    let out = ok(run(&h, &GitHubConnector::new(), &cfg(), "list_issues", json!({"owner": "o", "repo": "r", "per_page": 2}), false).await);
    assert_eq!(out["data"], json!([{"n": 1}, {"n": 2}, {"n": 3}]));
    assert_eq!(out["truncated"], false);
    let reqs = h.mock.requests();
    assert_eq!(reqs[0].url, "https://api.github.com/repos/o/r/issues?state=open&per_page=2");
    assert_eq!(reqs[1].url, "https://api.github.com/repositories/77/issues?state=open&per_page=2&page=2");
}

#[tokio::test]
async fn max_pages_leaves_a_native_next_cursor_that_is_accepted_back() {
    let h = h();
    let link = r#"<https://api.github.com/repos/o/r/pulls?state=all&per_page=1&page=2>; rel="next""#;
    h.mock.push(MockResponse::json(200, json!([{"n": 1}])).with_header("link", link));
    let mut c = cfg();
    c.max_pages = Some(1);
    let out = ok(run(&h, &GitHubConnector::new(), &c, "list_pulls", json!({"owner": "o", "repo": "r", "per_page": 1, "state": "all"}), false).await);
    assert_eq!(out["truncated"], true);
    let cur = out["next_cursor"].as_str().unwrap().to_string();
    assert_eq!(cur, "https://api.github.com/repos/o/r/pulls?state=all&per_page=1&page=2");
    h.mock.push(MockResponse::json(200, json!([{"n": 2}])));
    let out = ok(run(&h, &GitHubConnector::new(), &c, "list_pulls", json!({"owner": "o", "repo": "r", "per_page": 1, "state": "all", "cursor": cur}), false).await);
    assert_eq!(out["data"], json!([{"n": 2}]));
    assert_eq!(h.mock.requests()[1].url, cur);
}

#[tokio::test]
async fn link_to_other_origin_or_other_path_is_blocked_and_partial_results_kept() {
    for link in [
        r#"<https://evil.example/repos/o/r/issues?page=2>; rel="next""#,
        r#"<https://api.github.com/repos/o/other/issues?page=2>; rel="next""#,
        r#"<https://api.github.com/repos/o/r/pulls?page=2>; rel="next""#,
        r#"<https://u:p@api.github.com/repos/o/r/issues?page=2>; rel="next""#,
    ] {
        let h = h();
        h.mock.push(MockResponse::json(200, json!([{"n": 1}])).with_header("link", link));
        match run(&h, &GitHubConnector::new(), &cfg(), "list_issues", json!({"owner": "o", "repo": "r"}), false).await {
            Outcome::Failure { code, outputs, .. } => {
                assert_eq!(code.as_str(), "SSRF_BLOCKED", "{link}");
                assert_eq!(outputs.unwrap()["data"], json!([{"n": 1}]));
            }
            other => panic!("{link}: {other:?}"),
        }
        assert_eq!(h.mock.requests().len(), 1, "no request to the bad link: {link}");
    }
}

#[tokio::test]
async fn pagination_loop_is_detected() {
    let h = h();
    let link = r#"<https://api.github.com/repos/o/r/issues?state=open&per_page=30&page=1>; rel="next""#;
    h.mock.push(MockResponse::json(200, json!([{"n": 1}])).with_header("link", link));
    let out = ok(run(&h, &GitHubConnector::new(), &cfg(), "list_issues", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(out["pagination_loop"], true);
    assert_eq!(out["truncated"], true);
    assert_eq!(h.mock.requests().len(), 1);
}

#[tokio::test]
async fn user_cursor_must_point_at_the_repo_listing() {
    let h = h();
    for cur in ["https://evil.example/repos/o/r/issues?page=2", "https://api.github.com/repos/o/r/pulls?page=2", "https://api.github.com/repos/o/x/issues"] {
        let (code, _) = fail_code(run(&h, &GitHubConnector::new(), &cfg(), "list_issues", json!({"owner": "o", "repo": "r", "cursor": cur}), false).await);
        assert_eq!(code, "INVALID_PARAMS", "{cur}");
    }
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn create_issue_and_comment_requests() {
    let h = h();
    h.mock.push(MockResponse::json(201, json!({"number": 5, "html_url": "https://github.com/o/r/issues/5", "extra": 1})));
    let out = ok(run(&h, &GitHubConnector::new(), &cfg(), "create_issue", json!({"owner": "o", "repo": "r", "title": "T", "labels": ["bug"]}), true).await);
    assert_eq!(out["data"], json!({"number": 5, "html_url": "https://github.com/o/r/issues/5"}));
    let r = only_request(&h);
    assert_eq!((r.method, r.url.as_str()), (Method::Post, "https://api.github.com/repos/o/r/issues"));
    assert_eq!(r.json_body().unwrap(), json!({"title": "T", "body": "", "labels": ["bug"]}));
    assert_eq!(r.header_value("idempotency-key"), Some("idem-1"));

    let h = self::h();
    h.mock.push(MockResponse::json(201, json!({"id": 9, "html_url": "u"})));
    ok(run(&h, &GitHubConnector::new(), &cfg(), "create_comment", json!({"owner": "o", "repo": "r", "issue_number": 5, "body": "hello"}), true).await);
    let r = only_request(&h);
    assert_eq!(r.url, "https://api.github.com/repos/o/r/issues/5/comments");
    assert_eq!(r.json_body().unwrap(), json!({"body": "hello"}));
    // no labels key when empty
    let h = self::h();
    h.mock.push(MockResponse::json(201, json!({"number": 1})));
    ok(run(&h, &GitHubConnector::new(), &cfg(), "create_issue", json!({"owner": "o", "repo": "r", "title": "T"}), true).await);
    assert!(only_request(&h).json_body().unwrap().get("labels").is_none());
}

#[tokio::test]
async fn limits_are_enforced() {
    let h = h();
    let c = GitHubConnector::new();
    for (params, frag) in [
        (json!({"owner": "o", "repo": "r", "title": "x".repeat(257)}), "title: String should have at most 256"),
        (json!({"owner": "o", "repo": "r", "title": "t", "body": "x".repeat(20001)}), "body: String should have at most 20000"),
        (json!({"owner": "o", "repo": "r", "title": "t", "labels": vec!["l"; 21]}), "labels: List should have at most 20"),
    ] {
        let (code, msg) = fail_code(run(&h, &c, &cfg(), "create_issue", params, true).await);
        assert_eq!(code, "INVALID_PARAMS");
        assert!(msg.contains(frag), "{msg}");
    }
    let (_, msg) = fail_code(run(&h, &c, &cfg(), "list_issues", json!({"owner": "o", "repo": "r", "per_page": 101, "state": "weird"}), false).await);
    assert!(msg.contains("per_page") && msg.contains("state"), "{msg}");
    let (_, msg) = fail_code(run(&h, &c, &cfg(), "create_comment", json!({"owner": "o", "repo": "r", "issue_number": 0, "body": "x"}), true).await);
    assert!(msg.contains("issue_number"), "{msg}");
}

#[tokio::test]
async fn secondary_rate_limit_on_read_is_retried_after_the_floor_and_on_write_is_not() {
    let h = h();
    h.mock.push(rate_limit_mock());
    h.mock.push(MockResponse::json(200, json!({"ok": 1})));
    let mut c = cfg();
    c.timeout_seconds = Some(120.0);
    // retry_budget is min(timeout, 30 s): a 3 s Retry-After fits, the sleep is recorded not slept
    ok(run(&h, &GitHubConnector::new(), &c, "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    let w = h.sleeper.waits();
    assert_eq!(w.len(), 1);
    assert!(w[0].as_secs_f64() >= 3.0 && w[0].as_secs_f64() <= 6.1, "{w:?}");

    let h = self::h();
    h.mock.push(rate_limit_mock());
    match run(&h, &GitHubConnector::new(), &cfg(), "create_issue", json!({"owner": "o", "repo": "r", "title": "t"}), true).await {
        Outcome::Failure { code, retryable, .. } => {
            assert_eq!(code.as_str(), "RATE_LIMITED");
            assert!(retryable);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(h.mock.requests().len(), 1);
}

#[tokio::test]
async fn long_rate_limit_defers_instead_of_sleeping_past_the_budget() {
    let h = h();
    h.mock.push(MockResponse::json(403, json!({"message": "API rate limit exceeded"})).with_header("x-ratelimit-remaining", "0").with_header("x-ratelimit-reset", &format!("{}", NOW as i64 + 600)));
    match run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await {
        Outcome::Failure { code, retry_after_seconds, .. } => {
            assert_eq!(code.as_str(), "RATE_LIMITED");
            assert!(retry_after_seconds.unwrap() >= 590.0);
        }
        other => panic!("{other:?}"),
    }
    assert!(h.sleeper.waits().is_empty());
}

#[tokio::test]
async fn error_mapping_uses_fixed_advice_not_the_body() {
    for (status, code, frag) in [(404, "UPSTREAM_ERROR", "check the resource identifier"), (422, "UPSTREAM_ERROR", "validation rules"), (401, "AUTH_FAILED", "rejected access"), (403, "AUTH_FAILED", "rejected access")] {
        let h = h();
        h.mock.push(MockResponse::json(status, json!({"message": "leaky secret-body-text"})));
        let (c, m) = fail_code(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
        assert_eq!(c, code);
        assert!(m.contains(frag) && !m.contains("leaky"), "{m}");
    }
}

#[tokio::test]
async fn write_5xx_is_indeterminate_for_github() {
    let h = h();
    h.mock.push(MockResponse::text(503, "x"));
    let o = run(&h, &GitHubConnector::new(), &cfg(), "create_issue", json!({"owner": "o", "repo": "r", "title": "t"}), true).await;
    assert!(matches!(o, Outcome::Indeterminate { .. }));
}

// ---- OAuth refresh ------------------------------------------------------------------------

fn oauth_record(access: &str, expires_at: f64) -> String {
    json!({"access_token": access, "expires_at": expires_at, "refresh_token": "rt-old", "client_id": "cid", "client_secret": "csecret-123"}).to_string()
}

#[tokio::test]
async fn expired_oauth_record_is_refreshed_persisted_and_reused() {
    let h = harness("github_token", &oauth_record("at-old", NOW - 10.0));
    h.mock.route(Method::Post, "https://github.com/login/oauth/access_token", MockResponse::json(200, json!({"access_token": "at-new-token", "expires_in": 3600, "refresh_token": "rt-new"})));
    h.mock.route_always(Method::Get, "https://api.github.com/repos/o/r", MockResponse::json(200, json!({"ok": 1})));
    ok(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    let reqs = h.mock.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, Method::Post);
    assert_eq!(reqs[0].url, "https://github.com/login/oauth/access_token");
    assert_eq!(reqs[0].header_value("content-type"), Some("application/x-www-form-urlencoded"));
    assert_eq!(
        String::from_utf8(reqs[0].body.clone().unwrap().to_vec()).unwrap(),
        "grant_type=refresh_token&refresh_token=rt-old&client_id=cid&client_secret=csecret-123"
    );
    assert!(reqs[0].header_value("idempotency-key").is_none());
    assert_eq!(reqs[1].header_value("authorization"), Some("Bearer at-new-token"));
    let stored: Value = serde_json::from_str(&h.creds.secret("cred1").unwrap()).unwrap();
    assert_eq!(stored["access_token"], "at-new-token");
    assert_eq!(stored["refresh_token"], "rt-new");
    assert_eq!(stored["expires_at"].as_f64().unwrap(), NOW + 3600.0);
    assert_eq!(stored["client_id"], "cid");
    // second invocation: token is fresh -> no refresh, only the API call
    ok(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(h.mock.requests().len(), 3);
}

#[tokio::test]
async fn fresh_token_inside_the_30s_margin_triggers_refresh() {
    let h = harness("github_token", &oauth_record("at-old", NOW + 20.0));
    h.mock.route(Method::Post, "oauth/access_token", MockResponse::json(200, json!({"access_token": "n", "expires_in": 3600})));
    h.mock.push(MockResponse::json(200, json!({})));
    ok(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(h.mock.requests().len(), 2);
}

#[tokio::test]
async fn concurrent_invocations_share_one_token_exchange() {
    let h = harness("github_token", &oauth_record("at-old", NOW - 10.0));
    // the token endpoint is scripted ONCE: a second exchange would fail loudly
    h.mock.route(Method::Post, "https://github.com/login/oauth/access_token", MockResponse::json(200, json!({"access_token": "at-shared", "expires_in": 3600, "refresh_token": "rt-2"})));
    h.mock.route_always(Method::Get, "https://api.github.com/repos/o/r", MockResponse::json(200, json!({"ok": 1})));
    let c = Arc::new(GitHubConnector::new());
    let mut handles = Vec::new();
    for _ in 0..6 {
        let (c, env) = (c.clone(), h.env.clone());
        handles.push(tokio::spawn(async move {
            nexura_connectors::invoke(c.as_ref(), &env, &cfg(), &ctx(false), &json!({"operation": "get_repo", "params": {"owner": "o", "repo": "r"}})).await
        }));
    }
    for j in handles {
        ok(j.await.unwrap());
    }
    let reqs = h.mock.requests();
    assert_eq!(reqs.iter().filter(|r| r.method == Method::Post).count(), 1, "exactly one exchange");
    let gets: Vec<_> = reqs.iter().filter(|r| r.method == Method::Get).collect();
    assert_eq!(gets.len(), 6);
    assert!(gets.iter().all(|r| r.header_value("authorization") == Some("Bearer at-shared")));
}

#[tokio::test]
async fn rejected_read_with_401_refreshes_once_and_retries() {
    let h = harness("github_token", &oauth_record("at-valid-looking", NOW + 3000.0));
    h.mock.push(MockResponse::json(401, json!({"message": "Bad credentials"})));
    h.mock.push(MockResponse::json(200, json!({"access_token": "at-fresh", "expires_in": 3600})));
    h.mock.push(MockResponse::json(200, json!({"ok": 1})));
    ok(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    let reqs = h.mock.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].header_value("authorization"), Some("Bearer at-valid-looking"));
    assert_eq!(reqs[1].method, Method::Post);
    assert_eq!(reqs[2].header_value("authorization"), Some("Bearer at-fresh"));
}

#[tokio::test]
async fn rejected_write_is_never_replayed() {
    let h = harness("github_token", &oauth_record("at-x", NOW + 3000.0));
    h.mock.push(MockResponse::json(401, json!({})));
    let (code, _) = fail_code(run(&h, &GitHubConnector::new(), &cfg(), "create_issue", json!({"owner": "o", "repo": "r", "title": "t"}), true).await);
    assert_eq!(code, "AUTH_FAILED");
    assert_eq!(h.mock.requests().len(), 1);
}

#[tokio::test]
async fn refresh_failure_maps_to_auth_failed_without_leaking() {
    let h = harness("github_token", &oauth_record("at-old", NOW - 10.0));
    h.mock.push(MockResponse::json(400, json!({"error": "bad_refresh_token", "echo": "csecret-123"})));
    let (code, msg) = fail_code(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(code, "AUTH_FAILED");
    assert!(!msg.contains("csecret") && !msg.contains("rt-old"), "{msg}");
    assert_eq!(h.mock.requests().len(), 1);
    // stored credential untouched
    assert!(h.creds.secret("cred1").unwrap().contains("rt-old"));
}

#[tokio::test]
async fn read_only_resolver_fails_before_consuming_the_refresh_token() {
    use async_trait::async_trait;
    use nexura_connectors::{ConnectorEnv, CredentialResolver};
    struct RO(String);
    #[async_trait]
    impl CredentialResolver for RO {
        async fn resolve(&self, _: &str, _: &str) -> Option<String> {
            Some(self.0.clone())
        }
    }
    let mock = nexura_core::http::MockTransport::new();
    let env = ConnectorEnv::new(Arc::new(RO(oauth_record("at-old", NOW - 10.0)))).with_transport(mock.clone().arc()).with_clock(Arc::new(nexura_connectors::env::FixedClock::new(NOW)));
    let o = nexura_connectors::invoke(&GitHubConnector::new(), &env, &cfg(), &ctx(false), &json!({"operation": "get_repo", "params": {"owner": "o", "repo": "r"}})).await;
    let (code, msg) = fail_code(o);
    assert_eq!(code, "INVALID_CONFIG");
    assert!(msg.contains("update_secret"));
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn expired_refresh_token_is_reported() {
    let rec = json!({"access_token": "access-aaaa", "expires_at": NOW - 1.0, "refresh_token": "refresh-rrrr", "client_id": "client-id-1", "client_secret": "secret-ssss", "refresh_expires_at": NOW - 5.0}).to_string();
    let h = harness("github_token", &rec);
    let (code, msg) = fail_code(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(code, "AUTH_FAILED");
    assert!(msg.contains("refresh token expired"), "{msg}");
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn custom_token_url_needs_operator_allow_list() {
    let rec = json!({"access_token": "access-aaaa", "expires_at": NOW - 1.0, "refresh_token": "refresh-rrrr", "client_id": "client-id-1", "client_secret": "secret-ssss", "token_url": "https://auth.corp.example/token"}).to_string();
    let h = harness("github_token", &rec);
    let (code, _) = fail_code(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(code, "SSRF_BLOCKED");
    let h = harness_with("github_token", &rec, &["auth.corp.example"]);
    h.mock.push(MockResponse::json(200, json!({"access_token": "n", "expires_in": 3600})));
    h.mock.push(MockResponse::json(200, json!({})));
    ok(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(h.mock.requests()[0].url, "https://auth.corp.example/token");
}

// ---- GitHub App -----------------------------------------------------------------------------

fn test_key() -> &'static RsaPrivateKey {
    static K: OnceLock<RsaPrivateKey> = OnceLock::new();
    K.get_or_init(|| RsaPrivateKey::new(&mut rand::thread_rng(), 2048).expect("keygen"))
}

fn decode_part(p: &str) -> Value {
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(p).unwrap()).unwrap()
}

#[tokio::test]
async fn github_app_installation_token_exchange_with_verified_rs256_jwt() {
    let pem = test_key().to_pkcs1_pem(rsa::pkcs8::LineEnding::LF).unwrap().to_string();
    let rec = json!({"auth_type": "github_app", "installation_id": "9001", "app_id": "424242", "private_key": pem}).to_string();
    let h = harness("github_token", &rec);
    h.mock.route(Method::Post, "https://api.github.com/app/installations/9001/access_tokens", MockResponse::json(201, json!({"token": "ghs_installation_token_abc", "expires_at": "2023-11-14T23:13:20Z"})));
    h.mock.route_always(Method::Get, "https://api.github.com/repos/o/r", MockResponse::json(200, json!({"ok": 1})));
    ok(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    let reqs = h.mock.requests();
    assert_eq!(reqs.len(), 2);
    let ex = &reqs[0];
    assert_eq!(ex.method, Method::Post);
    assert_eq!(ex.header_value("accept"), Some("application/vnd.github+json"));
    assert_eq!(ex.header_value("x-github-api-version"), Some("2022-11-28"));
    let jwt = ex.header_value("authorization").unwrap().strip_prefix("Bearer ").unwrap().to_string();
    let parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(parts.len(), 3);
    assert_eq!(decode_part(parts[0]), json!({"alg": "RS256", "typ": "JWT"}));
    assert_eq!(decode_part(parts[1]), json!({"iat": NOW as i64 - 60, "exp": NOW as i64 + 540, "iss": "424242"}));
    let pubkey = RsaPublicKey::from(test_key());
    let sig = Signature::try_from(URL_SAFE_NO_PAD.decode(parts[2]).unwrap().as_slice()).unwrap();
    VerifyingKey::<Sha256>::new(pubkey).verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig).expect("JWT signature verifies with the public key");
    assert_eq!(reqs[1].header_value("authorization"), Some("Bearer ghs_installation_token_abc"));
    let stored: Value = serde_json::from_str(&h.creds.secret("cred1").unwrap()).unwrap();
    assert_eq!(stored["access_token"], "ghs_installation_token_abc");
    assert_eq!(stored["installation_id"], "9001");
    assert!(stored.get("app_jwt").is_none());
}

#[tokio::test]
async fn github_app_with_host_jwt_provider_and_error_redaction() {
    let rec = json!({"auth_type": "github_app", "installation_id": "5"}).to_string();
    let h = harness("github_token", &rec);
    h.mock.push(MockResponse::json(200, json!({"token": "ghs_tok", "expires_at": "2023-11-14T23:13:20Z"})));
    h.mock.push(MockResponse::json(200, json!({})));
    let c = GitHubConnector::new().with_app_jwt_provider(Arc::new(|| Some("host-signed-jwt".to_string())));
    ok(run(&h, &c, &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(h.mock.requests()[0].header_value("authorization"), Some("Bearer host-signed-jwt"));

    // no provider and no key material -> config error that does not echo secrets
    let h = harness("github_token", &rec);
    let (code, _) = fail_code(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(code, "INVALID_CONFIG");
    // bad installation id is refused (path injection)
    let rec = json!({"auth_type": "github_app", "installation_id": "../x", "app_jwt": "j"}).to_string();
    let h = harness("github_token", &rec);
    let (code, _) = fail_code(run(&h, &GitHubConnector::new(), &cfg(), "get_repo", json!({"owner": "o", "repo": "r"}), false).await);
    assert_eq!(code, "INVALID_PARAMS");
}

#[tokio::test]
async fn jwt_builder_rejects_garbage_keys() {
    assert!(nexura_connectors::auth::build_github_app_jwt("not a pem", "1", 0).is_err());
}
