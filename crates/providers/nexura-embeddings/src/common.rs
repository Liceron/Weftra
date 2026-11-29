//! Shared configuration, HTTP, error mapping and batching helpers used by every provider module.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::time::Duration;

use nexura_core::context::ExecutionContext;
use nexura_core::error::{NexuraError, Result};
use nexura_core::http::{safe_error_snippet, DynTransport, HttpRequest, ReqwestTransport};
use nexura_core::message::Usage;
use nexura_core::model::EmbeddingResult;
use nexura_core::rerank::{RerankHit, RerankRequest, RerankResult};
use futures::{StreamExt, TryStreamExt};
use serde_json::Value;

/// Default number of embedding batch requests in flight at once (see `with_max_concurrency` on
/// each embeddings client).
pub const DEFAULT_EMBED_CONCURRENCY: usize = 4;

/// When an API key is mandatory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPolicy {
    /// Required whenever the request goes to the provider's default (hosted) base URL.
    OnDefaultBase,
    /// Never required (self-hosted servers); sent as a bearer token when present.
    Optional,
}

/// Static description of a provider: defaults and environment variables.
#[derive(Debug, Clone, Copy)]
pub struct ProviderSpec {
    /// Provider label used in errors and model ids.
    pub name: &'static str,
    /// Hosted base URL; `None` means the base URL must be supplied (self-hosted servers).
    pub default_base: Option<&'static str>,
    /// Environment variables holding the API key, first non-empty wins.
    pub key_envs: &'static [&'static str],
    /// Environment variables holding the base URL, first non-empty wins.
    pub base_envs: &'static [&'static str],
    /// Key requirement.
    pub key: KeyPolicy,
    /// `(key prefix, base URL)`: keys with this prefix use that base when none was chosen explicitly.
    pub key_prefix_base: Option<(&'static str, &'static str)>,
}

/// Resolved connection settings for one model (key, base URL, timeout, headers, transport).
#[derive(Clone)]
pub struct ApiConfig {
    pub(crate) spec: ProviderSpec,
    pub(crate) base_url: String,
    pub(crate) api_key: Option<String>,
    pub(crate) model: String,
    pub(crate) timeout: Duration,
    pub(crate) extra_headers: BTreeMap<String, String>,
    pub(crate) transport: DynTransport,
}

impl fmt::Debug for ApiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiConfig")
            .field("provider", &self.spec.name)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("model", &self.model)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl ApiConfig {
    /// Start a builder for `model` against `spec`.
    pub fn builder(spec: ProviderSpec, model: impl Into<String>) -> ApiConfigBuilder {
        ApiConfigBuilder {
            spec,
            model: model.into(),
            base_url: None,
            api_key: None,
            timeout: Duration::from_secs(600),
            extra_headers: BTreeMap::new(),
            transport: None,
            read_env: true,
        }
    }

    /// Model name sent to the provider.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Resolved base URL (no trailing slash).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// POST JSON to `url`, returning the decoded body. Non-2xx responses become typed errors with
    /// the API key redacted.
    pub(crate) async fn post_json(&self, url: &str, body: &Value, ctx: &ExecutionContext) -> Result<Value> {
        ctx.check_cancelled()?;
        let mut http = HttpRequest::post(url).json(body).timeout(Some(self.timeout)).header("accept", "application/json");
        if let Some(k) = &self.api_key {
            http = http.bearer(k);
        }
        for (k, v) in &self.extra_headers {
            http.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(k));
            http = http.header(k.clone(), v.clone());
        }
        let resp = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => return Err(NexuraError::Cancelled),
            r = self.transport.send(http) => r?,
        };
        if resp.is_success() {
            return resp.json().await.map_err(|e| NexuraError::ProviderResponse {
                provider: self.spec.name.into(),
                message: format!("failed to read response: {e}"),
            });
        }
        let status = resp.status;
        let retry_after = resp.retry_after();
        let text = resp.text().await.unwrap_or_default();
        Err(map_http_error(self.spec.name, status, retry_after, &text, self.api_key.as_deref()))
    }

    pub(crate) fn bad_response(&self, message: impl Into<String>) -> NexuraError {
        NexuraError::ProviderResponse { provider: self.spec.name.into(), message: message.into() }
    }
}

/// Builder for [`ApiConfig`]: key from the environment with explicit override, base URL override,
/// timeout, extra headers and an injectable transport.
pub struct ApiConfigBuilder {
    spec: ProviderSpec,
    model: String,
    base_url: Option<String>,
    api_key: Option<String>,
    timeout: Duration,
    extra_headers: BTreeMap<String, String>,
    transport: Option<DynTransport>,
    read_env: bool,
}

