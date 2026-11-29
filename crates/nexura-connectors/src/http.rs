//! Bounded, SSRF-guarded HTTP on top of [`HttpTransport`]: size caps, retries for reads only,
//! `Idempotency-Key` on writes, indeterminate-status handling, redaction of error snippets.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use nexura_core::error::NexuraError;
use nexura_core::http::{DynTransport, HttpRequest, Method};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rand::Rng;
use serde_json::Value;
use url::Url;

use crate::env::{Clock, Sleeper};
use crate::error::{ConnectorError, ErrorCode, Result};
use crate::redact::redact;
use crate::security::{check_destination, Resolver, SSRF_PREFIX};

/// Default response cap.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 2_000_000;
/// Hard response cap.
pub const HARD_MAX_RESPONSE_BYTES: usize = 10_000_000;
/// Default page cap.
pub const DEFAULT_MAX_PAGES: u32 = 3;
/// Hard page cap.
pub const HARD_MAX_PAGES: u32 = 10;
/// Hard retry cap.
pub const HARD_MAX_RETRIES: u32 = 3;
/// Retry-After cap without a vendor rate profile.
pub const MAX_RETRY_AFTER_SECONDS: f64 = 5.0;
/// Request body cap for JSON payloads.
pub const MAX_REQUEST_BYTES: usize = 262_144;
/// Minimum timeout.
pub const MIN_TIMEOUT_SECONDS: f64 = 0.1;
/// Maximum timeout.
pub const MAX_TIMEOUT_SECONDS: f64 = 120.0;

const QUERY_SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

/// Vendor-specific rate-limit interpretation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateProfile {
    /// GitHub (403 secondary limits, `x-ratelimit-*`).
    Github,
    /// Google APIs (403 `rateLimitExceeded`).
    Google,
    /// Slack (`ok:false, error:ratelimited`).
    Slack,
}

/// A bounded upstream response.
#[derive(Debug, Clone)]
pub struct HttpResult {
    /// Status code.
    pub status: u16,
    /// Response headers.
    pub headers: Vec<(String, String)>,
    /// Body (at most the configured cap).
    pub body: Vec<u8>,
}

impl HttpResult {
    /// Header lookup (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    /// Parse the body as JSON.
    pub fn json(&self) -> Result<Value> {
        serde_json::from_slice(&self.body).map_err(|_| ConnectorError::upstream("upstream returned a non-JSON body"))
    }
}

/// An outgoing request description.
#[derive(Debug, Clone)]
pub struct Req {
    /// Method.
    pub method: Method,
    /// Absolute URL (without the query).
    pub url: String,
    /// Extra headers.
    pub headers: Vec<(String, String)>,
    /// Query parameters.
    pub query: Vec<(String, String)>,
    /// JSON body.
    pub json: Option<Value>,
    /// Raw body.
    pub content: Option<Vec<u8>>,
    /// Write operation (never retried, carries the idempotency key).
    pub write: bool,
}

impl Req {
    /// New request.
    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Self { method, url: url.into(), headers: vec![], query: vec![], json: None, content: None, write: false }
    }
    /// Add a header.
    pub fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.to_string(), v.to_string()));
        self
    }
    /// Add query pairs.
    pub fn query<K: ToString, V: ToString>(mut self, pairs: impl IntoIterator<Item = (K, V)>) -> Self {
        self.query.extend(pairs.into_iter().map(|(k, v)| (k.to_string(), v.to_string())));
        self
    }
    /// JSON body.
    pub fn json(mut self, v: Value) -> Self {
        self.json = Some(v);
        self
    }
    /// Raw body.
    pub fn content(mut self, c: Vec<u8>) -> Self {
        self.content = Some(c);
        self
    }
    /// Mark as write.
    pub fn write(mut self) -> Self {
        self.write = true;
        self
    }
}

/// Encode query pairs (percent-encoding everything but `A-Za-z0-9-_.~`).
pub fn encode_query(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", utf8_percent_encode(k, QUERY_SET), utf8_percent_encode(v, QUERY_SET)))
        .collect::<Vec<_>>()
        .join("&")
}

fn origin_of(u: &str) -> Option<(String, String, u16)> {
    let p = Url::parse(u).ok()?;
    Some((p.scheme().to_string(), p.host_str()?.to_ascii_lowercase(), p.port_or_known_default()?))
}

