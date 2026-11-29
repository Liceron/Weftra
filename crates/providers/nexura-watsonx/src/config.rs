//! [`WatsonxConfig`], IAM token cache and the shared authorised HTTP helper.
//!
//! Auth modes:
//! * **IAM API key** (IBM Cloud): `POST https://iam.cloud.ibm.com/identity/token`, form
//!   `grant_type=urn:ibm:params:oauth:grant-type:apikey&apikey=...`, response `access_token` +
//!   `expires_in` (seconds) (<https://cloud.ibm.com/docs/account?topic=account-iamtoken_from_apikey>,
//!   reference-confirmed; the IBM docs page could not be fetched). The token is cached until one minute
//!   before expiry and refreshed automatically; concurrent callers share one exchange.
//! * **Pre-issued bearer token**: sent as-is.
//! * **Cloud Pak for Data `ZenApiKey`**: `Authorization: ZenApiKey <key>`.
//!
//! API calls: `https://{region}.ml.cloud.ibm.com/ml/v1/...?version=YYYY-MM-DD`
//! (<https://cloud.ibm.com/apidocs/watsonx-ai>).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use nexura_core::context::ExecutionContext;
use nexura_core::error::{NexuraError, Result};
use nexura_core::http::{DynTransport, HttpRequest, HttpResponse, ReqwestTransport};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::error::{from_http_error, PROVIDER};

/// Default IAM token endpoint.
pub const DEFAULT_IAM_URL: &str = "https://iam.cloud.ibm.com/identity/token";
/// Default `version` query value (LiteLLM's `WATSONX_DEFAULT_API_VERSION`; not stated on the docs page, override with `api_version`).
pub const DEFAULT_API_VERSION: &str = "2024-03-13";
/// Refresh the IAM token this long before it expires.
pub const TOKEN_REFRESH_BUFFER: Duration = Duration::from_secs(60);

const FORM: &AsciiSet = &NON_ALPHANUMERIC.remove(b'_').remove(b'-').remove(b'.').remove(b'~');

/// Wall clock in unix milliseconds (injectable for tests).
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_clock() -> Clock {
    Arc::new(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0))
}

/// How requests are authenticated.
#[derive(Clone)]
pub enum WatsonxAuth {
    /// IBM Cloud API key, exchanged for an IAM bearer token.
    ApiKey(String),
    /// A pre-issued bearer token (not refreshed).
    BearerToken(String),
    /// Cloud Pak for Data `ZenApiKey` value.
    ZenApiKey(String),
}

impl fmt::Debug for WatsonxAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            WatsonxAuth::ApiKey(_) => "ApiKey(***)",
            WatsonxAuth::BearerToken(_) => "BearerToken(***)",
            WatsonxAuth::ZenApiKey(_) => "ZenApiKey(***)",
        })
    }
}

struct Cached {
    token: String,
    expires_at_ms: i64,
}

#[derive(Default)]
pub(crate) struct TokenCache {
    slot: Mutex<Option<Cached>>,
}

/// Configuration shared by [`WatsonxChat`](crate::WatsonxChat) and [`WatsonxEmbeddings`](crate::WatsonxEmbeddings).
#[derive(Clone)]
pub struct WatsonxConfig {
    /// Service base URL (`https://us-south.ml.cloud.ibm.com`), without trailing slash.
    pub base_url: String,
    /// IAM token endpoint.
    pub iam_url: String,
    /// Authentication.
    pub auth: WatsonxAuth,
    /// Project the call runs in (preferred over the space when both are set).
    pub project_id: Option<String>,
    /// Deployment space the call runs in.
    pub space_id: Option<String>,
    /// `version` query parameter.
    pub api_version: String,
    /// Model id (`ibm/granite-3-8b-instruct`, `deployment/<id>` for a deployed model).
    pub model: String,
    /// Send `max_completion_tokens` instead of the (deprecated, but version-stable) `max_tokens`.
    pub use_max_completion_tokens: bool,
    /// Request timeout.
    pub timeout: Duration,
    /// Extra headers on API calls.
    pub extra_headers: BTreeMap<String, String>,
    /// HTTP transport (also used for the IAM call).
    pub transport: DynTransport,
    pub(crate) clock: Clock,
    pub(crate) cache: Arc<TokenCache>,
}

