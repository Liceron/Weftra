//! Optional loopback verification against disposable containers (all tests are `#[ignore]`).
//!
//! ```text
//! docker run -d --rm --name nexura-test-mysql -e MYSQL_ROOT_PASSWORD=nexura -p 127.0.0.1:53306:3306 mysql:8
//! # greenmail with the test certificate (tests/fixtures/tls) as its TLS keystore:
//! openssl pkcs12 -export -in tests/fixtures/tls/cert.pem -inkey tests/fixtures/tls/key.pem -out /tmp/ks.p12 -name greenmail -passout pass:changeit
//! docker run -d --rm --name nexura-test-mail -p 127.0.0.1:53993:3993 -p 127.0.0.1:53025:3025 -p 127.0.0.1:53465:3465 \
//!   -v /tmp/ks.p12:/certs/ks.p12:ro -e GREENMAIL_OPTS="-Dgreenmail.setup.test.all -Dgreenmail.hostname=0.0.0.0 \
//!   -Dgreenmail.users=nexura:s3cret@localhost -Dgreenmail.tls.keystore.file=/certs/ks.p12 -Dgreenmail.tls.keystore.password=changeit" greenmail/standalone
//! cargo test -p nexura-connectors --features mail,mysql --test live_loopback -- --ignored --test-threads=1
//! ```
//!
//! Nothing here reaches a network beyond 127.0.0.1.
#![cfg(all(feature = "mail", feature = "mysql"))]
mod common;
use std::sync::Arc;

use common::*;
use nexura_connectors::connectors::imap::{ImapConnector, TlsImapClient};
use nexura_connectors::connectors::mail::{SmtpConnector, TlsSmtpClient};
use nexura_connectors::connectors::mysql::SqlxMysqlFactory;
use nexura_connectors::connectors::sql::{SqlConnector, SqlDriverFactory};
use nexura_connectors::security::StaticResolver;
use nexura_connectors::ConnectorConfig;
use serde_json::json;

fn loopback(h: &mut H) {
    // "localhost" is allow-listed by name (IP literals in the list are ignored) and resolved to loopback.
    h.env = h.env.clone().with_allowed_hosts(["localhost"]).with_resolver(Arc::new(StaticResolver::new().with("localhost", &["127.0.0.1"])));
}

#[tokio::test]
#[ignore = "needs the nexura-test-mysql container on 127.0.0.1:53306"]
async fn mysql_read_only_row_cap_types_and_writes() {
    let mut h = harness("database_dsn", "mysql://root:nexura@localhost:53306/mysql");
    loopback(&mut h);
    let c = SqlConnector::mysql_sqlx();
    let conf = cfg();
    let sql = |s: &str| json!({"sql": s});
    ok(run(&h, &c, &conf, "execute", sql("CREATE DATABASE IF NOT EXISTS nexura_live"), true).await);
    ok(run(&h, &c, &conf, "execute", sql("DROP TABLE IF EXISTS nexura_live.t"), true).await);
    ok(run(
        &h,
        &c,
        &conf,
        "execute",
        sql("CREATE TABLE nexura_live.t (id INT PRIMARY KEY, big BIGINT UNSIGNED, flag BOOLEAN, price DECIMAL(10,2), ratio DOUBLE, name VARCHAR(40), doc JSON, d DATE, ts DATETIME, tm TIME, raw VARBINARY(8))"),
        true,
    )
    .await);
    for i in 1..=5 {
        let out = ok(run(
            &h,
            &c,
            &conf,
            "execute",
            json!({"sql": "INSERT INTO nexura_live.t VALUES (?, ?, ?, ?, ?, ?, ?, '2024-02-29', '2024-02-29 12:30:45', '10:20:30', X'DEAD')",
                   "args": [i, 18446744073709551615u64, i % 2 == 0, "12.50", 0.25, format!("n{i}"), "{\"k\": [1, 2]}"]}),
            true,
        )
        .await);
        assert_eq!(out["data"]["rows_affected"], 1);
    }
    // row cap: 5 rows exist, max_rows = 2 -> 2 rows + truncated
    let out = ok(run(&h, &c, &conf, "query", json!({"sql": "SELECT * FROM nexura_live.t ORDER BY id", "max_rows": 2}), false).await);
    assert_eq!(out["truncated"], true);
    assert_eq!(out["data"]["row_count"], 2);
    let row = &out["data"]["rows"][0];
    assert_eq!(out["data"]["columns"][0], "id");
    assert_eq!(row[0], 1);
    assert_eq!(row[1], 18446744073709551615u64);
    assert_eq!(row[2], false);
    assert_eq!(row[3], "12.50");
    assert_eq!(row[4], 0.25);
    assert_eq!(row[5], "n1");
    assert_eq!(row[6], json!({"k": [1, 2]}));
    assert_eq!(row[7], "2024-02-29");
    assert_eq!(row[8], "2024-02-29 12:30:45");
    assert_eq!(row[9], "10:20:30");
    assert_eq!(row[10], "dead");
    // a bound argument and exact row count
    let out = ok(run(&h, &c, &conf, "query", json!({"sql": "SELECT name FROM nexura_live.t WHERE id = ?", "args": [3]}), false).await);
    assert_eq!((out["truncated"].clone(), out["data"]["rows"].clone()), (json!(false), json!([["n3"]])));
    // SHOW / EXPLAIN go through the prepared-statement protocol too
    let out = ok(run(&h, &c, &conf, "query", json!({"sql": "SHOW TABLES FROM nexura_live"}), false).await);
    assert_eq!(out["data"]["rows"], json!([["t"]]));
    let out = ok(run(&h, &c, &conf, "query", json!({"sql": "EXPLAIN SELECT * FROM nexura_live.t WHERE id = 1"}), false).await);
    assert!(out["data"]["row_count"].as_u64().unwrap() >= 1, "{out}");
    let out = ok(run(&h, &c, &conf, "query", json!({"sql": "SHOW VARIABLES LIKE 'version'"}), false).await);
    assert_eq!(out["data"]["rows"][0][0], "version");
    // the connection really is READ ONLY: the server itself refuses a write inside the driver's transaction
    let mut driver = SqlxMysqlFactory.connect("mysql://root:nexura@localhost:53306/mysql", "127.0.0.1".parse().unwrap(), "localhost").await.unwrap();
    let e = driver.fetch("INSERT INTO nexura_live.t (id) VALUES (99)", &[], 10, std::time::Duration::from_secs(5), "START TRANSACTION READ ONLY").await.unwrap_err();
    assert!(e.message.contains("1792") || e.message.contains("SQLSTATE 25006"), "{e}");
    // ... and the failed attempt left nothing behind
    let rows = driver.fetch("SELECT COUNT(*) FROM nexura_live.t", &[], 10, std::time::Duration::from_secs(5), "START TRANSACTION READ ONLY").await.unwrap();
    assert_eq!(rows.rows, vec![vec![json!(5)]]);
    driver.close().await;
    // bad credentials map to AUTH_FAILED without echoing the password
    let mut bad = harness("database_dsn", "mysql://root:wrongpass@localhost:53306/mysql");
    loopback(&mut bad);
    let (code, msg) = fail_code(run(&bad, &c, &conf, "query", json!({"sql": "SELECT 1"}), false).await);
    assert_eq!(code, "AUTH_FAILED");
    assert!(!msg.contains("wrongpass"));
    ok(run(&h, &c, &conf, "execute", sql("DROP DATABASE nexura_live"), true).await);
}

