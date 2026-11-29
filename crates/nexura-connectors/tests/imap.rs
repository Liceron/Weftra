#![cfg(feature = "mail")]
mod common;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use nexura_connectors::connectors::imap::{imap_session, FakeImapClient, ImapConnector, ImapCriteria, ImapMessage, TlsImapClient};
use nexura_connectors::connectors::mail::{FakeSmtpClient, MailLogin, MailMessage, SmtpClient, TlsSmtpClient};
use nexura_connectors::security::StaticResolver;
use nexura_connectors::{build_manifest, ConnectorConfig, ConnectorError, ErrorCode};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    LoginNo,
    ExamineNo,
    ByeAfterLogin,
    HugeLiteral,
    Preauth,
    DropMidFetch,
    Flood,
}

/// Messages the scripted server holds: uid -> raw header block.
fn mailbox() -> Vec<(u32, String)> {
    vec![
        (3, "From: Old <old@x.test>\r\nTo: me@x.test\r\nSubject: oldest\r\nDate: Mon, 1 Jan 2024 00:00:00 +0000\r\n\r\n".into()),
        (5, "From: =?UTF-8?B?R3LDvMOf?= <g@x.test>\r\nTo: me@x.test\r\nSubject: =?UTF-8?Q?caf=C3=A9?=\r\n menu\r\nDate: Tue, 2 Jan 2024 00:00:00 +0000\r\n\r\n".into()),
        (9, "From: New <new@x.test>\r\nTo: me@x.test\r\nSubject: newest\r\nDate: Wed, 3 Jan 2024 00:00:00 +0000\r\n\r\n".into()),
    ]
}

/// A scripted IMAP server on one end of an in-memory pipe; returns every client line it saw.
async fn server(io: tokio::io::DuplexStream, mode: Mode) -> Vec<String> {
    let (r, mut w) = tokio::io::split(io);
    let mut r = BufReader::new(r);
    let mut log = Vec::new();
    let greeting: &[u8] = if mode == Mode::Preauth { b"* PREAUTH ready\r\n" } else { b"* OK [CAPABILITY IMAP4rev1] ready\r\n" };
    w.write_all(greeting).await.unwrap_or(());
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).await.unwrap() == 0 {
            return log;
        }
        let line = line.trim_end().to_string();
        log.push(line.clone());
        let (tag, rest) = line.split_once(' ').unwrap_or((&line, ""));
        let upper = rest.to_ascii_uppercase();
        if upper.starts_with("LOGIN") {
            // a literal login: `a1 LOGIN {n}` then the continuation
            if let Some(n) = rest.trim_end().strip_suffix('}').and_then(|t| t.rsplit_once('{')).and_then(|(_, n)| n.parse::<usize>().ok()) {
                w.write_all(b"+ go ahead\r\n").await.unwrap_or(());
                let mut buf = vec![0u8; n];
                r.read_exact(&mut buf).await.unwrap();
                log.push(format!("literal:{}", String::from_utf8_lossy(&buf)));
                let mut tail = String::new();
                r.read_line(&mut tail).await.unwrap();
                log.push(format!("tail:{}", tail.trim_end()));
            }
            match mode {
                Mode::LoginNo => w.write_all(format!("{tag} NO [AUTHENTICATIONFAILED] invalid credentials\r\n").as_bytes()).await.unwrap(),
                Mode::ByeAfterLogin => w.write_all(b"* BYE shutting down\r\n").await.unwrap(),
                _ => w.write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes()).await.unwrap(),
            }
        } else if upper.starts_with("EXAMINE") {
            if mode == Mode::Flood {
                // many legal-sized untagged lines: each under the line cap, together far over the session cap
                let filler = "x".repeat(1024 * 1024);
                for _ in 0..40 {
                    if w.write_all(format!("* FLAGS ({filler})\r\n").as_bytes()).await.is_err() {
                        break;
                    }
                }
                let _ = w.write_all(format!("{tag} OK done\r\n").as_bytes()).await;
            } else if mode == Mode::ExamineNo {
                w.write_all(format!("{tag} NO no such mailbox\r\n").as_bytes()).await.unwrap_or(());
            } else {
                w.write_all(format!("* 3 EXISTS\r\n* 0 RECENT\r\n* FLAGS (\\Seen)\r\n{tag} OK [READ-ONLY] EXAMINE completed\r\n").as_bytes()).await.unwrap_or(());
            }
        } else if upper.starts_with("UID SEARCH") {
            let ids: Vec<String> = mailbox().iter().map(|(u, _)| u.to_string()).collect();
            w.write_all(format!("* SEARCH {}\r\n{tag} OK SEARCH completed\r\n", ids.join(" ")).as_bytes()).await.unwrap_or(());
        } else if upper.starts_with("UID FETCH") {
            let uid: u32 = rest.split_whitespace().nth(2).unwrap().parse().unwrap();
            let (_, hdr) = mailbox().into_iter().find(|(u, _)| *u == uid).unwrap();
            if mode == Mode::HugeLiteral {
                w.write_all(b"* 1 FETCH (UID 9 BODY[HEADER.FIELDS (FROM TO SUBJECT DATE)] {99999999}\r\n").await.unwrap_or(());
            } else if mode == Mode::DropMidFetch {
                w.write_all(b"* 1 FETCH (UID 9 BODY[HEADER.FIELDS (FROM TO SUBJECT DATE)] {500}\r\npartial").await.unwrap_or(());
                return log;
            } else {
                w.write_all(format!("* 1 FETCH (UID {uid} BODY[HEADER.FIELDS (FROM TO SUBJECT DATE)] {{{}}}\r\n{hdr})\r\n{tag} OK FETCH completed\r\n", hdr.len()).as_bytes()).await.unwrap_or(());
            }
        } else if upper.starts_with("LOGOUT") {
            let _ = w.write_all(format!("* BYE bye\r\n{tag} OK LOGOUT completed\r\n").as_bytes()).await;
            return log;
        } else {
            w.write_all(format!("{tag} BAD unknown command\r\n").as_bytes()).await.unwrap_or(());
        }
    }
}

