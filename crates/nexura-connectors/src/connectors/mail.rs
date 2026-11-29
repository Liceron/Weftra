//! SMTP send connector (feature `mail`): a small SMTP client over `tokio` + `rustls`.
//!
//! * `nexura.connectors.smtp` (`smtp_login` credential = `username:password`, config `host`,
//!   optional `port`): implicit TLS on port 465, otherwise plaintext greeting + `STARTTLS`
//!   (the session never authenticates before TLS is up). The host is resolved once, every
//!   address is validated by the outbound policy and the TCP connection goes to the validated
//!   IP while the certificate is verified against the original host name.
//! * The send is never retried; a failure after the message body started to flow is an
//!   indeterminate effect (the server may have accepted it).
//! * IMAP (`nexura.connectors.imap`, a read-only header listing) lives in the sibling
//!   [`super::imap`] module and shares this module's stream, login and TLS plumbing.
//!
//! Protocol: RFC 5321 (SMTP), RFC 3207 (STARTTLS), RFC 4954 (AUTH PLAIN / LOGIN), RFC 2047.

use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::connector::{Call, Connector, OpDef};
use crate::error::{ConnectorError, ErrorCode, Result};
use crate::http::result_data;
use crate::params::{Field, Item, ParamSpec, Params};
use crate::security::{resolve_validated, Resolver, SystemResolver};

/// Body cap per part in bytes.
pub const MAX_BODY_BYTES: usize = 200_000;

/// A byte stream (plain TCP, TLS or a test pipe).
pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

/// Resolved server settings and login for one send.
#[derive(Debug, Clone)]
pub struct MailLogin {
    /// Host name (TLS verification name and EHLO peer).
    pub host: String,
    /// Port.
    pub port: u16,
    /// Username.
    pub username: String,
    /// Password.
    pub password: String,
    /// Whole-session timeout.
    pub timeout: Duration,
    /// Validated IP to connect to.
    pub address: IpAddr,
}

/// A message ready to send.
#[derive(Debug, Clone, PartialEq)]
pub struct MailMessage {
    /// Envelope and header sender.
    pub sender: String,
    /// Recipients.
    pub to: Vec<String>,
    /// Subject (single line).
    pub subject: String,
    /// Plain text body.
    pub text: String,
    /// Optional HTML alternative.
    pub html: Option<String>,
    /// Message-ID (without angle brackets).
    pub message_id: String,
}

/// Delivers one message.
#[async_trait]
pub trait SmtpClient: Send + Sync {
    /// Send or fail with a typed connector error.
    async fn send(&self, login: &MailLogin, message: &MailMessage) -> Result<()>;
}

fn b64_wrapped(data: &[u8]) -> String {
    let enc = B64.encode(data);
    enc.as_bytes().chunks(76).map(|c| std::str::from_utf8(c).expect("ascii")).collect::<Vec<_>>().join("\r\n")
}

/// RFC 2047 encoded-word for non-ASCII header text.
fn encode_header(s: &str) -> String {
    if s.is_ascii() {
        s.to_string()
    } else {
        format!("=?UTF-8?B?{}?=", B64.encode(s.as_bytes()))
    }
}

/// Render the RFC 5322 message (base64 bodies, so no dot-stuffing or line-length hazards).
pub fn render_message(m: &MailMessage, date: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!("From: {}\r\nTo: {}\r\nSubject: {}\r\nDate: {date}\r\nMessage-ID: <{}>\r\nMIME-Version: 1.0\r\n", m.sender, m.to.join(", "), encode_header(&m.subject), m.message_id));
    let part = |ct: &str, body: &str| format!("Content-Type: {ct}; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n", b64_wrapped(body.as_bytes()));
    match &m.html {
        None => out.push_str(&part("text/plain", &m.text)),
        Some(html) => {
            let boundary = format!("nexura-{}", m.message_id.chars().filter(|c| c.is_ascii_alphanumeric()).take(24).collect::<String>());
            out.push_str(&format!("Content-Type: multipart/alternative; boundary=\"{boundary}\"\r\n\r\n"));
            out.push_str(&format!("--{boundary}\r\n{}--{boundary}\r\n{}--{boundary}--\r\n", part("text/plain", &m.text), part("text/html", html)));
        }
    }
    out
}

struct Reply {
    code: u16,
    lines: Vec<String>,
}

struct Smtp {
    io: BufReader<Box<dyn AsyncStream>>,
}

fn io_err(e: std::io::Error) -> ConnectorError {
    if e.kind() == std::io::ErrorKind::TimedOut {
        ConnectorError::timeout("SMTP timed out")
    } else {
        ConnectorError::transport("SMTP connection failed")
    }
}