const CERT_PEM: &str = include_str!("fixtures/tls/cert.pem");

fn cert_der() -> Vec<u8> {
    use base64::Engine;
    let body: String = CERT_PEM.lines().filter(|l| !l.starts_with("-----")).collect();
    base64::engine::general_purpose::STANDARD.decode(body).unwrap()
}

#[tokio::test]
#[ignore = "needs the nexura-test-mail (greenmail) container on 127.0.0.1:53993/53465"]
async fn smtp_send_then_imap_list_roundtrip() {
    let mut smtp_h = harness("smtp_login", "nexura:s3cret");
    loopback(&mut smtp_h);
    let smtp = SmtpConnector::with_client(Arc::new(TlsSmtpClient::new().with_extra_roots_der(vec![cert_der()]).unwrap().with_implicit_tls(true)));
    let subject = format!("live check {}", uuid::Uuid::new_v4().simple());
    let conf = ConnectorConfig::with_ref("cred1").extra("host", json!("localhost")).extra("port", json!(53465));
    let out = ok(run(&smtp_h, &smtp, &conf, "send_message", json!({"sender": "nexura@localhost", "to": ["nexura@localhost"], "subject": subject, "text": "héllo from the live check"}), true).await);
    assert_eq!(out["data"], json!({"accepted": 1}));

    let mut imap_h = harness("imap_login", "nexura:s3cret");
    loopback(&mut imap_h);
    let imap = ImapConnector::with_client(Arc::new(TlsImapClient::new().with_extra_roots_der(vec![cert_der()]).unwrap()));
    let conf = ConnectorConfig::with_ref("cred1").extra("host", json!("localhost")).extra("port", json!(53993));
    let out = ok(run(&imap_h, &imap, &conf, "list_messages", json!({"criteria": "ALL", "limit": 5}), false).await);
    let msgs = out["data"].as_array().unwrap();
    assert!(msgs.iter().any(|m| m["subject"] == json!(subject) && m["from"] == "[redacted]@localhost" && m["to"] == "[redacted]@localhost"), "{msgs:?}");
    // (the login name is a credential part, so the connector's redaction scrubs it from the address headers too)
    // EXAMINE + BODY.PEEK: listing must not mark the message seen
    let out = ok(run(&imap_h, &imap, &conf, "list_messages", json!({"criteria": "UNSEEN", "limit": 50}), false).await);
    assert!(out["data"].as_array().unwrap().iter().any(|m| m["subject"] == json!(subject)), "message was marked seen: {out}");
    let out = ok(run(&imap_h, &imap, &conf, "list_messages", json!({"criteria": "SEEN"}), false).await);
    assert!(!out["data"].as_array().unwrap().iter().any(|m| m["subject"] == json!(subject)));
    // wrong password and unknown mailbox
    let mut bad = harness("imap_login", "nexura:nope");
    loopback(&mut bad);
    assert_eq!(fail_code(run(&bad, &imap, &conf, "list_messages", json!({}), false).await).0, "AUTH_FAILED");
    assert_eq!(fail_code(run(&imap_h, &imap, &conf, "list_messages", json!({"mailbox": "NoSuchBox"}), false).await).0, "UPSTREAM_ERROR");
    // a client that does not trust the certificate refuses the connection
    let strict = ImapConnector::new();
    assert_eq!(fail_code(run(&imap_h, &strict, &conf, "list_messages", json!({}), false).await).0, "UPSTREAM_UNAVAILABLE");
}