impl ApiConfigBuilder {
    /// Override the base URL (gateways, self-hosted servers, test servers).
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// Set the API key explicitly (takes precedence over the environment).
    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// Do not read environment variables.
    pub fn no_env(mut self) -> Self {
        self.read_env = false;
        self
    }

    /// Override the model name.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Request timeout (default 600 s).
    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    /// Add a header sent on every request.
    pub fn extra_header(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.extra_headers.insert(k.into(), v.into());
        self
    }

    /// Inject an HTTP transport (use `MockTransport` in tests).
    pub fn transport(mut self, t: DynTransport) -> Self {
        self.transport = Some(t);
        self
    }

    /// Finish. Fails on an empty model, a missing mandatory base URL or a missing mandatory key.
    pub fn build(self) -> Result<ApiConfig> {
        let name = self.spec.name;
        if self.model.trim().is_empty() {
            return Err(NexuraError::Config(format!("{name}: model must not be empty")));
        }
        let env = |names: &[&str]| -> Option<String> {
            if !self.read_env {
                return None;
            }
            names.iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.trim().is_empty()))
        };
        let api_key = self.api_key.clone().filter(|k| !k.is_empty()).or_else(|| env(self.spec.key_envs));
        let explicit_base = self.base_url.clone().filter(|b| !b.trim().is_empty()).or_else(|| env(self.spec.base_envs));
        let using_default = explicit_base.is_none();
        let mut base = match (explicit_base, self.spec.default_base) {
            (Some(b), _) => b,
            (None, Some(d)) => d.to_string(),
            (None, None) => {
                return Err(NexuraError::Config(format!(
                    "{name}: no base URL (call .base_url(..) or set {})",
                    self.spec.base_envs.join(" / ")
                )))
            }
        };
        if using_default {
            if let (Some((prefix, alt)), Some(k)) = (self.spec.key_prefix_base, api_key.as_deref()) {
                if k.starts_with(prefix) {
                    base = alt.to_string();
                }
            }
        }
        let base_url = base.trim_end_matches('/').to_string();
        if api_key.is_none() && self.spec.key == KeyPolicy::OnDefaultBase && using_default {
            return Err(NexuraError::Config(format!(
                "{name}: no API key (set {} or call .api_key(..))",
                self.spec.key_envs.first().copied().unwrap_or("an API key variable")
            )));
        }
        Ok(ApiConfig {
            spec: self.spec,
            base_url,
            api_key,
            model: self.model,
            timeout: self.timeout,
            extra_headers: self.extra_headers,
            transport: self.transport.unwrap_or_else(ReqwestTransport::shared),
        })
    }
}

/// `{base}/{suffix}`, or `base` unchanged when it already ends with `suffix`.
pub fn join_route(base: &str, suffix: &str) -> String {
    let b = base.trim_end_matches('/');
    let s = suffix.trim_matches('/');
    if b.ends_with(&format!("/{s}")) {
        b.to_string()
    } else {
        format!("{b}/{s}")
    }
}

const CONTEXT_PHRASES: &[&str] = &[
    "too many tokens",
    "too long",
    "context length",
    "context window",
    "exceeds the maximum",
    "maximum context",
    "max_total_embedding_tokens",
    "token limit",
    "input length",
];

/// Map a failed HTTP response to a typed error; `secrets` are redacted from the message.
///
/// 401/403 -> auth; 429 -> rate limited (quota/credit wording marks it non-retryable); >=500 ->
/// server; 413, or 400/422/424 with over-length wording -> context length; other 4xx -> client.
pub fn map_http_error(provider: &str, status: u16, retry_after: Option<Duration>, body: &str, api_key: Option<&str>) -> NexuraError {
    let secrets: Vec<&str> = api_key.into_iter().collect();
    let raw = serde_json::from_str::<Value>(body).ok().and_then(|v| extract_message(&v)).unwrap_or_else(|| body.to_string());
    let message = safe_error_snippet(&raw, &secrets);
    let provider = provider.to_string();
    let lower = message.to_lowercase();
    match status {
        401 | 403 => NexuraError::ProviderAuth { provider, message },
        429 => NexuraError::ProviderRateLimited {
            provider,
            retry_after,
            quota_exceeded: lower.contains("quota") || lower.contains("credit") || lower.contains("billing"),
            message,
        },
        s if s >= 500 => NexuraError::ProviderServer { provider, status: s, message },
        s => {
            if s == 413 || (matches!(s, 400 | 422 | 424) && CONTEXT_PHRASES.iter().any(|p| lower.contains(p))) {
                NexuraError::ProviderContextLength { provider, message }
            } else {
                NexuraError::ProviderClient { provider, status: s, message, code: None }
            }
        }
    }
}