fn login() -> MailLogin {
    MailLogin { host: "imap.test".into(), port: 993, username: "user".into(), password: "pa55word".into(), timeout: Duration::from_secs(5), address: "93.184.216.34".parse().unwrap() }
}

async fn session(mode: Mode, login: MailLogin, mailbox_name: &str, criteria: ImapCriteria, limit: usize, max_bytes: usize) -> (Result<Vec<ImapMessage>, ConnectorError>, Vec<String>) {
    let (c, s) = tokio::io::duplex(64 * 1024);
    let srv = tokio::spawn(server(s, mode));
    let res = imap_session(Box::new(c), &login, mailbox_name, criteria, limit, max_bytes).await;
    let log = tokio::time::timeout(Duration::from_secs(3), srv).await.expect("server finished").unwrap();
    (res, log)
}

#[tokio::test]
async fn exact_dialogue_newest_first_with_decoded_headers() {
    let (res, log) = session(Mode::Normal, login(), "INBOX", ImapCriteria::Unseen, 20, 1_000_000).await;
    let msgs = res.unwrap();
    assert_eq!(
        log,
        [
            r#"a1 LOGIN "user" "pa55word""#,
            r#"a2 EXAMINE "INBOX""#,
            "a3 UID SEARCH UNSEEN",
            "a4 UID FETCH 9 (BODY.PEEK[HEADER.FIELDS (FROM TO SUBJECT DATE)])",
            "a5 UID FETCH 5 (BODY.PEEK[HEADER.FIELDS (FROM TO SUBJECT DATE)])",
            "a6 UID FETCH 3 (BODY.PEEK[HEADER.FIELDS (FROM TO SUBJECT DATE)])",
            "a7 LOGOUT",
        ]
    );
    assert_eq!(msgs.iter().map(|m| m.uid.as_str()).collect::<Vec<_>>(), ["9", "5", "3"]);
    assert_eq!(msgs[0].subject, "newest");
    assert_eq!(msgs[0].from, "New <new@x.test>");
    assert_eq!(msgs[1].from, "Grüß <g@x.test>");
    assert_eq!(msgs[1].subject, "café menu");
    assert_eq!(msgs[2].date, "Mon, 1 Jan 2024 00:00:00 +0000");
    // read-only: no mutating command was ever sent
    assert!(!log.iter().any(|l| l.contains("SELECT") || l.contains("STORE") || l.contains("EXPUNGE") || l.contains("DELETE") || l.contains("BODY[")), "{log:?}");
}