impl Smtp {
    fn new(s: Box<dyn AsyncStream>) -> Self {
        Self { io: BufReader::new(s) }
    }

    async fn reply(&mut self) -> Result<Reply> {
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            let n = (&mut self.io).take(4096).read_line(&mut line).await.map_err(io_err)?;
            if n == 0 {
                return Err(ConnectorError::transport("SMTP connection closed by server"));
            }
            let line = line.trim_end_matches(['\r', '\n']).to_string();
            let code: u16 = line.get(..3).and_then(|c| c.parse().ok()).ok_or_else(|| ConnectorError::upstream("malformed SMTP reply"))?;
            let more = line.as_bytes().get(3) == Some(&b'-');
            lines.push(line.get(4..).unwrap_or("").to_string());
            if !more {
                return Ok(Reply { code, lines });
            }
            if lines.len() > 100 {
                return Err(ConnectorError::upstream("SMTP reply too long"));
            }
        }
    }

    async fn send_line(&mut self, line: &str) -> Result<()> {
        self.io.get_mut().write_all(format!("{line}\r\n").as_bytes()).await.map_err(io_err)?;
        self.io.get_mut().flush().await.map_err(io_err)
    }

    async fn cmd(&mut self, line: &str, expect: &[u16]) -> Result<Reply> {
        self.send_line(line).await?;
        let r = self.reply().await?;
        if expect.contains(&r.code) {
            Ok(r)
        } else {
            Err(ConnectorError::upstream(format!("SMTP server rejected {} (code {})", line.split_whitespace().next().unwrap_or("command"), r.code)))
        }
    }

    async fn ehlo(&mut self, name: &str) -> Result<Vec<String>> {
        Ok(self.cmd(&format!("EHLO {name}"), &[250]).await?.lines.into_iter().map(|l| l.to_ascii_uppercase()).collect())
    }
}

/// Upgrade hook: wraps the plaintext stream in TLS (identity in tests).
pub type Upgrade = Box<dyn Fn(Box<dyn AsyncStream>) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Box<dyn AsyncStream>>> + Send>> + Send + Sync>;

/// Run one SMTP session over `stream`. `implicit_tls` means the stream is already encrypted;
/// otherwise `STARTTLS` is issued and `upgrade` wraps the stream before authenticating.
pub async fn smtp_session(stream: Box<dyn AsyncStream>, implicit_tls: bool, upgrade: &Upgrade, login: &MailLogin, msg: &MailMessage, date: &str, helo: &str) -> Result<()> {
    let mut s = Smtp::new(stream);
    let greet = s.reply().await?;
    if greet.code != 220 {
        return Err(ConnectorError::upstream(format!("SMTP server refused the connection (code {})", greet.code)));
    }
    let mut caps = s.ehlo(helo).await?;
    if !implicit_tls {
        if !caps.iter().any(|c| c.starts_with("STARTTLS")) {
            return Err(ConnectorError::upstream("SMTP server does not offer STARTTLS; refusing to send credentials in clear text"));
        }
        s.cmd("STARTTLS", &[220]).await?;
        if !s.io.buffer().is_empty() {
            return Err(ConnectorError::upstream("unexpected data before the TLS handshake"));
        }
        let inner = s.io.into_inner();
        let upgraded = upgrade(inner).await.map_err(|_| ConnectorError::transport("TLS handshake with the SMTP server failed"))?;
        s = Smtp::new(upgraded);
        caps = s.ehlo(helo).await?;
    }
    let auth_line = caps.iter().find(|c| c.starts_with("AUTH ")).cloned().unwrap_or_default();
    let mechs: Vec<&str> = auth_line.split_whitespace().skip(1).collect();
    let auth_err = |code: u16| if code == 535 || code == 534 || code == 530 { ConnectorError::auth_failed("SMTP server rejected the credential") } else { ConnectorError::upstream(format!("SMTP authentication failed (code {code})")) };
    if mechs.contains(&"PLAIN") || mechs.is_empty() {
        let blob = B64.encode(format!("\0{}\0{}", login.username, login.password));
        s.send_line(&format!("AUTH PLAIN {blob}")).await?;
        let r = s.reply().await?;
        if r.code != 235 {
            return Err(auth_err(r.code));
        }
    } else if mechs.contains(&"LOGIN") {
        s.send_line("AUTH LOGIN").await?;
        if s.reply().await?.code != 334 {
            return Err(auth_err(0));
        }
        s.send_line(&B64.encode(&login.username)).await?;
        if s.reply().await?.code != 334 {
            return Err(auth_err(0));
        }
        s.send_line(&B64.encode(&login.password)).await?;
        let r = s.reply().await?;
        if r.code != 235 {
            return Err(auth_err(r.code));
        }
    } else {
        return Err(ConnectorError::upstream("SMTP server offers no supported AUTH mechanism (PLAIN, LOGIN)"));
    }
    s.cmd(&format!("MAIL FROM:<{}>", msg.sender), &[250]).await?;
    for r in &msg.to {
        s.cmd(&format!("RCPT TO:<{r}>"), &[250, 251]).await?;
    }
    s.cmd("DATA", &[354]).await?;
    // From here on the server may have accepted the message: failures are indeterminate.
    let body = render_message(msg, date);
    let sent: Result<()> = async {
        s.io.get_mut().write_all(body.as_bytes()).await.map_err(io_err)?;
        s.io.get_mut().write_all(b".\r\n").await.map_err(io_err)?;
        s.io.get_mut().flush().await.map_err(io_err)?;
        let r = s.reply().await?;
        if r.code == 250 {
            Ok(())
        } else if r.code >= 500 {
            Err(ConnectorError::upstream(format!("SMTP server rejected the message (code {})", r.code)))
        } else {
            Err(ConnectorError::indeterminate(format!("SMTP replied {} after DATA; delivery outcome unknown", r.code)))
        }
    }
    .await;
    match sent {
        Ok(()) => {
            let _ = s.send_line("QUIT").await;
            Ok(())
        }
        Err(e) if matches!(e.code, ErrorCode::Timeout | ErrorCode::UpstreamUnavailable) => {
            Err(ConnectorError::indeterminate(format!("SMTP failed after the message body was sent ({}); delivery outcome unknown", e.code.as_str())))
        }
        Err(e) => Err(e),
    }
}