fn extract_message(v: &Value) -> Option<String> {
    for key in ["message", "detail", "error"] {
        match v.get(key) {
            Some(Value::String(s)) => return Some(s.clone()),
            Some(Value::Object(o)) => {
                if let Some(Value::String(s)) = o.get("message") {
                    return Some(s.clone());
                }
            }
            Some(other) if !other.is_null() => return Some(other.to_string()),
            _ => {}
        }
    }
    None
}

/// Token counts reported for one call.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Tokens {
    pub prompt: Option<u64>,
    pub total: Option<u64>,
}

impl Tokens {
    pub(crate) fn both(n: u64) -> Self {
        Self { prompt: Some(n), total: Some(n) }
    }

    /// Read `usage.{prompt_tokens,input_tokens,total_tokens}`; `None` when nothing is reported.
    pub(crate) fn from_usage(v: &Value) -> Option<Self> {
        let u = v.get("usage")?;
        let prompt = u.get("prompt_tokens").or_else(|| u.get("input_tokens")).and_then(Value::as_u64);
        let total = u.get("total_tokens").and_then(Value::as_u64);
        match (prompt, total) {
            (None, None) => None,
            (p, t) => Some(Self { prompt: p.or(t), total: t.or(p) }),
        }
    }
}

/// Sums per-call token counts; yields a [`Usage`] only if at least one call reported tokens.
#[derive(Default)]
pub(crate) struct UsageAcc {
    calls: usize,
    reported: usize,
    prompt: Option<u64>,
    total: Option<u64>,
}

impl UsageAcc {
    pub(crate) fn add(&mut self, t: Option<Tokens>) {
        self.calls += 1;
        if let Some(t) = t {
            self.reported += 1;
            if let Some(p) = t.prompt {
                *self.prompt.get_or_insert(0) += p;
            }
            if let Some(x) = t.total {
                *self.total.get_or_insert(0) += x;
            }
        }
    }

    pub(crate) fn finish(self) -> Option<Usage> {
        if self.reported == 0 {
            return None;
        }
        Some(Usage { prompt_tokens: self.prompt, total_tokens: self.total, is_complete: self.reported == self.calls, ..Default::default() })
    }
}

/// Decode a JSON array of numbers.
pub(crate) fn parse_vector(v: &Value, provider: &str) -> Result<Vec<f32>> {
    let arr = v.as_array().ok_or_else(|| NexuraError::ProviderResponse { provider: provider.into(), message: "embedding is not an array".into() })?;
    arr.iter()
        .map(|x| {
            x.as_f64().map(|f| f as f32).ok_or_else(|| NexuraError::ProviderResponse {
                provider: provider.into(),
                message: "embedding contains a non-numeric value".into(),
            })
        })
        .collect()
}

/// Decode an OpenAI-shaped `data: [{index, embedding}]` list into input order.
pub(crate) fn parse_openai_data(v: &Value, expected: usize, provider: &str) -> Result<Vec<Vec<f32>>> {
    let bad = |m: String| NexuraError::ProviderResponse { provider: provider.into(), message: m };
    let data = v.get("data").and_then(Value::as_array).ok_or_else(|| bad("response has no `data` array".into()))?;
    if data.len() != expected {
        return Err(bad(format!("expected {expected} embeddings, got {}", data.len())));
    }
    let mut slots: Vec<Option<Vec<f32>>> = vec![None; expected];
    for (pos, item) in data.iter().enumerate() {
        let idx = item.get("index").and_then(Value::as_u64).map(|i| i as usize).unwrap_or(pos);
        if idx >= expected || slots[idx].is_some() {
            return Err(bad(format!("invalid or duplicate embedding index {idx}")));
        }
        let e = item.get("embedding").ok_or_else(|| bad("data item has no `embedding`".into()))?;
        slots[idx] = Some(parse_vector(e, provider)?);
    }
    Ok(slots.into_iter().flatten().collect())
}

/// How [`embed_batches`] splits and sends a call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Batching {
    /// Texts per request (minimum 1).
    pub size: usize,
    /// Requests in flight at once (minimum 1).
    pub concurrency: usize,
}