impl fmt::Debug for WatsonxConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatsonxConfig")
            .field("base_url", &self.base_url)
            .field("auth", &self.auth)
            .field("project_id", &self.project_id)
            .field("space_id", &self.space_id)
            .field("api_version", &self.api_version)
            .field("model", &self.model)
            .finish()
    }
}

impl WatsonxConfig {
    /// Start a builder for `model`.
    pub fn builder(model: impl Into<String>) -> WatsonxConfigBuilder {
        WatsonxConfigBuilder::new(model)
    }

    fn secret(&self) -> &str {
        match &self.auth {
            WatsonxAuth::ApiKey(s) | WatsonxAuth::BearerToken(s) | WatsonxAuth::ZenApiKey(s) => s,
        }
    }

    fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    /// `model_id` plus `project_id` / `space_id` body fields (empty for deployments).
    pub(crate) fn scope_fields(&self, body: &mut serde_json::Map<String, Value>) -> Result<()> {
        body.insert("model_id".into(), self.model.clone().into());
        if let Some(p) = &self.project_id {
            body.insert("project_id".into(), p.clone().into());
        } else if let Some(s) = &self.space_id {
            body.insert("space_id".into(), s.clone().into());
        } else {
            return Err(NexuraError::Config("watsonx: project_id or space_id is required (WATSONX_PROJECT_ID / WATSONX_SPACE_ID)".into()));
        }
        Ok(())
    }