#[tokio::test]
async fn limit_takes_the_newest_and_criteria_is_forwarded() {
    let (res, log) = session(Mode::Normal, login(), "Archive/2024", ImapCriteria::Flagged, 2, 1_000_000).await;
    assert_eq!(res.unwrap().iter().map(|m| m.uid.as_str()).collect::<Vec<_>>(), ["9", "5"]);
    assert_eq!(log[1], r#"a2 EXAMINE "Archive/2024""#);
    assert_eq!(log[2], "a3 UID SEARCH FLAGGED");
    assert_eq!(log.iter().filter(|l| l.contains("UID FETCH")).count(), 2);
}

#[tokio::test]
async fn mailbox_names_are_utf7_encoded_and_quoted() {
    let (res, log) = session(Mode::Normal, login(), "Entwürfe & \\Co", ImapCriteria::All, 1, 1_000_000).await;
    res.unwrap();
    assert_eq!(log[1], r#"a2 EXAMINE "Entw&APw-rfe &- \\Co""#);
}

#[tokio::test]
async fn header_byte_budget_stops_the_listing() {
    let first = mailbox().into_iter().find(|(u, _)| *u == 9).unwrap().1.len();
    let (res, log) = session(Mode::Normal, login(), "INBOX", ImapCriteria::All, 20, first).await;
    let msgs = res.unwrap();
    assert_eq!(msgs.len(), 1, "second message pushes the total over the budget");
    assert_eq!(log.iter().filter(|l| l.contains("UID FETCH")).count(), 2);
}

#[tokio::test]
async fn non_ascii_credentials_are_sent_as_literals() {
    let mut l = login();
    l.password = "pässwörd".into();
    let (res, log) = session(Mode::Normal, l, "INBOX", ImapCriteria::All, 1, 1_000_000).await;
    res.unwrap();
    assert_eq!(log[0], r#"a1 LOGIN "user" {10}"#);
    assert_eq!(log[1], "literal:pässwörd");
}

#[tokio::test]
async fn login_rejection_is_auth_failed_and_leaks_nothing() {
    let (res, log) = session(Mode::LoginNo, login(), "INBOX", ImapCriteria::All, 1, 1_000_000).await;
    let e = res.unwrap_err();
    assert_eq!(e.code.as_str(), "AUTH_FAILED");
    assert!(!e.message.contains("pa55word") && !e.message.contains("invalid credentials"), "{}", e.message);
    assert_eq!(log.len(), 1, "nothing after a failed login: {log:?}");
}

#[tokio::test]
async fn control_characters_in_credentials_are_refused_before_sending() {
    let mut l = login();
    l.password = "a\r\nb".into();
    let (res, log) = session(Mode::Normal, l, "INBOX", ImapCriteria::All, 1, 1_000_000).await;
    assert_eq!(res.unwrap_err().code.as_str(), "MISSING_CREDENTIAL");
    assert!(log.is_empty(), "{log:?}");
}

#[tokio::test]
async fn protocol_failures_are_typed() {
    let (res, _) = session(Mode::ExamineNo, login(), "Nope", ImapCriteria::All, 1, 1_000_000).await;
    assert_eq!(res.unwrap_err().code.as_str(), "UPSTREAM_ERROR");
    let (res, _) = session(Mode::ByeAfterLogin, login(), "INBOX", ImapCriteria::All, 1, 1_000_000).await;
    assert_eq!(res.unwrap_err().code, ErrorCode::UpstreamUnavailable);
    let (res, _) = session(Mode::HugeLiteral, login(), "INBOX", ImapCriteria::All, 1, 1_000_000).await;
    assert_eq!(res.unwrap_err().code, ErrorCode::ResponseTooLarge);
    let (res, _) = session(Mode::DropMidFetch, login(), "INBOX", ImapCriteria::All, 1, 1_000_000).await;
    assert_eq!(res.unwrap_err().code, ErrorCode::UpstreamUnavailable);
    let (res, _) = session(Mode::Flood, login(), "INBOX", ImapCriteria::All, 1, 1_000_000).await;
    assert_eq!(res.unwrap_err().code, ErrorCode::ResponseTooLarge, "a flood of legal-sized lines is bounded per session");
    let (res, log) = session(Mode::Normal, login(), "bad\r\nname", ImapCriteria::All, 1, 1_000_000).await;
    assert_eq!(res.unwrap_err().code, ErrorCode::InvalidParams);
    assert!(log.is_empty());
}

#[tokio::test]
async fn preauth_greeting_skips_login() {
    let (res, log) = session(Mode::Preauth, login(), "INBOX", ImapCriteria::All, 1, 1_000_000).await;
    res.unwrap();
    assert!(!log.iter().any(|l| l.contains("LOGIN")), "{log:?}");
}

// ---- connector level (fake client) ---------------------------------------------------------------------

fn msg(n: u32) -> ImapMessage {
    ImapMessage { uid: n.to_string(), from: format!("f{n}@x.test"), to: "me@x.test".into(), subject: format!("s{n}"), date: "d".into() }
}

fn setup() -> (H, Arc<FakeImapClient>, ImapConnector) {
    let mut h = harness("imap_login", "user:pa55word");
    h.env = h.env.clone().with_resolver(Arc::new(StaticResolver::new().with("imap.example.com", &["93.184.216.34"]).with("imap.internal", &["10.0.0.9"])));
    let client = Arc::new(FakeImapClient::default());
    client.mailboxes.lock().insert("INBOX".into(), (0..5).map(msg).collect());
    let c = ImapConnector::with_client(client.clone());
    (h, client, c)
}

fn conf(host: &str) -> ConnectorConfig {
    cfg().extra("host", json!(host))
}

#[test]
fn manifest_is_read_only_with_the_python_limits() {
    let m = build_manifest(&ImapConnector::new());
    assert_eq!(m["module_id"], "nexura.connectors.imap");
    assert_eq!(m["capabilities"]["requires_approval"], false);
    let schema = m.to_string();
    for needle in ["list_messages", "imap_login", "\"writes\":false"] {
        assert!(schema.contains(needle), "{needle} missing from {schema}");
    }
}

#[tokio::test]
async fn lists_newest_messages_without_approval() {
    let (h, client, c) = setup();
    let out = ok(run(&h, &c, &conf("imap.example.com"), "list_messages", json!({"limit": 2}), false).await);
    assert_eq!(out["data"], json!([msg(4).to_json(), msg(3).to_json()]));
    assert_eq!(out["truncated"], true);
    assert_eq!(out["write"], false);
    assert_eq!(client.calls.lock()[0], ("INBOX".to_string(), ImapCriteria::Unseen, 2));
    let out = ok(run(&h, &c, &conf("imap.example.com"), "list_messages", json!({"limit": 50, "criteria": "ALL"}), false).await);
    assert_eq!(out["data"].as_array().unwrap().len(), 5);
    assert_eq!(out["truncated"], false);
}

#[tokio::test]
async fn validates_params_config_and_destination() {
    let (h, client, c) = setup();
    for p in [json!({"limit": 500}), json!({"limit": 0}), json!({"criteria": "ALL; DELETE"}), json!({"criteria": "unseen"}), json!({"mailbox": "INBOX\"\r\nA1 DELETE"}), json!({"mailbox": ""}), json!({"expunge": true})] {
        assert_eq!(fail_code(run(&h, &c, &conf("imap.example.com"), "list_messages", p.clone(), false).await).0, "INVALID_PARAMS", "{p}");
    }
    assert_eq!(fail_code(run(&h, &c, &cfg(), "list_messages", json!({}), false).await).0, "INVALID_CONFIG");
    assert_eq!(fail_code(run(&h, &c, &conf("imap.example.com").extra("port", json!(70000)), "list_messages", json!({}), false).await).0, "INVALID_CONFIG");
    assert_eq!(fail_code(run(&h, &c, &conf("imap.internal"), "list_messages", json!({}), false).await).0, "SSRF_BLOCKED");
    assert_eq!(fail_code(run(&h, &c, &conf("169.254.169.254"), "list_messages", json!({}), false).await).0, "SSRF_BLOCKED");
    let bad = harness("imap_login", "no-colon");
    assert_eq!(fail_code(run(&bad, &c, &conf("imap.example.com"), "list_messages", json!({}), false).await).0, "MISSING_CREDENTIAL");
    assert!(client.calls.lock().is_empty());
}

#[tokio::test]
async fn transport_errors_are_retried_with_backoff_then_surface() {
    let (h, client, c) = setup();
    client.errors.lock().extend([ConnectorError::transport("blip"), ConnectorError::timeout("slow")]);
    let out = ok(run(&h, &c, &conf("imap.example.com"), "list_messages", json!({"limit": 1}), false).await);
    assert_eq!(out["data"].as_array().unwrap().len(), 1);
    assert_eq!(client.calls.lock().len(), 3);
    assert_eq!(h.sleeper.waits(), [Duration::from_millis(250), Duration::from_millis(500)]);

    let (h, client, c) = setup();
    client.errors.lock().extend((0..5).map(|_| ConnectorError::transport("down pa55word")));
    let (code, message) = fail_code(run(&h, &c, &conf("imap.example.com"), "list_messages", json!({}), false).await);
    assert_eq!(code, "UPSTREAM_UNAVAILABLE");
    assert_eq!(client.calls.lock().len(), 3);
    assert!(!message.contains("pa55word"), "{message}");
}

#[tokio::test]
async fn auth_failures_are_not_retried() {
    let (h, client, c) = setup();
    client.errors.lock().push_back(ConnectorError::auth_failed("IMAP server rejected the login or request"));
    assert_eq!(fail_code(run(&h, &c, &conf("imap.example.com"), "list_messages", json!({}), false).await).0, "AUTH_FAILED");
    assert_eq!(client.calls.lock().len(), 1);
    assert!(h.sleeper.waits().is_empty());
}

#[tokio::test]
async fn pinned_ip_reaches_the_client() {
    struct Spy(parking_lot::Mutex<Vec<MailLogin>>);
    #[async_trait::async_trait]
    impl nexura_connectors::connectors::imap::ImapClient for Spy {
        async fn fetch(&self, login: &MailLogin, _m: &str, _c: ImapCriteria, _l: usize, _b: usize) -> Result<Vec<ImapMessage>, ConnectorError> {
            self.0.lock().push(login.clone());
            Ok(vec![])
        }
    }
    let (h, _, _) = setup();
    let spy = Arc::new(Spy(Default::default()));
    let c = ImapConnector::with_client(spy.clone());
    ok(run(&h, &c, &conf("imap.example.com"), "list_messages", json!({}), false).await);
    let l = spy.0.lock()[0].clone();
    assert_eq!((l.host.as_str(), l.port, l.username.as_str(), l.address.to_string()), ("imap.example.com", 993, "user", "93.184.216.34".to_string()));
}

// ---- real TLS handshakes over a loopback socket --------------------------------------------------------------

const CERT_PEM: &str = include_str!("fixtures/tls/cert.pem");
const KEY_PEM: &str = include_str!("fixtures/tls/key.pem");

fn pem_der(pem: &str) -> Vec<u8> {
    use base64::Engine;
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    base64::engine::general_purpose::STANDARD.decode(body).unwrap()
}

fn acceptor() -> tokio_rustls::TlsAcceptor {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cert = rustls::pki_types::CertificateDer::from(pem_der(CERT_PEM));
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(pem_der(KEY_PEM)));
    let cfg = rustls::ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions().unwrap().with_no_client_auth().with_single_cert(vec![cert], key).unwrap();
    tokio_rustls::TlsAcceptor::from(Arc::new(cfg))
}

/// Serve exactly one TLS connection with `script` and return the port.
async fn tls_listener<F, Fut>(script: F) -> u16
where
    F: FnOnce(tokio_rustls::server::TlsStream<tokio::net::TcpStream>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acc = acceptor();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        if let Ok(tls) = acc.accept(tcp).await {
            script(tls).await;
        }
    });
    port
}

