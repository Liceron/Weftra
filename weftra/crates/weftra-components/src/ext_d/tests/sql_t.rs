use super::*;

#[tokio::test]
async fn sqldatabase_returns_a_redacted_handle() {
    let m = MockTransport::new();
    let v = run(&m, "SQLDatabase", "SQLDatabase", inp(vec![("uri", t("postgres://reader:Zq9pw7@db.example.com:5432/app"))])).await.unwrap();
    let FlowValue::Json(j) = v else { panic!("json handle expected") };
    assert_eq!(j["dialect"], "postgresql");
    assert_eq!(j["uri"], "postgresql://reader:*****@db.example.com:5432/app");
    assert!(!j.to_string().contains("Zq9pw7"));
    assert!(j["handle"].as_str().unwrap().len() >= 32);
    let e = run(&m, "SQLDatabase", "SQLDatabase", inp(vec![("uri", t("postgresql://u:p@10.0.0.5/db"))])).await.unwrap_err().to_string();
    assert!(e.contains("blocked"), "{e}");
    let e = run(&m, "SQLDatabase", "SQLDatabase", inp(vec![("uri", t("ftp://x/y"))])).await.unwrap_err().to_string();
    assert!(e.contains("Unsupported database scheme"), "{e}");
    assert!(run(&m, "SQLDatabase", "SQLDatabase", inp(vec![("uri", t("sqlite:///tmp/x.db"))])).await.is_ok());
}

fn presto(next: Option<&str>, columns: Option<Value>, data: Option<Value>) -> MockResponse {
    let mut o = serde_json::Map::new();
    o.insert("id".into(), json!("q1"));
    if let Some(n) = next {
        o.insert("nextUri".into(), json!(n));
    }
    if let Some(c) = columns {
        o.insert("columns".into(), c);
    }
    if let Some(d) = data {
        o.insert("data".into(), d);
    }
    json_ok(Value::Object(o))
}

#[tokio::test]
async fn presto_posts_the_statement_and_follows_next_uri() {
    let m = MockTransport::new();
    m.push(presto(Some("https://lh.example.cloud:443/v1/statement/queued/q1/1"), None, None));
    m.push(presto(Some("https://lh.example.cloud:443/v1/statement/executing/q1/2"), Some(json!([{"name": "id", "type": "integer"}, {"name": "id", "type": "integer"}, {"name": "name", "type": "varchar"}])), Some(json!([[1, 10, "a"]]))));
    m.push(presto(None, None, Some(json!([[2, 20, "b"]]))));
    let out = run(
        &m,
        "WatsonxDataPresto",
        "result_table",
        inp(vec![("host", t("lh.example.cloud")), ("catalog", t("iceberg_data")), ("schema_name", t("sales")), ("api_key", secret("ibm-key")), ("query", t("SELECT a.id, b.id, name FROM a JOIN b ON 1=1"))]),
    )
    .await
    .unwrap();
    let rows = table(out).rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], 1);
    assert_eq!(rows[0]["id_1"], 10);
    assert_eq!(rows[1]["name"], "b");
    let reqs = m.requests();
    assert_eq!(reqs.len(), 3);
    let first = &reqs[0];
    assert_eq!(first.method, M::Post);
    assert_eq!(first.url, "https://lh.example.cloud:443/v1/statement");
    assert_eq!(String::from_utf8_lossy(first.body.as_ref().unwrap()), "SELECT a.id, b.id, name FROM a JOIN b ON 1=1");
    assert_eq!(first.header_value("x-presto-user"), Some("ibmlhapikey"));
    assert_eq!(first.header_value("x-presto-catalog"), Some("iceberg_data"));
    assert_eq!(first.header_value("x-presto-schema"), Some("sales"));
    assert_eq!(first.header_value("authorization"), Some("Basic aWJtbGhhcGlrZXk6aWJtLWtleQ=="));
    assert_eq!(reqs[1].method, M::Get);
    assert_eq!(reqs[2].url, "https://lh.example.cloud:443/v1/statement/executing/q1/2");
    assert_eq!(reqs[2].header_value("x-presto-user"), Some("ibmlhapikey"));
}

