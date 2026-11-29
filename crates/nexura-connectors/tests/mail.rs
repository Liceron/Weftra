#![cfg(feature = "mail")]
mod common;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use common::*;
use nexura_connectors::connectors::mail::{render_message, smtp_session, AsyncStream, FakeSmtpClient, MailLogin, MailMessage, SmtpConnector, Upgrade};
use nexura_connectors::security::StaticResolver;
use nexura_connectors::{ConnectorConfig, Outcome};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Implicit,
    StartTls,
    StartTlsNotOffered,
    AuthFail,
    RcptFail,
    DropAfterData,
}

/// A scripted SMTP server on one end of an in-memory pipe; returns every client line.
async fn server(io: tokio::io::DuplexStream, mode: Mode) -> Vec<String> {
    let (r, mut w) = tokio::io::split(io);
    let mut r = BufReader::new(r);
    let mut log = Vec::new();
    let mut upgraded = mode == Mode::Implicit;
    w.write_all(b"220 mail.test ready\r\n").await.unwrap();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).await.unwrap() == 0 {
            return log;
        }
        let line = line.trim_end().to_string();
        log.push(line.clone());
        let cmd = line.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
        match cmd.as_str() {
            "EHLO" if !upgraded && mode != Mode::StartTlsNotOffered => w.write_all(b"250-mail.test\r\n250 STARTTLS\r\n").await.unwrap(),
            "EHLO" if !upgraded => w.write_all(b"250 mail.test\r\n").await.unwrap(),
            "EHLO" => w.write_all(b"250-mail.test\r\n250 AUTH PLAIN LOGIN\r\n").await.unwrap(),
            "STARTTLS" => {
                upgraded = true;
                w.write_all(b"220 go ahead\r\n").await.unwrap()
            }
            "AUTH" if mode == Mode::AuthFail => w.write_all(b"535 5.7.8 bad credentials\r\n").await.unwrap(),
            "AUTH" => w.write_all(b"235 ok\r\n").await.unwrap(),
            "MAIL" => w.write_all(b"250 ok\r\n").await.unwrap(),
            "RCPT" if mode == Mode::RcptFail => w.write_all(b"550 no such user\r\n").await.unwrap(),
            "RCPT" => w.write_all(b"250 ok\r\n").await.unwrap(),
            "DATA" => {
                w.write_all(b"354 go\r\n").await.unwrap();
                let mut data = String::new();
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).await.unwrap() == 0 {
                        return log;
                    }
                    if l == ".\r\n" {
                        break;
                    }
                    data.push_str(&l);
                }
                log.push(data);
                if mode == Mode::DropAfterData {
                    return log;
                }
                w.write_all(b"250 queued\r\n").await.unwrap();
            }
            "QUIT" => {
                let _ = w.write_all(b"221 bye\r\n").await;
                return log;
            }
            _ => w.write_all(b"500 what\r\n").await.unwrap(),
        }
    }
}

fn login() -> MailLogin {
    MailLogin { host: "mail.test".into(), port: 465, username: "user".into(), password: "pa55word".into(), timeout: Duration::from_secs(5), address: "93.184.216.34".parse().unwrap() }
}

fn msg(html: Option<&str>) -> MailMessage {
    MailMessage { sender: "a@x.test".into(), to: vec!["b@y.test".into(), "c@y.test".into()], subject: "Hi".into(), text: "hello world".into(), html: html.map(str::to_string), message_id: "abc123@nexura.invalid".into() }
}

fn identity() -> Upgrade {
    Box::new(|s: Box<dyn AsyncStream>| Box::pin(async move { Ok(s) }))
}

async fn session(mode: Mode, m: MailMessage) -> (nexura_connectors::error::Result<()>, Vec<String>) {
    let (c, s) = tokio::io::duplex(64 * 1024);
    let srv = tokio::spawn(server(s, mode));
    let res = smtp_session(Box::new(c), mode == Mode::Implicit, &identity(), &login(), &m, "Tue, 14 Nov 2023 22:13:20 +0000", "nexura").await;
    let log = tokio::time::timeout(Duration::from_secs(2), srv).await.expect("server finished").unwrap();
    (res, log)
}

