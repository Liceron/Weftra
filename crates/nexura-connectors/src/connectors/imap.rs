//! IMAP read connector (feature `mail`): a minimal IMAP4rev1 client over `tokio` + `rustls`.
//!
//! * `nexura.connectors.imap` (`imap_login` credential = `username:password`, config `host`,
//!   optional `port`, default 993): operation `list_messages { mailbox, criteria, limit }`.
//! * The connection is always implicit TLS (IMAPS), like Python's `IMAP4_SSL`; there is no
//!   plaintext or STARTTLS path, so credentials never cross the wire in clear text. The host is
//!   resolved once, every address passes the outbound (SSRF) policy and the TCP connection goes
//!   to the validated IP while the certificate is verified against the original host name.
//! * The mailbox is opened with `EXAMINE` (read-only: nothing is flagged `\Seen`, nothing can be
//!   expunged) and headers are fetched with `BODY.PEEK`. Only `LOGIN`, `EXAMINE`, `UID SEARCH`,
//!   `UID FETCH` and `LOGOUT` are ever sent.
//! * Server output is bounded: 4 MiB per line, 1 MB per literal, 10 000 untagged responses per command and 16 MiB per session.
//! * Reads are retried on transport errors and timeouts (`min(max_retries, 2) + 1` attempts,
//!   backoff 0.25 s * 2^attempt); authentication failures are never retried.
//!
//! Protocol: RFC 3501 (IMAP4rev1; `LOGIN`, `EXAMINE`, `UID SEARCH`, `UID FETCH`, literals,
//! modified UTF-7 mailbox names in section 5.1.3), RFC 2047 (encoded-word headers),
//! RFC 5322 (header unfolding).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::{STANDARD as B64, STANDARD_NO_PAD as B64_NO_PAD};
use base64::Engine;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::mail::{tls_config, AsyncStream, MailLogin};
use crate::connector::{Call, Connector, OpDef};
use crate::error::{ConnectorError, ErrorCode, Result};
use crate::http::result_data;
use crate::params::{Field, ParamSpec, Params};
use crate::security::{resolve_validated, Resolver, SystemResolver};

/// Total header bytes fetched per listing (same cap as the Python pack).
pub const MAX_FETCH_BYTES: usize = 1_000_000;
/// Largest `limit`.
pub const MAX_LIST: i64 = 50;
/// Longest single response line accepted (a `SEARCH` result on a large mailbox is one long line).
const MAX_LINE: usize = 4 * 1024 * 1024;
/// Untagged responses tolerated per command.
const MAX_UNTAGGED: usize = 10_000;
/// Bytes accepted from the server in one session (line caps alone would allow tens of GB inside the timeout).
pub const MAX_SESSION_BYTES: usize = 16 * 1024 * 1024;

/// The search keys the connector accepts (a closed set, never free text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImapCriteria {
    /// Every message.
    All,
    /// Messages without `\Seen`.
    Unseen,
    /// Messages with `\Seen`.
    Seen,
    /// Messages with `\Recent`.
    Recent,
    /// Messages with `\Flagged`.
    Flagged,
    /// Messages with `\Answered`.
    Answered,
}

impl ImapCriteria {
    /// Parse the wire/param spelling (`ALL`, `UNSEEN`, ...; exact upper case like Python).
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "ALL" => Self::All,
            "UNSEEN" => Self::Unseen,
            "SEEN" => Self::Seen,
            "RECENT" => Self::Recent,
            "FLAGGED" => Self::Flagged,
            "ANSWERED" => Self::Answered,
            _ => return None,
        })
    }

    /// The IMAP search key.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::All => "ALL",
            Self::Unseen => "UNSEEN",
            Self::Seen => "SEEN",
            Self::Recent => "RECENT",
            Self::Flagged => "FLAGGED",
            Self::Answered => "ANSWERED",
        }
    }
}

/// Header summary of one message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImapMessage {
    /// IMAP UID (decimal).
    pub uid: String,
    /// `From` header (decoded, unfolded).
    pub from: String,
    /// `To` header.
    pub to: String,
    /// `Subject` header.
    pub subject: String,
    /// `Date` header (as sent).
    pub date: String,
}

impl ImapMessage {
    /// The connector output object (`uid`, `from`, `to`, `subject`, `date`).
    pub fn to_json(&self) -> Value {
        json!({"uid": self.uid, "from": self.from, "to": self.to, "subject": self.subject, "date": self.date})
    }
}