async fn imap_over_tls(tls: tokio_rustls::server::TlsStream<tokio::net::TcpStream>) {
    let (c, s) = tokio::io::duplex(64 * 1024);
    let srv = tokio::spawn(server(s, Mode::Normal));
    let (mut tr, mut tw) = tokio::io::split(tls);
    let (mut sr, mut sw) = tokio::io::split(c);
    let a = tokio::spawn(async move { let _ = tokio::io::copy(&mut tr, &mut sw).await; });
    let b = tokio::spawn(async move { let _ = tokio::io::copy(&mut sr, &mut tw).await; let _ = tw.shutdown().await; });
    let _ = srv.await;
    a.abort();
    let _ = b.await;
}

fn login_for(host: &str, port: u16) -> MailLogin {
    MailLogin { host: host.into(), port, username: "user".into(), password: "pa55word".into(), timeout: Duration::from_secs(5), address: "127.0.0.1".parse().unwrap() }
}

#[tokio::test]
async fn tls_client_verifies_the_certificate_against_the_host_name() {
    let der = pem_der(CERT_PEM);
    // trusted anchor + matching name: handshake and listing succeed
    let port = tls_listener(imap_over_tls).await;
    let client = TlsImapClient::new().with_extra_roots_der(vec![der.clone()]).unwrap();
    let msgs = client.fetch_for_test(&login_for("localhost", port), "INBOX", ImapCriteria::Unseen, 3).await.unwrap();
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0].subject, "newest");

    // the public roots alone do not trust the self-signed certificate
    let port = tls_listener(imap_over_tls).await;
    let e = TlsImapClient::new().fetch_for_test(&login_for("localhost", port), "INBOX", ImapCriteria::Unseen, 3).await.unwrap_err();
    assert!(e.message.contains("TLS handshake"), "{e}");

    // a trusted certificate for another name is rejected
    let port = tls_listener(imap_over_tls).await;
    let client = TlsImapClient::new().with_extra_roots_der(vec![der]).unwrap();
    let e = client.fetch_for_test(&login_for("other.example", port), "INBOX", ImapCriteria::Unseen, 3).await.unwrap_err();
    assert!(e.message.contains("TLS handshake"), "{e}");

    assert!(TlsImapClient::new().with_extra_roots_der(vec![b"not a cert".to_vec()]).is_err());
}