/// Production client: TCP to the pinned IP, rustls (ring, webpki roots), verified against the host name.
///
/// Extra trust anchors (a private CA or a pinned self-signed certificate) can be added with
/// [`TlsSmtpClient::with_extra_roots_der`]; they are *added to* the public roots, never replace
/// verification. `with_implicit_tls` overrides the "port 465 means implicit TLS" rule (for
/// SMTPS on a non-standard port).
#[derive(Debug, Clone, Default)]
pub struct TlsSmtpClient {
    extra_roots: Vec<Vec<u8>>,
    implicit_tls: Option<bool>,
}

impl TlsSmtpClient {
    /// Client trusting the public web PKI roots only.
    pub fn new() -> Self {
        Self::default()
    }

    /// Additionally trust these DER-encoded certificates as anchors.
    pub fn with_extra_roots_der(mut self, roots: Vec<Vec<u8>>) -> Result<Self> {
        tls_config(&roots)?;
        self.extra_roots = roots;
        Ok(self)
    }

    /// Force implicit TLS (`true`) or STARTTLS (`false`) regardless of the port.
    pub fn with_implicit_tls(mut self, implicit: bool) -> Self {
        self.implicit_tls = Some(implicit);
        self
    }
}

/// rustls client config: webpki roots plus `extra_roots` (DER). Shared by SMTP and IMAP.
pub(crate) fn tls_config(extra_roots: &[Vec<u8>]) -> Result<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for der in extra_roots {
        roots.add(rustls::pki_types::CertificateDer::from(der.clone())).map_err(|_| ConnectorError::invalid_config("extra TLS root is not a valid DER certificate"))?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

#[async_trait]
impl SmtpClient for TlsSmtpClient {
    async fn send(&self, login: &MailLogin, message: &MailMessage) -> Result<()> {
        let cfg = tls_config(&self.extra_roots)?;
        let name = rustls::pki_types::ServerName::try_from(login.host.clone()).map_err(|_| ConnectorError::invalid_config("config 'host' is not a valid server name"))?;
        let implicit = self.implicit_tls.unwrap_or(login.port == 465);
        let date = chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S +0000").to_string();
        let work = async {
            let tcp = TcpStream::connect((login.address, login.port)).await.map_err(|_| ConnectorError::transport("SMTP connection failed"))?;
            let connector = tokio_rustls::TlsConnector::from(cfg);
            let (stream, upgrade): (Box<dyn AsyncStream>, Upgrade) = if implicit {
                let tls = connector.connect(name.clone(), tcp).await.map_err(|_| ConnectorError::transport("TLS handshake with the SMTP server failed"))?;
                (Box::new(tls), Box::new(|s| Box::pin(async move { Ok(s) })))
            } else {
                let (c2, n2) = (connector.clone(), name.clone());
                (
                    Box::new(tcp),
                    Box::new(move |s: Box<dyn AsyncStream>| {
                        let (c, n) = (c2.clone(), n2.clone());
                        Box::pin(async move { Ok(Box::new(c.connect(n, s).await?) as Box<dyn AsyncStream>) })
                    }),
                )
            };
            smtp_session(stream, implicit, &upgrade, login, message, &date, "nexura").await
        };
        match tokio::time::timeout(login.timeout, work).await {
            Ok(r) => r,
            Err(_) => Err(ConnectorError::timeout("SMTP timed out")),
        }
    }
}

/// Test fake: records messages instead of sending them.
#[derive(Default)]
pub struct FakeSmtpClient {
    /// `(login, message)` pairs.
    pub sent: parking_lot::Mutex<Vec<(MailLogin, MailMessage)>>,
    /// When set, every send fails with this error.
    pub error: parking_lot::Mutex<Option<ConnectorError>>,
}

#[async_trait]
impl SmtpClient for FakeSmtpClient {
    async fn send(&self, login: &MailLogin, message: &MailMessage) -> Result<()> {
        if let Some(e) = self.error.lock().clone() {
            return Err(e);
        }
        self.sent.lock().push((login.clone(), message.clone()));
        Ok(())
    }
}

fn valid_address(a: &str) -> bool {
    let bad = |c: char| c.is_whitespace() || matches!(c, '<' | '>' | ',' | ';' | '\r' | '\n');
    match a.split_once('@') {
        Some((l, d)) => !l.is_empty() && !d.is_empty() && !l.contains(bad) && !d.contains(bad) && !d.contains('@'),
        None => false,
    }
}

/// SMTP send connector.
pub struct SmtpConnector {
    ops: Vec<OpDef>,
    client: Arc<dyn SmtpClient>,
}

impl SmtpConnector {
    /// Connector over the real TLS client.
    pub fn new() -> Self {
        Self::with_client(Arc::new(TlsSmtpClient::new()))
    }

    /// Connector over a custom client (tests, relays).
    pub fn with_client(client: Arc<dyn SmtpClient>) -> Self {
        Self {
            client,
            ops: vec![OpDef::write(
                "send_message",
                "Send an email over SMTP (TLS)",
                ParamSpec::new(vec![
                    Field::string("sender").max(320).required(),
                    Field::array("to", Item::Str(Some(320))).range(1, 50).required(),
                    Field::string("subject").max(500).required(),
                    Field::string("text").max(MAX_BODY_BYTES as i64).required(),
                    Field::string("html").max(MAX_BODY_BYTES as i64),
                ]),
            )],
        }
    }
}

impl Default for SmtpConnector {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Connector for SmtpConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.smtp"
    }
    fn title(&self) -> &str {
        "Email (SMTP send)"
    }
    fn description(&self) -> &str {
        "SMTP over TLS. Credential 'username:password'; config 'host' (and optional 'port')."
    }
    fn credential_type(&self) -> &str {
        "smtp_login"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }

    async fn run(&self, _op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let sender = p.req_str("sender")?.to_string();
        let to: Vec<String> = p.arr("to").map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        if !std::iter::once(&sender).chain(to.iter()).all(|a| valid_address(a)) {
            return Err(ConnectorError::invalid_params("invalid email address"));
        }
        let subject = p.req_str("subject")?.to_string();
        if subject.contains(['\r', '\n']) {
            return Err(ConnectorError::invalid_params("subject must be a single line"));
        }
        let host = call.cfg.extra_str("host").filter(|h| !h.is_empty()).ok_or_else(|| ConnectorError::invalid_config("config 'host' is required"))?.to_string();
        let port = call.cfg.extra.get("port").and_then(Value::as_u64).filter(|p| (1..=65535).contains(p)).unwrap_or(465) as u16;
        let (user, password) = match call.secret.split_once(':') {
            Some((u, pw)) if !u.is_empty() && !pw.is_empty() => (u.to_string(), pw.to_string()),
            _ => return Err(ConnectorError::missing_credential("credential must be 'username:password'")),
        };
        let resolver: Arc<dyn Resolver> = call.env.resolver.clone().unwrap_or_else(|| Arc::new(SystemResolver));
        let ips = resolve_validated(&host, port, &call.http.allowed_hosts, resolver.as_ref()).await?;
        let message_id = match &call.ctx.idempotency_key {
            Some(k) => format!("{}@nexura.invalid", &hex::encode(Sha256::digest(k.as_bytes()))[..32]),
            None => format!("{}@nexura.invalid", uuid::Uuid::new_v4().simple()),
        };
        let msg = MailMessage { sender, to: to.clone(), subject, text: p.req_str("text")?.to_string(), html: p.str("html").map(str::to_string), message_id };
        let login = MailLogin { host, port, username: user, password, timeout: call.http.timeout, address: ips[0] };
        self.client.send(&login, &msg).await?;
        Ok(result_data(json!({"accepted": to.len()}), None, false))
    }
}