/// Bounded HTTP helper for one invocation.
pub struct ConnectorHttp {
    pub(crate) transport: DynTransport,
    pub(crate) resolver: Option<Arc<dyn Resolver>>,
    /// Operator allow-list.
    pub allowed_hosts: Vec<String>,
    /// Per-request timeout.
    pub timeout: Duration,
    /// Response cap.
    pub max_bytes: usize,
    /// Read retries.
    pub max_retries: u32,
    /// Secret forms to redact.
    pub secrets: Vec<String>,
    pub(crate) sleeper: Arc<dyn Sleeper>,
    pub(crate) clock: Arc<dyn Clock>,
    /// Credentials are only sent to this origin.
    pub base_origin: Option<String>,
    /// The connector's default API host (allowed for `base_url`).
    pub default_host: Option<String>,
    /// HTTP attempts so far.
    pub attempts_made: u32,
    /// Sent as `Idempotency-Key` on writes.
    pub idempotency_key: Option<String>,
    /// Vendor rate profile.
    pub rate_profile: Option<RateProfile>,
    /// HTTP >= 500 / 408 on a write is an indeterminate outcome.
    pub indeterminate_status: bool,
    started: Instant,
    retry_waited: f64,
    /// Total wait/time budget in seconds shared by one invocation.
    pub retry_budget: f64,
}