    /// `{base}{path}?version=...`
    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{}?version={}", self.base_url, path, utf8_percent_encode(&self.api_version, FORM))
    }

    async fn send_raw(&self, http: HttpRequest, ctx: &ExecutionContext) -> Result<HttpResponse> {
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => Err(NexuraError::Cancelled),
            r = self.transport.send(http) => r,
        }
    }

    async fn exchange(&self, api_key: &str, ctx: &ExecutionContext) -> Result<(String, i64)> {
        let form = format!(
            "grant_type={}&apikey={}",
            utf8_percent_encode("urn:ibm:params:oauth:grant-type:apikey", FORM),
            utf8_percent_encode(api_key, FORM)
        );
        let http = HttpRequest::post(self.iam_url.clone())
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(form)
            .timeout(Some(Duration::from_secs(30)));
        let resp = self.send_raw(http, ctx).await?;
        if !resp.is_success() {
            let (status, ra) = (resp.status, resp.retry_after());
            let text = resp.text().await.unwrap_or_default();
            return Err(from_http_error(status, ra, &text, &[api_key]));
        }
        let v = resp.json().await.map_err(|e| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: format!("invalid IAM response: {e}") })?;
        let token = v
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| NexuraError::ProviderResponse { provider: PROVIDER.into(), message: "IAM response has no access_token".into() })?
            .to_string();
        let now = self.now_ms();
        let expires_at = match (v.get("expires_in").and_then(Value::as_i64), v.get("expiration").and_then(Value::as_i64)) {
            (Some(s), _) => now + s * 1000,
            (None, Some(abs)) => abs * 1000,
            _ => now + 55 * 60 * 1000,
        };
        Ok((token, expires_at))
    }

    /// The `Authorization` header value; for API keys this is a cached IAM bearer token.
    pub(crate) async fn authorization(&self, ctx: &ExecutionContext) -> Result<String> {
        match &self.auth {
            WatsonxAuth::BearerToken(t) => Ok(format!("Bearer {t}")),
            WatsonxAuth::ZenApiKey(k) => Ok(format!("ZenApiKey {k}")),
            WatsonxAuth::ApiKey(key) => {
                let mut slot = self.cache.slot.lock().await;
                let buffer = TOKEN_REFRESH_BUFFER.as_millis() as i64;
                if let Some(c) = slot.as_ref() {
                    if self.now_ms() < c.expires_at_ms - buffer {
                        return Ok(format!("Bearer {}", c.token));
                    }
                }
                let (token, expires_at_ms) = self.exchange(key, ctx).await?;
                *slot = Some(Cached { token: token.clone(), expires_at_ms });
                Ok(format!("Bearer {token}"))
            }
        }
    }

    /// Drop the cached IAM token, but only while it is still `token` (the one that was rejected): when
    /// concurrent calls get a 401 for the same token, the first one clears it and refreshes, and the
    /// later ones keep the fresh token instead of forcing another exchange.
    async fn invalidate(&self, token: &str) {
        let mut slot = self.cache.slot.lock().await;
        if slot.as_ref().is_some_and(|c| c.token == token) {
            *slot = None;
        }
    }

    /// POST JSON to `url`. A 401 with an IAM-exchanged token drops that token from the cache (unless a
    /// concurrent call already replaced it) and retries once.
    pub(crate) async fn post(
        &self,
        url: String,
        body: &Value,
        extra: &BTreeMap<String, String>,
        timeout: Option<Duration>,
        stream: bool,
        ctx: &ExecutionContext,
    ) -> Result<HttpResponse> {
        let mut retried = false;
        loop {
            let authz = self.authorization(ctx).await?;
            let mut http = HttpRequest::post(url.clone())
                .json(body)
                .timeout(Some(timeout.unwrap_or(self.timeout)))
                .header("authorization", authz.clone())
                .header("accept", if stream { "text/event-stream" } else { "application/json" });
            for (k, v) in self.extra_headers.iter().chain(extra.iter()) {
                http.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(k));
                http = http.header(k.clone(), v.clone());
            }
            let resp = self.send_raw(http, ctx).await?;
            if resp.is_success() {
                return Ok(resp);
            }
            let (status, ra) = (resp.status, resp.retry_after());
            let text = resp.text().await.unwrap_or_default();
            if status == 401 && !retried && matches!(self.auth, WatsonxAuth::ApiKey(_)) {
                retried = true;
                self.invalidate(authz.strip_prefix("Bearer ").unwrap_or(&authz)).await;
                continue;
            }
            let bearer = authz.rsplit(' ').next().unwrap_or_default();
            return Err(from_http_error(status, ra, &text, &[self.secret(), bearer]));
        }
    }
}

type EnvFn = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Builder for [`WatsonxConfig`].
pub struct WatsonxConfigBuilder {
    base_url: Option<String>,
    region: Option<String>,
    iam_url: Option<String>,
    api_key: Option<String>,
    token: Option<String>,
    zen_api_key: Option<String>,
    project_id: Option<String>,
    space_id: Option<String>,
    api_version: Option<String>,
    model: String,
    use_max_completion_tokens: bool,
    timeout: Duration,
    extra_headers: BTreeMap<String, String>,
    transport: Option<DynTransport>,
    clock: Option<Clock>,
    env: EnvFn,
}

impl WatsonxConfigBuilder {
    fn new(model: impl Into<String>) -> Self {
        Self {
            base_url: None,
            region: None,
            iam_url: None,
            api_key: None,
            token: None,
            zen_api_key: None,
            project_id: None,
            space_id: None,
            api_version: None,
            model: model.into(),
            use_max_completion_tokens: false,
            timeout: Duration::from_secs(600),
            extra_headers: BTreeMap::new(),
            transport: None,
            clock: None,
            env: Box::new(|k| std::env::var(k).ok().filter(|v| !v.is_empty())),
        }
    }

    /// Service URL (default `WATSONX_API_BASE`, `WATSONX_URL`, `WX_URL`, `WML_URL`).
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// IBM Cloud region (`us-south`, `eu-de`, ...) -> `https://{region}.ml.cloud.ibm.com` (default `WATSONX_REGION`, `WX_REGION`).
    pub fn region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// IAM endpoint (default `WATSONX_IAM_URL`, then [`DEFAULT_IAM_URL`]).
    pub fn iam_url(mut self, url: impl Into<String>) -> Self {
        self.iam_url = Some(url.into());
        self
    }