/// Reads messages from a mailbox (read-only).
#[async_trait]
pub trait ImapClient: Send + Sync {
    /// Up to `limit` newest messages matching `criteria`, newest first, stopping once the header
    /// bytes fetched exceed `max_bytes`.
    async fn fetch(&self, login: &MailLogin, mailbox: &str, criteria: ImapCriteria, limit: usize, max_bytes: usize) -> Result<Vec<ImapMessage>>;
}

// ---- wire helpers ------------------------------------------------------------------------------------------

/// Modified UTF-7 (RFC 3501 section 5.1.3) encoding of a mailbox name.
pub fn encode_mailbox_utf7(name: &str) -> String {
    fn flush(out: &mut String, units: &mut Vec<u16>) {
        if units.is_empty() {
            return;
        }
        let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_be_bytes()).collect();
        out.push('&');
        out.push_str(&B64_NO_PAD.encode(bytes).replace('/', ","));
        out.push('-');
        units.clear();
    }
    let mut out = String::new();
    let mut units: Vec<u16> = Vec::new();
    for c in name.chars() {
        if ('\u{20}'..='\u{7e}').contains(&c) {
            flush(&mut out, &mut units);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            let mut buf = [0u16; 2];
            units.extend_from_slice(c.encode_utf16(&mut buf));
        }
    }
    flush(&mut out, &mut units);
    out
}

/// IMAP quoted string (`"` and `\` escaped). The caller guarantees no CR, LF or NUL.
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// RFC 2047 decode of one header value (`=?charset?B|Q?text?=`); whitespace between adjacent
/// encoded words is dropped. UTF-8, US-ASCII and ISO-8859-1/Latin-1 (also used for
/// windows-1252) are decoded; any other charset is decoded as lossy UTF-8.
pub fn decode_header_words(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    let mut prev_encoded = false;
    while !rest.is_empty() {
        let Some(start) = rest.find("=?") else {
            out.push_str(rest);
            break;
        };
        if let Some((decoded, consumed)) = parse_encoded_word(&rest[start..]) {
            let gap = &rest[..start];
            if !(prev_encoded && gap.chars().all(char::is_whitespace)) {
                out.push_str(gap);
            }
            out.push_str(&decoded);
            rest = &rest[start + consumed..];
            prev_encoded = true;
        } else {
            out.push_str(&rest[..start + 2]);
            rest = &rest[start + 2..];
            prev_encoded = false;
        }
    }
    out
}

fn parse_encoded_word(s: &str) -> Option<(String, usize)> {
    let body = s.strip_prefix("=?")?;
    let mut it = body.splitn(3, '?');
    let charset = it.next()?;
    let enc = it.next()?;
    let tail = it.next()?;
    let end = tail.find("?=")?;
    let text = &tail[..end];
    if charset.is_empty() || enc.len() != 1 || text.contains(char::is_whitespace) {
        return None;
    }
    let raw: Vec<u8> = match enc {
        "B" | "b" => B64_NO_PAD.decode(text.trim_end_matches('=')).ok().or_else(|| B64.decode(text).ok())?,
        "Q" | "q" => {
            let b = text.as_bytes();
            let mut v = Vec::with_capacity(b.len());
            let mut i = 0;
            while i < b.len() {
                match b[i] {
                    b'_' => v.push(b' '),
                    b'=' if b.len() >= i + 3 => {
                        v.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).ok()?, 16).ok()?);
                        i += 2;
                    }
                    b'=' => return None,
                    c => v.push(c),
                }
                i += 1;
            }
            v
        }
        _ => return None,
    };
    let charset = charset.split('*').next().unwrap_or(charset).to_ascii_lowercase();
    let decoded = match charset.as_str() {
        "iso-8859-1" | "latin1" | "windows-1252" | "cp1252" => raw.iter().map(|&b| b as char).collect(),
        _ => String::from_utf8_lossy(&raw).into_owned(),
    };
    // consumed = "=?" + "charset?enc?" + text + "?="
    let consumed = 2 + (body.len() - tail.len()) + end + 2;
    Some((decoded, consumed))
}