#[tokio::test]
async fn smtp_tls_client_handshake_and_implicit_override() {
    let der = pem_der(CERT_PEM);
    let port = tls_listener(|tls| async move {
        let mut io = BufReader::new(tls);
        io.get_mut().write_all(b"220 mail.test ready\r\n").await.unwrap();
        loop {
            let mut line = String::new();
            if io.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let cmd = line.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
            let reply: &[u8] = match cmd.as_str() {
                "EHLO" => b"250-mail.test\r\n250 AUTH PLAIN\r\n",
                "AUTH" => b"235 ok\r\n",
                "MAIL" | "RCPT" => b"250 ok\r\n",
                "DATA" => {
                    io.get_mut().write_all(b"354 go\r\n").await.unwrap();
                    loop {
                        let mut l = String::new();
                        io.read_line(&mut l).await.unwrap();
                        if l == ".\r\n" {
                            break;
                        }
                    }
                    b"250 queued\r\n"
                }
                "QUIT" => return,
                _ => b"500 what\r\n",
            };
            io.get_mut().write_all(reply).await.unwrap();
        }
    })
    .await;
    let client = TlsSmtpClient::new().with_extra_roots_der(vec![der]).unwrap().with_implicit_tls(true);
    let message = MailMessage { sender: "a@x.test".into(), to: vec!["b@y.test".into()], subject: "Hi".into(), text: "hello".into(), html: None, message_id: "m@nexura.invalid".into() };
    client.send(&login_for("localhost", port), &message).await.unwrap();
    // silence the unused-import lint for the fake in builds that only run this file
    let _ = FakeSmtpClient::default();
}

trait FetchForTest {
    async fn fetch_for_test(&self, login: &MailLogin, mailbox: &str, criteria: ImapCriteria, limit: usize) -> Result<Vec<ImapMessage>, ConnectorError>;
}

impl FetchForTest for TlsImapClient {
    async fn fetch_for_test(&self, login: &MailLogin, mailbox: &str, criteria: ImapCriteria, limit: usize) -> Result<Vec<ImapMessage>, ConnectorError> {
        use nexura_connectors::connectors::imap::ImapClient;
        self.fetch(login, mailbox, criteria, limit, 1_000_000).await
    }
}