/// Send `texts` in batches of `batching.size`, up to `batching.concurrency` requests at once, and
/// merge the results in input order. The first failing batch (in input order) fails the call.
pub(crate) async fn embed_batches<B, P>(
    cfg: &ApiConfig,
    url: &str,
    texts: &[String],
    batching: Batching,
    ctx: &ExecutionContext,
    build: B,
    parse: P,
) -> Result<EmbeddingResult>
where
    B: Fn(&[String]) -> Value,
    P: Fn(&Value, usize) -> Result<(Vec<Vec<f32>>, Option<Tokens>)>,
{
    let (build, parse) = (&build, &parse);
    let futs: Vec<_> = texts
        .chunks(batching.size.max(1))
        .map(|batch| async move {
            ctx.check_cancelled()?;
            let resp = cfg.post_json(url, &build(batch), ctx).await?;
            parse(&resp, batch.len())
        })
        .collect();
    let pages: Vec<_> = futures::stream::iter(futs).buffered(batching.concurrency.max(1)).try_collect().await?;
    let mut vectors = Vec::with_capacity(texts.len());
    let mut acc = UsageAcc::default();
    for (vs, tokens) in pages {
        vectors.extend(vs);
        acc.add(tokens);
    }
    let usage = acc.finish();
    Ok(EmbeddingResult { vectors, usage, model: Some(cfg.model.clone()) })
}

/// Hits and token count of one rerank call; indices are relative to the batch sent.
pub(crate) struct RerankPage {
    pub hits: Vec<RerankHit>,
    pub tokens: Option<Tokens>,
}

/// Decode `[{index_key, score_key}]` items.
pub(crate) fn parse_rank_items(items: &[Value], index_key: &str, score_key: &str, provider: &str) -> Result<Vec<RerankHit>> {
    items
        .iter()
        .map(|r| {
            let idx = r.get(index_key).and_then(Value::as_u64);
            let score = r.get(score_key).and_then(Value::as_f64);
            match (idx, score) {
                (Some(i), Some(s)) => Ok(RerankHit { index: i as usize, relevance_score: s as f32, document: None }),
                _ => Err(NexuraError::ProviderResponse { provider: provider.into(), message: format!("invalid rerank result: {r}") }),
            }
        })
        .collect()
}

/// Validate, split the documents into batches of at most `max_batch`, call `call(batch_docs, top_n)`
/// per batch, offset indices, then normalize (best first, `top_n`) and echo documents when asked.
pub(crate) async fn rerank_batches<F, Fut>(provider: &str, model: &str, req: &RerankRequest, max_batch: usize, mut call: F) -> Result<RerankResult>
where
    F: FnMut(Vec<String>, Option<usize>) -> Fut,
    Fut: Future<Output = Result<RerankPage>>,
{
    req.validate()?;
    if req.documents.is_empty() {
        return Ok(RerankResult { model: Some(model.to_string()), ..Default::default() });
    }
    let mut hits: Vec<RerankHit> = Vec::new();
    let mut acc = UsageAcc::default();
    let mut offset = 0;
    for batch in req.documents.chunks(max_batch.max(1)) {
        let page = call(batch.to_vec(), req.top_n).await?;
        for mut h in page.hits {
            if h.index >= batch.len() {
                return Err(NexuraError::ProviderResponse {
                    provider: provider.into(),
                    message: format!("rerank result index {} out of range for {} documents", h.index, batch.len()),
                });
            }
            h.index += offset;
            hits.push(h);
        }
        acc.add(page.tokens);
        offset += batch.len();
    }
    let mut result = RerankResult { results: hits, usage: acc.finish(), search_units: None, model: Some(model.to_string()) }
        .normalize(req.documents.len(), req.top_n);
    if req.return_documents {
        for h in &mut result.results {
            h.document = req.documents.get(h.index).cloned();
        }
    }
    Ok(result)
}

#[cfg(test)]
pub(crate) mod test_util {
    use super::*;
    use nexura_core::http::MockTransport;

    pub fn ctx() -> ExecutionContext {
        ExecutionContext::new()
    }

    pub fn body(m: &MockTransport) -> Value {
        m.last_request().unwrap().json_body().unwrap()
    }

    pub fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: ProviderSpec = ProviderSpec {
        name: "demo",
        default_base: Some("https://api.demo.test/v1"),
        key_envs: &["NEXURA_TEST_DEMO_KEY_UNSET"],
        base_envs: &["NEXURA_TEST_DEMO_BASE_UNSET"],
        key: KeyPolicy::OnDefaultBase,
        key_prefix_base: Some(("al-", "https://alt.demo.test/v1")),
    };

