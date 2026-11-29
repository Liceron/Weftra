#![cfg(feature = "sql")]
mod common;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use nexura_connectors::connectors::sql::{InMemorySqlDriver, SqlConnector};
use nexura_connectors::security::StaticResolver;
use nexura_connectors::{Connector, Outcome};
use serde_json::{json, Value};

const DSN: &str = "postgres://app:s3cretPASSw0rd@db.example.com:5432/app?sslmode=require";

fn setup(resolver: StaticResolver) -> (H, InMemorySqlDriver) {
    let mut h = harness("database_dsn", DSN);
    h.env = h.env.clone().with_resolver(Arc::new(resolver));
    let drv = InMemorySqlDriver {
        columns: vec!["id".into(), "name".into()],
        rows: vec![vec![json!(1), json!("a")], vec![json!(2), json!("b")], vec![json!(3), json!("c")]],
        affected: 2,
        ..Default::default()
    };
    (h, drv)
}

fn public() -> StaticResolver {
    StaticResolver::new().with("db.example.com", &["93.184.216.34"])
}

#[tokio::test]
async fn query_runs_read_only_with_row_cap_and_pinned_ip() {
    let (h, drv) = setup(public());
    let c = SqlConnector::postgres_with(Arc::new(drv.clone()));
    let out = ok(run(&h, &c, &cfg(), "query", json!({"sql": "SELECT id, name FROM t WHERE id > $1", "args": [0], "max_rows": 2}), false).await);
    assert_eq!(out["data"]["columns"], json!(["id", "name"]));
    assert_eq!(out["data"]["rows"], json!([[1, "a"], [2, "b"]]));
    assert_eq!(out["data"]["row_count"], 2);
    assert_eq!(out["truncated"], true);
    assert_eq!(out["write"], false);
    let log = drv.log.lock();
    assert_eq!(log.connects, vec![("db.example.com".to_string(), "93.184.216.34".parse().unwrap())]);
    assert_eq!(log.reads[0], ("SELECT id, name FROM t WHERE id > $1".to_string(), vec![json!(0)], "BEGIN READ ONLY".to_string()));
    assert_eq!(log.closed, 1);
    assert!(log.writes.is_empty());
}

#[tokio::test]
async fn untruncated_default_cap_and_mysql_read_only_statement() {
    let (_, drv) = setup(public());
    let c = SqlConnector::mysql(Arc::new(drv.clone()));
    let mut h = harness("database_dsn", "mysql://u:p4ssword@db.example.com/app");
    h.env = h.env.clone().with_resolver(Arc::new(public()));
    let out = ok(run(&h, &c, &cfg(), "query", json!({"sql": "select 1"}), false).await);
    assert_eq!(out["truncated"], false);
    assert_eq!(out["data"]["row_count"], 3);
    assert_eq!(drv.log.lock().reads[0].2, "START TRANSACTION READ ONLY");
    assert_eq!(c.module_id(), "nexura.connectors.mysql");
}

#[tokio::test]
async fn non_read_queries_never_reach_the_driver() {
    let (h, drv) = setup(public());
    let c = SqlConnector::postgres_with(Arc::new(drv.clone()));
    for q in ["DELETE FROM t", "SELECT 1; DROP TABLE t", "SELECT pg_sleep(100)", "SELECT lo_import('/etc/passwd')", "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"] {
        let (code, _) = fail_code(run(&h, &c, &cfg(), "query", json!({"sql": q}), false).await);
        assert_eq!(code, "INVALID_PARAMS", "{q}");
    }
    assert!(drv.log.lock().connects.is_empty());
}

#[tokio::test]
async fn execute_needs_approval_runs_one_statement_and_reports_rows() {
    let (h, drv) = setup(public());
    let c = SqlConnector::postgres_with(Arc::new(drv.clone()));
    let p = json!({"sql": "UPDATE t SET name = $1 WHERE id = $2", "args": ["x", 1]});
    assert_eq!(fail_code(run(&h, &c, &cfg(), "execute", p.clone(), false).await).0, "APPROVAL_REQUIRED");
    assert!(drv.log.lock().connects.is_empty());
    let out = ok(run(&h, &c, &cfg(), "execute", p, true).await);
    assert_eq!(out["data"], json!({"rows_affected": 2}));
    assert_eq!(drv.log.lock().writes[0], ("UPDATE t SET name = $1 WHERE id = $2".to_string(), vec![json!("x"), json!(1)]));
    let (code, _) = fail_code(run(&h, &c, &cfg(), "execute", json!({"sql": "UPDATE t SET a=1; DROP TABLE t"}), true).await);
    assert_eq!(code, "INVALID_PARAMS");
    assert!(c.ops().iter().find(|o| o.name == "execute").unwrap().write);
    assert!(!c.ops().iter().find(|o| o.name == "query").unwrap().write);
}