/// Parse a header block into `(lower-case name, unfolded and decoded value)` pairs.
pub fn parse_headers(raw: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(raw);
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if let Some((_, v)) = headers.last_mut() {
                v.push(' ');
                v.push_str(line.trim());
            }
        } else if let Some((n, v)) = line.split_once(':') {
            headers.push((n.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    headers.into_iter().map(|(n, v)| (n, decode_header_words(&v))).collect()
}

fn summarize(uid: &str, raw: &[u8]) -> ImapMessage {
    let headers = parse_headers(raw);
    let get = |name: &str| headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone()).unwrap_or_default();
    ImapMessage { uid: uid.to_string(), from: get("from"), to: get("to"), subject: get("subject"), date: get("date") }
}

fn io_err(e: std::io::Error) -> ConnectorError {
    if e.kind() == std::io::ErrorKind::TimedOut {
        ConnectorError::timeout("IMAP timed out")
    } else {
        ConnectorError::transport("IMAP connection failed")
    }
}

/// One response: the line text (literals replaced by a space) and its literals.
#[derive(Debug, Default)]
struct Response {
    line: String,
    literals: Vec<Vec<u8>>,
}

struct Imap {
    io: BufReader<Box<dyn AsyncStream>>,
    tag: u32,
    max_literal: usize,
    /// Bytes read from the server so far (lines and literals).
    received: usize,
}

enum Status {
    Ok,
    No,
    Bad,
}

impl Imap {
    async fn read_line(&mut self) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        let n = (&mut self.io).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf).await.map_err(io_err)?;
        if n == 0 {
            return Err(ConnectorError::transport("IMAP connection closed by server"));
        }
        if buf.last() != Some(&b'\n') {
            return Err(if buf.len() > MAX_LINE { ConnectorError::too_large("IMAP response line too long") } else { ConnectorError::transport("IMAP connection closed by server") });
        }
        self.account(buf.len())?;
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        Ok(buf)
    }

    fn account(&mut self, n: usize) -> Result<()> {
        self.received = self.received.saturating_add(n);
        if self.received > MAX_SESSION_BYTES {
            return Err(ConnectorError::too_large("IMAP server sent more than the session limit"));
        }
        Ok(())
    }

    /// A full response, following `{n}` literals (bounded by `max_literal`).
    async fn read_response(&mut self) -> Result<Response> {
        let mut out = Response::default();
        loop {
            let line = self.read_line().await?;
            let text = String::from_utf8_lossy(&line).into_owned();
            let lit = text
                .strip_suffix('}')
                .and_then(|t| t.rsplit_once('{'))
                .and_then(|(head, n)| n.trim_end_matches('+').parse::<usize>().ok().map(|n| (head.to_string(), n)));
            match lit {
                Some((head, n)) => {
                    if n > self.max_literal {
                        return Err(ConnectorError::too_large("IMAP literal exceeds the size limit"));
                    }
                    self.account(n)?;
                    let mut data = vec![0u8; n];
                    self.io.read_exact(&mut data).await.map_err(io_err)?;
                    out.line.push_str(&head);
                    out.line.push(' ');
                    out.literals.push(data);
                }
                None => {
                    out.line.push_str(&text);
                    return Ok(out);
                }
            }
        }
    }

    async fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.io.get_mut().write_all(data).await.map_err(io_err)?;
        self.io.get_mut().flush().await.map_err(io_err)
    }

    /// Send `command` (formatted, no tag, no CRLF) and collect untagged responses up to the
    /// tagged completion.
    async fn command(&mut self, command: &str) -> Result<(Status, Vec<Response>)> {
        self.tag += 1;
        let tag = format!("a{}", self.tag);
        self.write_all(format!("{tag} {command}\r\n").as_bytes()).await?;
        self.completion(&tag).await
    }

    async fn completion(&mut self, tag: &str) -> Result<(Status, Vec<Response>)> {
        let mut untagged = Vec::new();
        loop {
            let r = self.read_response().await?;
            if let Some(rest) = r.line.strip_prefix(tag).and_then(|t| t.strip_prefix(' ')) {
                let status = match rest.split_whitespace().next().unwrap_or("").to_ascii_uppercase().as_str() {
                    "OK" => Status::Ok,
                    "NO" => Status::No,
                    "BAD" => Status::Bad,
                    _ => return Err(ConnectorError::upstream("malformed IMAP completion")),
                };
                return Ok((status, untagged));
            }
            if r.line.starts_with("* BYE") {
                return Err(ConnectorError::transport("IMAP server closed the session"));
            }
            if untagged.len() >= MAX_UNTAGGED {
                return Err(ConnectorError::too_large("too many IMAP responses"));
            }
            untagged.push(r);
        }
    }

    /// `LOGIN`: a quoted string when the text is printable ASCII, otherwise a synchronizing literal.
    async fn login(&mut self, user: &str, password: &str) -> Result<()> {
        if [user, password].iter().any(|s| s.chars().any(|c| c == '\0' || c == '\r' || c == '\n')) {
            return Err(ConnectorError::missing_credential("credential contains characters IMAP cannot carry"));
        }
        self.tag += 1;
        let tag = format!("a{}", self.tag);
        self.write_all(format!("{tag} LOGIN ").as_bytes()).await?;
        for (i, s) in [user, password].iter().enumerate() {
            if i == 1 {
                self.write_all(b" ").await?;
            }
            if s.is_ascii() && !s.chars().any(|c| c.is_ascii_control()) {
                self.write_all(quoted(s).as_bytes()).await?;
            } else {
                self.write_all(format!("{{{}}}\r\n", s.len()).as_bytes()).await?;
                let cont = self.read_line().await?;
                if !cont.starts_with(b"+") {
                    return Err(ConnectorError::auth_failed("IMAP server rejected the login or request"));
                }
                self.write_all(s.as_bytes()).await?;
            }
        }
        self.write_all(b"\r\n").await?;
        match self.completion(&tag).await? {
            (Status::Ok, _) => Ok(()),
            _ => Err(ConnectorError::auth_failed("IMAP server rejected the login or request")),
        }
    }
}