#[tokio::test]
async fn implicit_tls_session_exact_dialogue() {
    let (res, log) = session(Mode::Implicit, msg(None)).await;
    res.unwrap();
    let auth = format!("AUTH PLAIN {}", base64::engine::general_purpose::STANDARD.encode("\0user\0pa55word"));
    assert_eq!(&log[..6], &["EHLO nexura", auth.as_str(), "MAIL FROM:<a@x.test>", "RCPT TO:<b@y.test>", "RCPT TO:<c@y.test>", "DATA"]);
    let data = &log[6];
    assert!(data.contains("From: a@x.test\r\nTo: b@y.test, c@y.test\r\nSubject: Hi\r\nDate: Tue, 14 Nov 2023 22:13:20 +0000\r\nMessage-ID: <abc123@nexura.invalid>\r\n"), "{data}");
    assert!(data.contains("Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8gd29ybGQ=\r\n"), "{data}");
    assert_eq!(log.last().unwrap(), "QUIT");
}

#[tokio::test]
async fn starttls_precedes_authentication() {
    let (res, log) = session(Mode::StartTls, msg(Some("<b>hi</b>"))).await;
    res.unwrap();
    assert_eq!(&log[..3], &["EHLO nexura", "STARTTLS", "EHLO nexura"]);
    assert!(log[3].starts_with("AUTH PLAIN "));
    assert!(log.iter().position(|l| l == "STARTTLS").unwrap() < log.iter().position(|l| l.starts_with("AUTH")).unwrap());
    let data = log.iter().find(|l| l.contains("multipart/alternative")).expect("multipart body");
    assert!(data.contains("Content-Type: text/html; charset=utf-8") && data.contains("PGI+aGk8L2I+"), "{data}");
}

#[tokio::test]
async fn refuses_to_authenticate_without_starttls() {
    let (res, log) = session(Mode::StartTlsNotOffered, msg(None)).await;
    let e = res.unwrap_err();
    assert!(e.message.contains("STARTTLS"), "{}", e.message);
    assert!(!log.iter().any(|l| l.starts_with("AUTH")), "credentials must never be sent in clear text: {log:?}");
}

#[tokio::test]
async fn auth_rejection_and_recipient_rejection_are_typed() {
    let (res, _) = session(Mode::AuthFail, msg(None)).await;
    let e = res.unwrap_err();
    assert_eq!(e.code.as_str(), "AUTH_FAILED");
    assert!(!e.message.contains("pa55word"));
    let (res, log) = session(Mode::RcptFail, msg(None)).await;
    let e = res.unwrap_err();
    assert_eq!(e.code.as_str(), "UPSTREAM_ERROR");
    assert!(e.message.contains("550"));
    assert!(!log.iter().any(|l| l == "DATA"));
}

#[tokio::test]
async fn connection_loss_after_data_is_indeterminate() {
    let (res, _) = session(Mode::DropAfterData, msg(None)).await;
    let e = res.unwrap_err();
    assert_eq!(e.code.as_str(), "INDETERMINATE_EFFECT", "{e}");
}

#[test]
fn headers_are_encoded_and_messages_are_ascii_safe() {
    let mut m = msg(None);
    m.subject = "Grüße".into();
    let out = render_message(&m, "d");
    assert!(out.contains("Subject: =?UTF-8?B?R3LDvMOfZQ==?="), "{out}");
    assert!(out.is_ascii());
    assert!(!out.contains("\r\n.\r\n"));
}

// ---- connector level (fake client) ---------------------------------------------------------------------

fn setup() -> (H, Arc<FakeSmtpClient>, SmtpConnector) {
    let mut h = harness("smtp_login", "user:pa55word");
    h.env = h.env.clone().with_resolver(Arc::new(StaticResolver::new().with("smtp.example.com", &["93.184.216.34"]).with("smtp.internal", &["10.0.0.9"])));
    let client = Arc::new(FakeSmtpClient::default());
    let c = SmtpConnector::with_client(client.clone());
    (h, client, c)
}