#[tokio::test]
async fn limits() {
    let (h, drv) = setup(public());
    let c = SqlConnector::postgres_with(Arc::new(drv));
    for p in [
        json!({"sql": "select 1", "max_rows": 5001}),
        json!({"sql": "select 1", "max_rows": 0}),
        json!({"sql": "select 1", "args": vec![1; 101]}),
        json!({"sql": format!("select '{}'", "x".repeat(20000))}),
        json!({"sql": ""}),
    ] {
        assert_eq!(fail_code(run(&h, &c, &cfg(), "query", p, false).await).0, "INVALID_PARAMS");
    }
}

#[tokio::test]
async fn dsn_host_is_validated_by_the_outbound_policy() {
    for (resolver, expect) in [
        (StaticResolver::new().with("db.example.com", &["10.0.0.5"]), "SSRF_BLOCKED"),
        (StaticResolver::new().with("db.example.com", &["169.254.169.254"]), "SSRF_BLOCKED"),
        (StaticResolver::new().with("db.example.com", &["93.184.216.34", "127.0.0.1"]), "SSRF_BLOCKED"),
        (StaticResolver::new(), "SSRF_BLOCKED"),
    ] {
        let (h, drv) = setup(resolver);
        let c = SqlConnector::postgres_with(Arc::new(drv.clone()));
        assert_eq!(fail_code(run(&h, &c, &cfg(), "query", json!({"sql": "select 1"}), false).await).0, expect);
        assert!(drv.log.lock().connects.is_empty());
    }
    // an operator allow-list admits a private DB host, never metadata addresses
    let mut h = harness_with("database_dsn", DSN, &["db.example.com"]);
    h.env = h.env.clone().with_resolver(Arc::new(StaticResolver::new().with("db.example.com", &["10.0.0.5"])));
    let drv = InMemorySqlDriver::default();
    let c = SqlConnector::postgres_with(Arc::new(drv.clone()));
    ok(run(&h, &c, &cfg(), "query", json!({"sql": "select 1"}), false).await);
    assert_eq!(drv.log.lock().connects[0].1.to_string(), "10.0.0.5");
    let mut h = harness_with("database_dsn", DSN, &["db.example.com"]);
    h.env = h.env.clone().with_resolver(Arc::new(StaticResolver::new().with("db.example.com", &["169.254.169.254"])));
    assert_eq!(fail_code(run(&h, &c, &cfg(), "query", json!({"sql": "select 1"}), false).await).0, "SSRF_BLOCKED");
}

#[tokio::test]
async fn bad_dsns_are_refused() {
    for dsn in ["postgres://u:p@h1,h2/app", "postgres://u:p@db.example.com/app?host=evil.example", "not-a-url", "postgres://u:p@db.example.com:0/app"] {
        let h = harness("database_dsn", dsn);
        let drv = InMemorySqlDriver::default();
        let c = SqlConnector::postgres_with(Arc::new(drv.clone()));
        assert_eq!(fail_code(run(&h, &c, &cfg(), "query", json!({"sql": "select 1"}), false).await).0, "INVALID_PARAMS", "{dsn}");
        assert!(drv.log.lock().connects.is_empty());
    }
}

#[tokio::test]
async fn timeouts_map_to_timeout_for_reads_and_indeterminate_for_writes() {
    let (h, mut drv) = setup(public());
    drv.delay = Duration::from_secs(5);
    let c = SqlConnector::postgres_with(Arc::new(drv));
    let mut conf = cfg();
    conf.timeout_seconds = Some(0.1);
    assert_eq!(fail_code(run(&h, &c, &conf, "query", json!({"sql": "select 1"}), false).await).0, "TIMEOUT");
    match run(&h, &c, &conf, "execute", json!({"sql": "update t set a = 1"}), true).await {
        Outcome::Indeterminate { message } => assert!(message.contains("outcome unknown")),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn dsn_password_never_appears_in_failures() {
    let (h, drv) = setup(StaticResolver::new().with("db.example.com", &["10.0.0.5"]));
    let c = SqlConnector::postgres_with(Arc::new(drv));
    let o = run(&h, &c, &cfg(), "query", json!({"sql": "select 1"}), false).await;
    let s = format!("{o:?}");
    assert!(!s.contains("s3cretPASSw0rd"), "{s}");
    let _: Value = json!(null);
}