impl ConnectorHttp {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        transport: DynTransport,
        resolver: Option<Arc<dyn Resolver>>,
        allowed_hosts: Vec<String>,
        timeout: Duration,
        max_bytes: usize,
        max_retries: u32,
        secrets: Vec<String>,
        sleeper: Arc<dyn Sleeper>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let retry_budget = timeout.as_secs_f64().min(30.0);
        Self {
            transport,
            resolver,
            allowed_hosts,
            timeout,
            max_bytes,
            max_retries,
            secrets,
            sleeper,
            clock,
            base_origin: None,
            default_host: None,
            attempts_made: 0,
            idempotency_key: None,
            rate_profile: None,
            indeterminate_status: false,
            started: Instant::now(),
            retry_waited: 0.0,
            retry_budget,
        }
    }

    /// Current unix time from the injected clock.
    pub fn now(&self) -> f64 {
        self.clock.now_unix()
    }

    /// Seconds left in the invocation budget.
    pub fn remaining_budget(&self) -> f64 {
        (self.retry_budget - self.started.elapsed().as_secs_f64() - self.retry_waited).max(0.0)
    }

    /// Same scheme/host/port as the configured base.
    pub fn same_origin(&self, url: &str) -> bool {
        match &self.base_origin {
            None => true,
            Some(b) => origin_of(url).is_some() && origin_of(url) == origin_of(b),
        }
    }

    /// Refuse a base URL whose host is neither the default API host nor operator-allowed.
    pub fn check_base_url(&self, url: &str) -> Result<()> {
        let host = Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).unwrap_or_default();
        if !host.is_empty() && self.default_host.as_deref() == Some(host.as_str()) {
            return Ok(());
        }
        if !host.is_empty() && self.allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
            return Ok(());
        }
        Err(ConnectorError::ssrf("base_url host is not the connector's default API host or an operator-allowed host"))
    }

    fn rate_limited(&self, r: &HttpResult) -> bool {
        if r.status == 429 {
            return true;
        }
        let ct_json = r.header("content-type").is_some_and(|c| c.to_ascii_lowercase().contains("json"));
        match self.rate_profile {
            Some(RateProfile::Github) if r.status == 403 => {
                let body = String::from_utf8_lossy(&r.body).to_ascii_lowercase();
                r.header("retry-after").is_some()
                    || r.header("x-ratelimit-remaining") == Some("0")
                    || body.contains("secondary rate limit")
                    || body.contains("abuse detection")
                    || body.contains("api rate limit exceeded")
            }
            Some(p @ (RateProfile::Google | RateProfile::Slack)) if ct_json => {
                let slack = p == RateProfile::Slack && (r.status == 200 || r.status == 403);
                let google = p == RateProfile::Google && r.status == 403;
                if !slack && !google {
                    return false;
                }
                let Ok(Value::Object(m)) = r.json() else { return false };
                if slack {
                    return m.get("ok") == Some(&Value::Bool(false)) && m.get("error").and_then(Value::as_str) == Some("ratelimited");
                }
                m.get("error")
                    .and_then(|e| e.get("errors"))
                    .and_then(Value::as_array)
                    .is_some_and(|errs| {
                        errs.iter().any(|e| matches!(e.get("reason").and_then(Value::as_str), Some("rateLimitExceeded" | "userRateLimitExceeded")))
                    })
            }
            _ => false,
        }
    }

    fn retry_delay(&self, r: Option<&HttpResult>, attempt: u32) -> f64 {
        let raw = r.and_then(|r| r.header("retry-after")).unwrap_or("").trim();
        if self.rate_profile.is_some() {
            let mut delays: Vec<f64> = Vec::new();
            if !raw.is_empty() {
                let v = raw.parse::<f64>().ok().or_else(|| {
                    chrono::DateTime::parse_from_rfc2822(raw).ok().map(|d| d.timestamp() as f64 - self.clock.now_unix())
                });
                if let Some(v) = v.filter(|v| v.is_finite() && *v >= 0.0) {
                    delays.push(v);
                }
            }
            if let (Some(r), Some(RateProfile::Github)) = (r, self.rate_profile) {
                if r.header("x-ratelimit-remaining") == Some("0") {
                    if let Some(reset) = r.header("x-ratelimit-reset").and_then(|v| v.trim().parse::<f64>().ok()) {
                        let v = reset - self.clock.now_unix();
                        if v >= 0.0 {
                            delays.push(v);
                        } else {
                            delays.push(rand::thread_rng().gen_range(0.1..0.5));
                        }
                    }
                }
                if r.status == 403 && self.rate_limited(r) && delays.is_empty() {
                    delays.push(60.0);
                }
            }
            if let Some(d) = delays.iter().cloned().fold(None, |a: Option<f64>, x| Some(a.map_or(x, |a| a.max(x)))) {
                let jitter = (d * rand::thread_rng().gen_range(0.0..0.1)).min(3.0);
                return d + jitter;
            }
            return rand::thread_rng().gen_range(0.5..1.0) * 2f64.powi(attempt as i32).min(30.0);
        }
        match raw.parse::<f64>() {
            Ok(v) => v.clamp(0.0, MAX_RETRY_AFTER_SECONDS),
            Err(_) => (0.25 * 2f64.powi(attempt as i32)).min(MAX_RETRY_AFTER_SECONDS),
        }
    }

    async fn wait_retry(&mut self, delay: f64) -> Result<()> {
        if delay >= self.remaining_budget() {
            return Err(ConnectorError::rate_limited(
                "retry wait exceeds the remaining operation timeout; defer this read",
                Some(Duration::from_secs_f64(delay.max(0.0))),
            ));
        }
        let mut delay = delay;
        while delay > 0.0 {
            let interval = delay.min(MAX_RETRY_AFTER_SECONDS);
            let before = Instant::now();
            self.sleeper.sleep(Duration::from_secs_f64(interval)).await;
            // A fake sleeper advances no real time: charge the promised wait.
            self.retry_waited += (interval - before.elapsed().as_secs_f64()).max(0.0);
            delay -= interval;
        }
        Ok(())
    }

    fn raise_for_status(&self, r: &HttpResult) -> Result<()> {
        let status = r.status;
        if self.rate_limited(r) {
            return Err(ConnectorError::rate_limited(
                "upstream rate limit reached; wait for Retry-After/reset before retrying reads; writes were not retried",
                Some(Duration::from_secs_f64(self.retry_delay(Some(r), 0).max(0.0))),
            ));
        }
        if (200..300).contains(&status) {
            return Ok(());
        }
        let snippet = redact(&String::from_utf8_lossy(&r.body[..r.body.len().min(300)]), &self.secrets);
        if (300..400).contains(&status) {
            return Err(ConnectorError::upstream(format!("upstream redirect ({status}) refused")));
        }
        if status == 401 || status == 403 {
            let mut e = ConnectorError::auth_failed(format!(
                "upstream rejected access (HTTP {status}); check token expiry, scopes, resource permissions and installation access"
            ));
            e.status = Some(status);
            return Err(e);
        }
        if self.rate_profile.is_some() {
            let advice = match status {
                400 => "check operation parameters and resource identifiers",
                404 => "check the resource identifier and credential access to it",
                409 => "resource conflict; reconcile the existing resource before another write",
                422 => "check field values and repository/resource validation rules",
                _ => "check upstream availability and operation parameters",
            };
            return Err(ConnectorError::upstream(format!("upstream error (HTTP {status}); {advice}")));
        }
        Err(ConnectorError::upstream(format!("upstream error (HTTP {status}): {snippet}")))
    }

    /// Send one logical request; only reads are retried.
    pub async fn request(&mut self, mut req: Req) -> Result<HttpResult> {
        if !self.same_origin(&req.url) {
            return Err(ConnectorError::ssrf("refusing to send credentials to a different origin"));
        }
        if req.write {
            if let Some(key) = &self.idempotency_key {
                if !req.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("idempotency-key")) {
                    req.headers.push(("Idempotency-Key".into(), key.clone()));
                }
            }
        }
        let retry_read = !req.write && (self.rate_profile.is_none() || matches!(req.method, Method::Get | Method::Head));
        let total = if retry_read { self.max_retries } else { 0 } + 1;
        for attempt in 0..total {
            let last = attempt == total - 1;
            self.attempts_made += 1;
            let remaining = if self.rate_profile.is_some() { self.remaining_budget() } else { self.timeout.as_secs_f64() };
            let outcome = if remaining <= 0.0 {
                Err(ConnectorError::timeout("operation timeout budget exhausted"))
            } else {
                let limit = Duration::from_secs_f64(remaining.min(self.timeout.as_secs_f64()));
                match tokio::time::timeout(limit, self.once(&req)).await {
                    Ok(r) => r,
                    Err(_) => Err(ConnectorError::timeout("operation timeout budget exhausted")),
                }
            };
            let result = match outcome {
                Ok(r) => r,
                Err(e) if matches!(e.code, ErrorCode::Timeout | ErrorCode::UpstreamUnavailable) => {
                    if req.write {
                        return Err(ConnectorError::indeterminate(format!(
                            "write outcome unknown after {}: {}; reconcile before retrying",
                            e.code.as_str(),
                            e.message
                        )));
                    }
                    if last {
                        return Err(e);
                    }
                    let d = self.retry_delay(None, attempt);
                    self.wait_retry(d).await?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let status = result.status;
            if req.write && self.indeterminate_status && (status >= 500 || status == 408) {
                return Err(ConnectorError::indeterminate(format!("write outcome unknown after HTTP {status}; reconcile before retrying")));
            }
            if (self.rate_limited(&result) || status >= 500) && !req.write && !last {
                let d = self.retry_delay(Some(&result), attempt);
                self.wait_retry(d).await?;
                continue;
            }
            self.raise_for_status(&result)?;
            return Ok(result);
        }
        Err(ConnectorError::upstream("retries exhausted"))
    }

    async fn once(&self, req: &Req) -> Result<HttpResult> {
        let mut url = req.url.clone();
        if !req.query.is_empty() {
            let q = encode_query(&req.query);
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&q);
        }
        check_destination(&url, &self.allowed_hosts, self.resolver.as_deref()).await?;
        let mut hr = HttpRequest::new(req.method, url).timeout(Some(self.timeout));
        hr.headers = req.headers.clone();
        if let Some(j) = &req.json {
            hr = hr.body(serde_json::to_vec(j).unwrap_or_default());
            if !req.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
                hr.headers.push(("content-type".into(), "application/json".into()));
            }
        } else if let Some(c) = &req.content {
            hr = hr.body(c.clone());
        }
        let resp = self.transport.send(hr).await.map_err(map_transport_error)?;
        if let Some(declared) = resp.header("content-length").and_then(|v| v.trim().parse::<usize>().ok()) {
            if declared > self.max_bytes {
                return Err(ConnectorError::too_large(format!("response larger than the {} byte cap", self.max_bytes)));
            }
        }
        let status = resp.status;
        let headers = resp.headers.clone();
        let mut body = resp.body;
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(map_transport_error)?;
            if buf.len() + chunk.len() > self.max_bytes {
                return Err(ConnectorError::too_large(format!("response larger than the {} byte cap", self.max_bytes)));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(HttpResult { status, headers, body: buf })
    }
}