/// Run one listing over `stream` (already TLS-wrapped). Public so protocol tests can drive it
/// through an in-memory pipe.
pub async fn imap_session(stream: Box<dyn AsyncStream>, login: &MailLogin, mailbox: &str, criteria: ImapCriteria, limit: usize, max_bytes: usize) -> Result<Vec<ImapMessage>> {
    if mailbox.is_empty() || mailbox.chars().any(char::is_control) {
        return Err(ConnectorError::invalid_params("invalid mailbox name"));
    }
    let mut imap = Imap { io: BufReader::new(stream), tag: 0, max_literal: MAX_FETCH_BYTES, received: 0 };
    let greeting = imap.read_response().await?;
    let upper = greeting.line.to_ascii_uppercase();
    let preauth = upper.starts_with("* PREAUTH");
    if !preauth && !upper.starts_with("* OK") {
        return Err(ConnectorError::upstream("IMAP server refused the connection"));
    }
    if !preauth {
        imap.login(&login.username, &login.password).await?;
    }
    let (status, _) = imap.command(&format!("EXAMINE {}", quoted(&encode_mailbox_utf7(mailbox)))).await?;
    if !matches!(status, Status::Ok) {
        return Err(ConnectorError::upstream("IMAP server could not open the mailbox"));
    }
    let (status, untagged) = imap.command(&format!("UID SEARCH {}", criteria.as_str())).await?;
    if !matches!(status, Status::Ok) {
        return Err(ConnectorError::upstream("IMAP search failed"));
    }
    let mut uids: Vec<u64> = Vec::new();
    for u in &untagged {
        if let Some(rest) = u.line.strip_prefix("* SEARCH") {
            uids.extend(rest.split_whitespace().filter_map(|t| t.parse::<u64>().ok()));
        }
    }
    let newest: Vec<u64> = uids.iter().rev().take(limit).copied().collect();
    let mut out = Vec::new();
    let mut used = 0usize;
    for uid in newest {
        let (status, untagged) = imap.command(&format!("UID FETCH {uid} (BODY.PEEK[HEADER.FIELDS (FROM TO SUBJECT DATE)])")).await?;
        if !matches!(status, Status::Ok) {
            return Err(ConnectorError::upstream("IMAP fetch failed"));
        }
        let raw = untagged.iter().find(|u| u.line.contains("FETCH")).and_then(|u| u.literals.first()).cloned().unwrap_or_default();
        used += raw.len();
        if used > max_bytes {
            break;
        }
        out.push(summarize(&uid.to_string(), &raw));
    }
    // best effort: the data is already in hand
    let _ = tokio::time::timeout(Duration::from_secs(2), imap.command("LOGOUT")).await;
    Ok(out)
}

// ---- production client -------------------------------------------------------------------------------------

/// Production client: TCP to the pinned IP, implicit TLS (rustls with ring, webpki roots)
/// verified against the host name.
#[derive(Debug, Clone, Default)]
pub struct TlsImapClient {
    extra_roots: Vec<Vec<u8>>,
}

impl TlsImapClient {
    /// Client trusting the public web PKI roots only.
    pub fn new() -> Self {
        Self::default()
    }

    /// Additionally trust these DER-encoded certificates as anchors (private CA / pinned cert).
    pub fn with_extra_roots_der(mut self, roots: Vec<Vec<u8>>) -> Result<Self> {
        tls_config(&roots)?;
        self.extra_roots = roots;
        Ok(self)
    }
}