    /// IBM Cloud API key (default `WX_API_KEY`, `WATSONX_API_KEY`, `WATSONX_APIKEY`).
    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// Pre-issued bearer token (default `WATSONX_TOKEN`); wins over an API key.
    pub fn token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Cloud Pak for Data `ZenApiKey` (default `WATSONX_ZENAPIKEY`).
    pub fn zen_api_key(mut self, key: impl Into<String>) -> Self {
        self.zen_api_key = Some(key.into());
        self
    }

    /// Project id (default `WATSONX_PROJECT_ID`, `WX_PROJECT_ID`).
    pub fn project_id(mut self, id: impl Into<String>) -> Self {
        self.project_id = Some(id.into());
        self
    }

    /// Deployment space id (default `WATSONX_DEPLOYMENT_SPACE_ID`, `WATSONX_SPACE_ID`, `WX_SPACE_ID`).
    pub fn space_id(mut self, id: impl Into<String>) -> Self {
        self.space_id = Some(id.into());
        self
    }

    /// `version` query value.
    pub fn api_version(mut self, v: impl Into<String>) -> Self {
        self.api_version = Some(v.into());
        self
    }

    /// Send `max_completion_tokens` (documented replacement) instead of `max_tokens`.
    pub fn use_max_completion_tokens(mut self, yes: bool) -> Self {
        self.use_max_completion_tokens = yes;
        self
    }

    /// Request timeout.
    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    /// Add a header sent on every API call.
    pub fn extra_header(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.extra_headers.insert(k.into(), v.into());
        self
    }

    /// Inject the HTTP transport.
    pub fn transport(mut self, t: DynTransport) -> Self {
        self.transport = Some(t);
        self
    }

    /// Replace the clock (unix milliseconds); for tests.
    pub fn clock(mut self, c: Clock) -> Self {
        self.clock = Some(c);
        self
    }

    /// Replace the environment lookup (tests).
    pub fn env_lookup(mut self, f: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        self.env = Box::new(f);
        self
    }

    /// Do not read environment variables.
    pub fn no_env(self) -> Self {
        self.env_lookup(|_| None)
    }