fn conf(host: &str) -> ConnectorConfig {
    cfg().extra("host", json!(host))
}

fn params() -> serde_json::Value {
    json!({"sender": "me@x.test", "to": ["you@y.test"], "subject": "Hi", "text": "body"})
}

#[tokio::test]
async fn connector_sends_through_the_pinned_ip_with_a_stable_message_id() {
    let (h, client, c) = setup();
    let out = ok(run(&h, &c, &conf("smtp.example.com"), "send_message", params(), true).await);
    assert_eq!(out["data"], json!({"accepted": 1}));
    {
        let sent = client.sent.lock();
        let (login, m) = &sent[0];
        assert_eq!((login.host.as_str(), login.port, login.username.as_str(), login.address.to_string()), ("smtp.example.com", 465, "user", "93.184.216.34".to_string()));
        assert_eq!(m.sender, "me@x.test");
        assert!(m.message_id.ends_with("@nexura.invalid") && m.message_id.len() > 20);
    }
    // the same step idempotency key gives the same Message-ID (receivers can dedupe a replay)
    ok(run(&h, &c, &conf("smtp.example.com").extra("port", json!(587)), "send_message", params(), true).await);
    let sent = client.sent.lock();
    assert_eq!(sent[0].1.message_id, sent[1].1.message_id);
    assert_eq!(sent[1].0.port, 587);
}

#[tokio::test]
async fn connector_validates_input_credentials_and_destination() {
    let (h, client, c) = setup();
    assert_eq!(fail_code(run(&h, &c, &conf("smtp.example.com"), "send_message", params(), false).await).0, "APPROVAL_REQUIRED");
    for p in [
        json!({"sender": "me@x.test", "to": ["bad address"], "subject": "s", "text": "t"}),
        json!({"sender": "me@x.test\r\nBcc: evil@z.test", "to": ["a@b.c"], "subject": "s", "text": "t"}),
        json!({"sender": "me@x.test", "to": ["a@b.c"], "subject": "s\r\nBcc: evil@z.test", "text": "t"}),
        json!({"sender": "me@x.test", "to": [], "subject": "s", "text": "t"}),
        json!({"sender": "me@x.test", "to": vec!["a@b.c"; 51], "subject": "s", "text": "t"}),
        json!({"sender": "me@x.test", "to": ["a@b.c"], "subject": "x".repeat(501), "text": "t"}),
        json!({"sender": "me@x.test", "to": ["a@b.c"], "subject": "s", "text": "x".repeat(200_001)}),
    ] {
        assert_eq!(fail_code(run(&h, &c, &conf("smtp.example.com"), "send_message", p, true).await).0, "INVALID_PARAMS");
    }
    assert_eq!(fail_code(run(&h, &c, &cfg(), "send_message", params(), true).await).0, "INVALID_CONFIG");
    assert_eq!(fail_code(run(&h, &c, &conf("smtp.internal"), "send_message", params(), true).await).0, "SSRF_BLOCKED");
    assert_eq!(fail_code(run(&h, &c, &conf("nowhere.example"), "send_message", params(), true).await).0, "SSRF_BLOCKED");
    let bad = harness("smtp_login", "no-colon");
    assert_eq!(fail_code(run(&bad, &c, &conf("smtp.example.com"), "send_message", params(), true).await).0, "MISSING_CREDENTIAL");
    assert!(client.sent.lock().is_empty());
}

#[tokio::test]
async fn client_errors_surface_with_codes() {
    let (h, client, c) = setup();
    *client.error.lock() = Some(nexura_connectors::ConnectorError::indeterminate("SMTP timed out after DATA"));
    assert!(matches!(run(&h, &c, &conf("smtp.example.com"), "send_message", params(), true).await, Outcome::Indeterminate { .. }));
    *client.error.lock() = Some(nexura_connectors::ConnectorError::auth_failed("SMTP server rejected the credential"));
    assert_eq!(fail_code(run(&h, &c, &conf("smtp.example.com"), "send_message", params(), true).await).0, "AUTH_FAILED");
}