fn map_transport_error(e: NexuraError) -> ConnectorError {
    let msg = e.to_string();
    if let Some(i) = msg.find(SSRF_PREFIX) {
        return ConnectorError::ssrf(&msg[i + SSRF_PREFIX.len()..]);
    }
    if msg.contains("timeout error") || matches!(e, NexuraError::ModelTimeout) {
        return ConnectorError::timeout("upstream timed out");
    }
    ConnectorError::transport("connection failed")
}

/// Fail when a JSON value serialises to more than `limit` bytes.
pub fn check_request_size(v: &Value, what: &str, limit: usize) -> Result<()> {
    let size = serde_json::to_vec(v).map(|b| b.len()).unwrap_or(usize::MAX);
    if size > limit {
        return Err(ConnectorError::invalid_params(format!("{what} is {size} bytes; the request cap is {limit} bytes")));
    }
    Ok(())
}

/// Validate and percent-encode a path segment (`^[A-Za-z0-9_.-]{1,128}$`, not `.`/`..`).
pub fn safe_id(value: &str, what: &str) -> Result<String> {
    let ok = !value.is_empty()
        && value.len() <= 128
        && value != "."
        && value != ".."
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !ok {
        return Err(ConnectorError::invalid_params(format!("invalid {what}")));
    }
    Ok(utf8_percent_encode(value, QUERY_SET).to_string())
}

/// Percent-encode a free-form path segment (everything but `A-Za-z0-9-_.~`).
pub fn quote_segment(value: &str) -> String {
    utf8_percent_encode(value, QUERY_SET).to_string()
}

/// Shape an operation output.
pub fn result_data(data: Value, next_cursor: Option<String>, truncated: bool) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("data".into(), data);
    m.insert("truncated".into(), Value::Bool(truncated));
    if let Some(c) = next_cursor {
        m.insert("next_cursor".into(), Value::String(c));
    }
    Value::Object(m)
}