    /// Finish; fails without a service URL or credentials.
    pub fn build(self) -> Result<WatsonxConfig> {
        if self.model.trim().is_empty() {
            return Err(NexuraError::Config("watsonx: model must not be empty".into()));
        }
        let env = &self.env;
        let first = |names: &[&str]| names.iter().find_map(|n| env(n));
        let region = self.region.filter(|r| !r.is_empty()).or_else(|| first(&["WATSONX_REGION", "WX_REGION"]));
        let base_url = self
            .base_url
            .filter(|u| !u.is_empty())
            .or_else(|| first(&["WATSONX_API_BASE", "WATSONX_URL", "WX_URL", "WML_URL"]))
            .or_else(|| region.map(|r| format!("https://{r}.ml.cloud.ibm.com")))
            .ok_or_else(|| NexuraError::Config("watsonx: no service URL (set WATSONX_URL, WATSONX_REGION or call .base_url(..))".into()))?;
        let auth = if let Some(t) = self.token.filter(|t| !t.is_empty()) {
            WatsonxAuth::BearerToken(t)
        } else if let Some(k) = self.api_key.filter(|k| !k.is_empty()) {
            WatsonxAuth::ApiKey(k)
        } else if let Some(z) = self.zen_api_key.filter(|k| !k.is_empty()) {
            WatsonxAuth::ZenApiKey(z)
        } else if let Some(t) = env("WATSONX_TOKEN") {
            WatsonxAuth::BearerToken(t)
        } else if let Some(k) = first(&["WX_API_KEY", "WATSONX_API_KEY", "WATSONX_APIKEY"]) {
            WatsonxAuth::ApiKey(k)
        } else if let Some(z) = env("WATSONX_ZENAPIKEY") {
            WatsonxAuth::ZenApiKey(z)
        } else {
            return Err(NexuraError::Config("watsonx: no credentials (set WATSONX_API_KEY, WATSONX_TOKEN or WATSONX_ZENAPIKEY)".into()));
        };
        let project_id = self.project_id.filter(|v| !v.is_empty()).or_else(|| first(&["WATSONX_PROJECT_ID", "WX_PROJECT_ID"]));
        let space_id = self.space_id.filter(|v| !v.is_empty()).or_else(|| first(&["WATSONX_DEPLOYMENT_SPACE_ID", "WATSONX_SPACE_ID", "WX_SPACE_ID"]));
        let is_deployment = self.model.starts_with("deployment/");
        if project_id.is_none() && space_id.is_none() && !is_deployment {
            return Err(NexuraError::Config("watsonx: project_id or space_id is required (WATSONX_PROJECT_ID / WATSONX_SPACE_ID)".into()));
        }
        Ok(WatsonxConfig {
            base_url: base_url.trim_end_matches('/').to_string(),
            iam_url: self.iam_url.filter(|u| !u.is_empty()).or_else(|| env("WATSONX_IAM_URL")).unwrap_or_else(|| DEFAULT_IAM_URL.into()),
            auth,
            project_id,
            space_id,
            api_version: self.api_version.filter(|v| !v.is_empty()).unwrap_or_else(|| DEFAULT_API_VERSION.into()),
            model: self.model,
            use_max_completion_tokens: self.use_max_completion_tokens,
            timeout: self.timeout,
            extra_headers: self.extra_headers,
            transport: self.transport.unwrap_or_else(ReqwestTransport::shared),
            clock: self.clock.unwrap_or_else(system_clock),
            cache: Arc::new(TokenCache::default()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_resolution_and_masking() {
        let c = WatsonxConfig::builder("ibm/granite")
            .env_lookup(|k| match k {
                "WATSONX_URL" => Some("https://eu-de.ml.cloud.ibm.com/".into()),
                "WATSONX_APIKEY" => Some("ibm-key-123".into()),
                "WX_PROJECT_ID" => Some("proj".into()),
                _ => None,
            })
            .build()
            .unwrap();
        assert_eq!(c.base_url, "https://eu-de.ml.cloud.ibm.com");
        assert!(matches!(c.auth, WatsonxAuth::ApiKey(ref k) if k == "ibm-key-123"));
        assert_eq!(c.project_id.as_deref(), Some("proj"));
        assert_eq!(c.api_version, DEFAULT_API_VERSION);
        assert_eq!(c.iam_url, DEFAULT_IAM_URL);
        assert!(!format!("{c:?}").contains("ibm-key-123"));
    }

    #[test]
    fn region_zen_and_token_priority() {
        let c = WatsonxConfig::builder("m").no_env().region("us-south").zen_api_key("zk").space_id("sp").build().unwrap();
        assert_eq!(c.base_url, "https://us-south.ml.cloud.ibm.com");
        assert!(matches!(c.auth, WatsonxAuth::ZenApiKey(_)));
        let c = WatsonxConfig::builder("m").no_env().base_url("http://x").api_key("k").token("t").project_id("p").build().unwrap();
        assert!(matches!(c.auth, WatsonxAuth::BearerToken(_)));
    }

    #[test]
    fn validation() {
        assert!(WatsonxConfig::builder("m").no_env().api_key("k").project_id("p").build().is_err(), "no url");
        assert!(WatsonxConfig::builder("m").no_env().base_url("http://x").project_id("p").build().is_err(), "no credentials");
        assert!(WatsonxConfig::builder("m").no_env().base_url("http://x").api_key("k").build().is_err(), "no project/space");
        assert!(WatsonxConfig::builder("deployment/abc").no_env().base_url("http://x").api_key("k").build().is_ok());
        assert!(WatsonxConfig::builder(" ").no_env().base_url("http://x").api_key("k").project_id("p").build().is_err());
    }
}