    #[test]
    fn join_route_rules() {
        assert_eq!(join_route("http://h/v1/", "embeddings"), "http://h/v1/embeddings");
        assert_eq!(join_route("http://h/v1/embeddings", "embeddings"), "http://h/v1/embeddings");
        assert_eq!(join_route("http://h", "/rerank"), "http://h/rerank");
    }

    #[test]
    fn builder_key_and_base_rules() {
        assert!(matches!(ApiConfig::builder(SPEC, "m").build(), Err(NexuraError::Config(_))));
        assert!(ApiConfig::builder(SPEC, "m").base_url("http://gw/").build().is_ok());
        assert!(ApiConfig::builder(SPEC, " ").api_key("k").build().is_err());
        let c = ApiConfig::builder(SPEC, "m").api_key("secret-key").build().unwrap();
        assert_eq!(c.base_url(), "https://api.demo.test/v1");
        assert!(!format!("{c:?}").contains("secret-key"));
        let alt = ApiConfig::builder(SPEC, "m").api_key("al-123").build().unwrap();
        assert_eq!(alt.base_url(), "https://alt.demo.test/v1");
        let explicit = ApiConfig::builder(SPEC, "m").api_key("al-123").base_url("http://x").build().unwrap();
        assert_eq!(explicit.base_url(), "http://x");
        let selfhosted = ProviderSpec { default_base: None, key: KeyPolicy::Optional, ..SPEC };
        assert!(ApiConfig::builder(selfhosted, "m").build().is_err());
        assert!(ApiConfig::builder(selfhosted, "m").base_url("http://x").build().is_ok());
    }

    #[test]
    fn error_mapping_and_redaction() {
        assert!(matches!(map_http_error("p", 401, None, r#"{"detail":"bad"}"#, None), NexuraError::ProviderAuth { .. }));
        let e = map_http_error("p", 429, Some(Duration::from_secs(2)), r#"{"error":{"message":"slow down"}}"#, None);
        assert_eq!(e.retry_after(), Some(Duration::from_secs(2)));
        assert!(e.is_retryable());
        assert_eq!(map_http_error("p", 429, None, "You have no credits", None).code(), "PROVIDER_QUOTA_EXCEEDED");
        assert!(matches!(map_http_error("p", 503, None, "down", None), NexuraError::ProviderServer { status: 503, .. }));
        assert!(matches!(map_http_error("p", 413, None, "{}", None), NexuraError::ProviderContextLength { .. }));
        assert!(matches!(map_http_error("p", 400, None, r#"{"detail":"input is too long"}"#, None), NexuraError::ProviderContextLength { .. }));
        assert!(matches!(map_http_error("p", 402, None, "pay", None), NexuraError::ProviderClient { status: 402, .. }));
        let e = map_http_error("p", 401, None, r#"{"message":"bad key sk-abc123xyz"}"#, Some("sk-abc123xyz"));
        assert!(!e.to_string().contains("sk-abc123xyz"));
    }

    #[test]
    fn usage_accumulation_never_fabricates() {
        let mut a = UsageAcc::default();
        a.add(None);
        assert!(a.finish().is_none());
        let mut a = UsageAcc::default();
        a.add(Some(Tokens::both(3)));
        a.add(None);
        let u = a.finish().unwrap();
        assert_eq!(u.total_tokens, Some(3));
        assert!(!u.is_complete);
        let mut a = UsageAcc::default();
        a.add(Some(Tokens::both(3)));
        a.add(Some(Tokens::both(4)));
        let u = a.finish().unwrap();
        assert_eq!((u.prompt_tokens, u.total_tokens, u.is_complete), (Some(7), Some(7), true));
    }

    #[test]
    fn openai_data_reorders_by_index() {
        let v = serde_json::json!({"data":[{"index":1,"embedding":[2.0]},{"index":0,"embedding":[1.0]}]});
        assert_eq!(parse_openai_data(&v, 2, "p").unwrap(), vec![vec![1.0], vec![2.0]]);
        assert!(parse_openai_data(&v, 3, "p").is_err());
        let dup = serde_json::json!({"data":[{"index":0,"embedding":[1.0]},{"index":0,"embedding":[1.0]}]});
        assert!(parse_openai_data(&dup, 2, "p").is_err());
    }
}