#[async_trait]
impl ImapClient for TlsImapClient {
    async fn fetch(&self, login: &MailLogin, mailbox: &str, criteria: ImapCriteria, limit: usize, max_bytes: usize) -> Result<Vec<ImapMessage>> {
        let cfg = tls_config(&self.extra_roots)?;
        let name = rustls::pki_types::ServerName::try_from(login.host.clone()).map_err(|_| ConnectorError::invalid_config("config 'host' is not a valid server name"))?;
        let work = async {
            let tcp = TcpStream::connect((login.address, login.port)).await.map_err(|_| ConnectorError::transport("IMAP connection failed"))?;
            let tls = tokio_rustls::TlsConnector::from(cfg).connect(name, tcp).await.map_err(|_| ConnectorError::transport("TLS handshake with the IMAP server failed"))?;
            imap_session(Box::new(tls), login, mailbox, criteria, limit, max_bytes).await
        };
        match tokio::time::timeout(login.timeout, work).await {
            Ok(r) => r,
            Err(_) => Err(ConnectorError::timeout("IMAP timed out")),
        }
    }
}

/// Test fake: serves canned messages per mailbox.
#[derive(Default)]
pub struct FakeImapClient {
    /// Canned messages per mailbox (oldest first).
    pub mailboxes: parking_lot::Mutex<std::collections::HashMap<String, Vec<ImapMessage>>>,
    /// Recorded `(mailbox, criteria, limit)` calls.
    pub calls: parking_lot::Mutex<Vec<(String, ImapCriteria, usize)>>,
    /// Errors to return, popped per call (empty = succeed).
    pub errors: parking_lot::Mutex<std::collections::VecDeque<ConnectorError>>,
}

#[async_trait]
impl ImapClient for FakeImapClient {
    async fn fetch(&self, _login: &MailLogin, mailbox: &str, criteria: ImapCriteria, limit: usize, _max_bytes: usize) -> Result<Vec<ImapMessage>> {
        self.calls.lock().push((mailbox.to_string(), criteria, limit));
        if let Some(e) = self.errors.lock().pop_front() {
            return Err(e);
        }
        let boxes = self.mailboxes.lock();
        let all = boxes.get(mailbox).cloned().unwrap_or_default();
        let skip = all.len().saturating_sub(limit);
        Ok(all[skip..].iter().rev().cloned().collect())
    }
}

// ---- the connector -----------------------------------------------------------------------------------------

/// IMAP read connector.
pub struct ImapConnector {
    ops: Vec<OpDef>,
    client: Arc<dyn ImapClient>,
}

impl ImapConnector {
    /// Connector over the real TLS client.
    pub fn new() -> Self {
        Self::with_client(Arc::new(TlsImapClient::new()))
    }

    /// Connector over a custom client (tests, private-CA clients).
    pub fn with_client(client: Arc<dyn ImapClient>) -> Self {
        Self {
            client,
            ops: vec![OpDef::read(
                "list_messages",
                "List message headers from a mailbox (read-only)",
                ParamSpec::new(vec![
                    Field::string("mailbox").range(1, 100).pattern(r#"^[^\r\n"]+$"#).default(json!("INBOX")),
                    Field::string("criteria").pattern(r"^(ALL|UNSEEN|SEEN|RECENT|FLAGGED|ANSWERED)$").default(json!("UNSEEN")),
                    Field::integer("limit").range(1, MAX_LIST).default(json!(20)),
                ]),
            )],
        }
    }
}

impl Default for ImapConnector {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Connector for ImapConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.imap"
    }
    fn title(&self) -> &str {
        "Email (IMAP read)"
    }
    fn description(&self) -> &str {
        "IMAP over TLS, mailbox opened read-only. Credential 'username:password'; config 'host'."
    }
    fn credential_type(&self) -> &str {
        "imap_login"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }

    async fn run(&self, _op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let host = call.cfg.extra_str("host").filter(|h| !h.is_empty()).ok_or_else(|| ConnectorError::invalid_config("config 'host' is required"))?.to_string();
        let port = match call.cfg.extra.get("port") {
            None | Some(Value::Null) => 993,
            Some(v) => v.as_u64().filter(|p| (1..=65535).contains(p)).ok_or_else(|| ConnectorError::invalid_config("config 'port' must be 1..65535"))? as u16,
        };
        let (user, password) = match call.secret.split_once(':') {
            Some((u, pw)) if !u.is_empty() && !pw.is_empty() => (u.to_string(), pw.to_string()),
            _ => return Err(ConnectorError::missing_credential("credential must be 'username:password'")),
        };
        let mailbox = p.str("mailbox").unwrap_or("INBOX").to_string();
        let criteria = ImapCriteria::parse(p.str("criteria").unwrap_or("UNSEEN")).ok_or_else(|| ConnectorError::invalid_params("criteria: unsupported search key"))?;
        let limit = p.int_or("limit", 20).clamp(1, MAX_LIST) as usize;
        let resolver: Arc<dyn Resolver> = call.env.resolver.clone().unwrap_or_else(|| Arc::new(SystemResolver));
        let ips = resolve_validated(&host, port, &call.http.allowed_hosts, resolver.as_ref()).await?;
        let login = MailLogin { host, port, username: user, password, timeout: call.http.timeout, address: ips[0] };
        let attempts = call.http.max_retries.min(2) + 1;
        let mut last: Option<ConnectorError> = None;
        for attempt in 0..attempts {
            match self.client.fetch(&login, &mailbox, criteria, limit, MAX_FETCH_BYTES).await {
                Ok(messages) => {
                    let truncated = messages.len() >= limit;
                    let data: Vec<Value> = messages.iter().map(ImapMessage::to_json).collect();
                    return Ok(result_data(Value::Array(data), None, truncated));
                }
                Err(e) if matches!(e.code, ErrorCode::UpstreamUnavailable | ErrorCode::Timeout) => {
                    last = Some(e);
                    if attempt + 1 < attempts {
                        call.env.sleeper.sleep(Duration::from_millis(250 * (1u64 << attempt))).await;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| ConnectorError::transport("IMAP failed")))
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn utf7_mailbox_names() {
        assert_eq!(encode_mailbox_utf7("INBOX"), "INBOX");
        assert_eq!(encode_mailbox_utf7("Tom & Jerry"), "Tom &- Jerry");
        assert_eq!(encode_mailbox_utf7("Entwürfe"), "Entw&APw-rfe");
        assert_eq!(encode_mailbox_utf7("日本語"), "&ZeVnLIqe-");
        assert_eq!(encode_mailbox_utf7("~peter/mail/台北/日本語"), "~peter/mail/&U,BTFw-/&ZeVnLIqe-");
        assert_eq!(encode_mailbox_utf7("😀"), "&2D3eAA-");
    }

    #[test]
    fn encoded_words() {
        assert_eq!(decode_header_words("=?UTF-8?B?R3LDvMOfZQ==?="), "Grüße");
        assert_eq!(decode_header_words("=?utf-8?q?Gr=C3=BC=C3=9Fe_dich?= <a@x.test>"), "Grüße dich <a@x.test>");
        assert_eq!(decode_header_words("=?ISO-8859-1?Q?Andr=E9?= x"), "André x");
        // whitespace between two encoded words is dropped, text around them kept
        assert_eq!(decode_header_words("=?UTF-8?Q?a?= =?UTF-8?Q?b?= c"), "ab c");
        // malformed words pass through untouched
        assert_eq!(decode_header_words("=?bad"), "=?bad");
        assert_eq!(decode_header_words("=?UTF-8?X?zz?="), "=?UTF-8?X?zz?=");
        assert_eq!(decode_header_words("plain"), "plain");
    }

    #[test]
    fn header_unfolding_and_first_wins() {
        let raw = b"From: A <a@x.test>\r\nSubject: one\r\n two\r\n\tthree\r\nsubject: dup\r\nDate: Mon, 1 Jan 2024 00:00:00 +0000\r\n\r\n";
        let m = summarize("7", raw);
        assert_eq!((m.uid.as_str(), m.from.as_str(), m.subject.as_str(), m.to.as_str()), ("7", "A <a@x.test>", "one two three", ""));
        assert_eq!(m.date, "Mon, 1 Jan 2024 00:00:00 +0000");
    }

    #[test]
    fn quoting() {
        assert_eq!(quoted(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    #[test]
    fn criteria_closed_set() {
        for k in ["ALL", "UNSEEN", "SEEN", "RECENT", "FLAGGED", "ANSWERED"] {
            assert_eq!(ImapCriteria::parse(k).unwrap().as_str(), k);
        }
        assert!(ImapCriteria::parse("ALL; DELETE").is_none());
        assert!(ImapCriteria::parse("unseen").is_none());
    }
}
