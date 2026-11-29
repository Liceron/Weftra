mod common;
use common::*;
use nexura_connectors::S3Connector;
use nexura_core::http::{Method, MockResponse};
use serde_json::json;

const SK: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";

fn h() -> H {
    harness("s3_access_key", &format!("AKIDEXAMPLE:{SK}"))
}

// Expected signatures were computed by an independent hashlib script
// (an independent reference implementation of the signer).
#[tokio::test]
async fn get_object_matches_known_sigv4_vector_and_single_encodes_the_key() {
    let h = h();
    h.mock.push(MockResponse::text(200, "payload").with_header("etag", "\"e1\""));
    let out = ok(run(&h, &S3Connector::new(), &cfg(), "get_object", json!({"bucket": "my-bucket", "key": "a b+c.txt"}), false).await);
    assert_eq!(out["data"]["size_bytes"], 7);
    assert_eq!(out["data"]["etag"], "\"e1\"");
    assert_eq!(out["data"]["content_base64"], "cGF5bG9hZA==");
    let r = only_request(&h);
    assert_eq!(r.method, Method::Get);
    assert_eq!(r.url, "https://s3.us-east-1.amazonaws.com/my-bucket/a%20b%2Bc.txt");
    assert_eq!(r.header_value("x-amz-date"), Some("20231114T221320Z"));
    assert_eq!(r.header_value("x-amz-content-sha256"), Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"));
    assert_eq!(
        r.header_value("authorization"),
        Some("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20231114/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=09aca2ccc013ad9ea32de6ab17028cb26218c53b3187d7d25c37a65baf058bb5")
    );
    assert!(r.header_value("host").is_none(), "host is signed but left to the HTTP client");
    assert!(r.header_value("idempotency-key").is_none(), "SigV4 connectors opt out of Idempotency-Key");
}

#[tokio::test]
async fn put_object_signs_the_payload_hash() {
    let h = h();
    h.mock.push(MockResponse::text(200, "").with_header("etag", "\"p1\""));
    let c = cfg().extra("region", json!("eu-west-1"));
    let out = ok(run(&h, &S3Connector::new(), &c, "put_object", json!({"bucket": "my-bucket", "key": "dir/k.txt", "text": "hello", "content_type": "text/plain"}), true).await);
    assert_eq!(out["data"], json!({"etag": "\"p1\"", "size_bytes": 5}));
    let r = only_request(&h);
    assert_eq!((r.method, r.url.as_str()), (Method::Put, "https://s3.eu-west-1.amazonaws.com/my-bucket/dir/k.txt"));
    assert_eq!(r.body.as_ref().unwrap().as_ref(), b"hello");
    assert_eq!(r.header_value("content-type"), Some("text/plain"));
    assert_eq!(r.header_value("x-amz-content-sha256"), Some("2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"));
    assert!(r.header_value("authorization").unwrap().ends_with("Signature=230a7ee09f3839128db72a1e3f78381e3528ce9c8cbdfb58eb8eb55b02ca9730"));
}

#[tokio::test]
async fn list_objects_query_is_canonical_and_paginates() {
    let h = h();
    let page1 = r#"<?xml version="1.0"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><IsTruncated>true</IsTruncated><NextContinuationToken>T1</NextContinuationToken><Contents><Key>photos/2023/a.jpg</Key><Size>10</Size><ETag>"x"</ETag></Contents></ListBucketResult>"#;
    let page2 = r#"<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>photos/2023/b.jpg</Key><Size>20</Size><ETag>"y"</ETag></Contents></ListBucketResult>"#;
    h.mock.push(MockResponse::text(200, page1));
    h.mock.push(MockResponse::text(200, page2));
    let out = ok(run(&h, &S3Connector::new(), &cfg(), "list_objects", json!({"bucket": "my-bucket", "prefix": "photos/2023"}), false).await);
    assert_eq!(out["data"].as_array().unwrap().len(), 2);
    assert_eq!(out["data"][1], json!({"key": "photos/2023/b.jpg", "size": 20, "etag": "\"y\""}));
    assert_eq!(out["truncated"], false);
    let reqs = h.mock.requests();
    assert_eq!(reqs[0].url, "https://s3.us-east-1.amazonaws.com/my-bucket?list-type=2&max-keys=100&prefix=photos%2F2023");
    assert!(reqs[0].header_value("authorization").unwrap().ends_with("Signature=fef37f0ddee7aaeedde4a2100945f2cd4422595335d99ab48a02ebb3971ab6da"));
    assert_eq!(reqs[1].url, "https://s3.us-east-1.amazonaws.com/my-bucket?continuation-token=T1&list-type=2&max-keys=100&prefix=photos%2F2023");
}

#[tokio::test]
async fn delete_object_and_effect_classes() {
    let h = h();
    h.mock.push(MockResponse::text(204, ""));
    let out = ok(run(&h, &S3Connector::new(), &cfg(), "delete_object", json!({"bucket": "my-bucket", "key": "k"}), true).await);
    assert_eq!(out["data"], json!({"deleted": true, "status_code": 204}));
    assert_eq!(only_request(&h).method, Method::Delete);
    let c = S3Connector::new();
    use nexura_connectors::{Connector, EffectClass};
    let eff = |n: &str| c.ops().iter().find(|o| o.name == n).unwrap().effect;
    assert_eq!(eff("put_object"), EffectClass::Idempotent);
    assert_eq!(eff("delete_object"), EffectClass::Idempotent);
    assert_eq!(eff("get_object"), EffectClass::Pure);
}

#[tokio::test]
async fn param_and_config_validation() {
    let h = h();
    let c = S3Connector::new();
    for (op, params, frag) in [
        ("get_object", json!({"bucket": "Bad_Bucket", "key": "k"}), "bucket: String should match"),
        ("get_object", json!({"bucket": "my-bucket", "key": "a/../b"}), "'..'"),
        ("put_object", json!({"bucket": "my-bucket", "key": "k"}), "exactly one of text or content_base64"),
        ("put_object", json!({"bucket": "my-bucket", "key": "k", "text": "a", "content_base64": "YQ=="}), "exactly one"),
        ("put_object", json!({"bucket": "my-bucket", "key": "k", "content_base64": "!!!"}), "not valid base64"),
        ("list_objects", json!({"bucket": "my-bucket", "max_keys": 1001}), "max_keys"),
    ] {
        let (code, msg) = fail_code(run(&h, &c, &cfg(), op, params, true).await);
        assert_eq!(code, "INVALID_PARAMS", "{op}");
        assert!(msg.contains(frag), "{msg}");
    }
    let big = "x".repeat(5_000_001);
    let (code, msg) = fail_code(run(&h, &c, &cfg(), "put_object", json!({"bucket": "my-bucket", "key": "k", "text": big}), true).await);
    assert_eq!((code.as_str(), msg.contains("upload cap")), ("INVALID_PARAMS", true));
    let (code, _) = fail_code(run(&h, &c, &cfg().extra("region", json!("US_EAST")), "get_object", json!({"bucket": "my-bucket", "key": "k"}), false).await);
    assert_eq!(code, "INVALID_CONFIG");
    let bad = harness("s3_access_key", "justonepart");
    let (code, _) = fail_code(run(&bad, &c, &cfg(), "get_object", json!({"bucket": "my-bucket", "key": "k"}), false).await);
    assert_eq!(code, "MISSING_CREDENTIAL");
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn base_url_override_needs_operator_allow_list() {
    let c = cfg().base_url("https://minio.corp.example:9000");
    let h = h();
    let (code, _) = fail_code(run(&h, &S3Connector::new(), &c, "get_object", json!({"bucket": "my-bucket", "key": "k"}), false).await);
    assert_eq!(code, "SSRF_BLOCKED");
    let h = harness_with("s3_access_key", &format!("AKIDEXAMPLE:{SK}"), &["minio.corp.example"]);
    h.mock.push(MockResponse::text(200, "x"));
    ok(run(&h, &S3Connector::new(), &c, "get_object", json!({"bucket": "my-bucket", "key": "k"}), false).await);
    assert_eq!(only_request(&h).url, "https://minio.corp.example:9000/my-bucket/k");
}

#[test]
fn local_signer_agrees_with_the_bedrock_signer_on_simple_paths() {
    use chrono::TimeZone;
    use nexura_bedrock::sigv4::{sign_request, AwsCredentials, SigningRequest};
    let now = chrono::Utc.timestamp_opt(NOW as i64, 0).unwrap();
    let url = "https://s3.us-east-1.amazonaws.com/my-bucket/key.txt";
    let mine = nexura_connectors::connectors::s3::sigv4_headers("GET", url, "AKIDEXAMPLE", SK, "us-east-1", "s3", b"", now, true, None).unwrap();
    let theirs = sign_request(
        &AwsCredentials::new("AKIDEXAMPLE", SK),
        &SigningRequest { method: "GET", url, headers: &[], body: b"", region: "us-east-1", service: "s3", time: now, include_content_sha256: true },
    )
    .unwrap();
    let auth = |v: &[(String, String)]| v.iter().find(|(k, _)| k == "authorization").unwrap().1.clone();
    assert_eq!(auth(&mine), auth(&theirs.headers));
}