#[tokio::test]
async fn presto_caps_rows_cancels_the_query_and_reports_errors_without_credentials() {
    let m = MockTransport::new();
    m.push(presto(Some("https://lh.example.cloud:443/v1/statement/executing/q1/1"), Some(json!([{"name": "n", "type": "integer"}])), Some(json!([[1], [2], [3]]))));
    m.push(MockResponse::text(204, ""));
    let out = run(&m, "WatsonxDataPresto", "result_table", inp(vec![("host", t("lh.example.cloud")), ("api_key", secret("k")), ("query", t("SELECT n FROM t")), ("max_rows", t("2"))])).await.unwrap();
    assert_eq!(table(out).rows.len(), 2);
    assert_eq!(get(&m, 1).method, M::Delete);

    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "q", "error": {"message": "line 1: bad table; credential ibm-key"}})));
    let e = run(&m, "WatsonxDataPresto", "result_table", inp(vec![("host", t("lh.example.cloud")), ("api_key", secret("ibm-key")), ("query", t("SELECT 1"))])).await.unwrap_err().to_string();
    assert!(e.contains("bad table") && !e.contains("ibm-key"), "{e}");

    // credentials do not follow a nextUri to another host
    let m = MockTransport::new();
    m.push(presto(Some("https://attacker.example/v1/statement/x"), None, None));
    let e = run(&m, "WatsonxDataPresto", "result_table", inp(vec![("host", t("lh.example.cloud")), ("api_key", secret("k")), ("query", t("SELECT 1"))])).await.unwrap_err().to_string();
    assert!(e.contains("another host"), "{e}");
    assert_eq!(m.requests().len(), 1);
}

#[tokio::test]
async fn presto_is_read_only_and_validates_inputs_before_any_request() {
    let m = MockTransport::new();
    for q in ["INSERT INTO t VALUES (1)", "DROP TABLE t", "SELECT 1; DROP TABLE t", "CALL system.sync()", "EXPLAIN ANALYZE INSERT INTO t SELECT 1"] {
        let e = run(&m, "WatsonxDataPresto", "result_table", inp(vec![("host", t("lh.example.cloud")), ("api_key", secret("k")), ("query", t(q))])).await;
        assert!(e.is_err(), "{q} must be refused");
    }
    for q in ["SELECT 'drop table' AS s", "SHOW CREATE TABLE t", "WITH x AS (SELECT 1) SELECT * FROM x", "EXPLAIN SELECT 1"] {
        // refused only by the transport (nothing scripted), never by the gate
        let e = run(&m, "WatsonxDataPresto", "result_table", inp(vec![("host", t("lh.example.cloud")), ("api_key", secret("k")), ("query", t(q))])).await.unwrap_err().to_string();
        assert!(!e.contains("read-only"), "{q}: {e}");
    }
    let e = run(&MockTransport::new(), "WatsonxDataPresto", "result_table", inp(vec![("host", t("https://x/y")), ("api_key", secret("k")), ("query", t("SELECT 1"))])).await.unwrap_err().to_string();
    assert!(e.contains("bare host"), "{e}");
    let e = run(&MockTransport::new(), "WatsonxDataPresto", "result_table", inp(vec![("host", t("localhost")), ("api_key", secret("k")), ("query", t("SELECT 1"))])).await.unwrap_err().to_string();
    assert!(e.contains("blocked"), "{e}");
    let e = run(&MockTransport::new(), "WatsonxDataPresto", "result_table", inp(vec![("host", t("lh.example.cloud")), ("auth_mode", t("basic")), ("username", t("u")), ("query", t("SELECT 1"))])).await.unwrap_err().to_string();
    assert!(e.contains("User Name and Password"), "{e}");
}
