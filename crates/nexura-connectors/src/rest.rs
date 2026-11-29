//! REST helper shared by the JSON API connectors: base URL + path, standard headers, bearer or
//! basic auth, and (for Slack/GitHub/Google) transparent OAuth / GitHub App refresh.

use std::sync::Arc;

use base64::Engine;
use nexura_core::http::Method;
use serde_json::Value;

use crate::auth;
use crate::connector::Call;
use crate::error::{ConnectorError, ErrorCode, Result};
use crate::http::{HttpResult, Req};

/// How the credential is presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthStyle {
    /// `Authorization: Bearer <secret>`.
    Bearer,
    /// `Authorization: Basic base64(<secret>)` (secret is `user:password`).
    Basic,
}

/// Supplies a GitHub App JWT (host-managed signing).
pub type JwtProvider = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// OAuth refresh configuration of a connector family.
#[derive(Clone)]
pub struct RefreshSpec {
    /// Family name used in the single-flight key (`github`, `google`, `slack`).
    pub family: &'static str,
    /// Default OAuth token endpoint.
    pub token_url: &'static str,
    /// Supports `auth_type: "github_app"` records.
    pub github_app: bool,
    /// Optional App JWT provider (otherwise `app_jwt` or `private_key`+`app_id` in the record).
    pub app_jwt_provider: Option<JwtProvider>,
}

/// REST conventions of one connector.
#[derive(Clone)]
pub struct RestSpec {
    /// Default base URL.
    pub default_base: Option<String>,
    /// Headers added to every request.
    pub extra_headers: Vec<(String, String)>,
    /// Auth style.
    pub auth: AuthStyle,
    /// Refresh configuration (plain-token connectors: `None`).
    pub refresh: Option<RefreshSpec>,
}

impl RestSpec {
    /// Bearer auth with no extra headers.
    pub fn bearer(default_base: Option<&str>) -> Self {
        Self { default_base: default_base.map(str::to_string), extra_headers: vec![], auth: AuthStyle::Bearer, refresh: None }
    }
    /// Add a fixed header.
    pub fn header(mut self, k: &str, v: &str) -> Self {
        self.extra_headers.push((k.to_string(), v.to_string()));
        self
    }
    /// Use basic auth.
    pub fn basic(mut self) -> Self {
        self.auth = AuthStyle::Basic;
        self
    }
    /// Enable refresh.
    pub fn refreshing(mut self, r: RefreshSpec) -> Self {
        self.refresh = Some(r);
        self
    }
    pub(crate) fn auth_header(&self, secret: &str) -> (String, String) {
        match self.auth {
            AuthStyle::Bearer => ("Authorization".into(), format!("Bearer {secret}")),
            AuthStyle::Basic => ("Authorization".into(), format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(secret.as_bytes()))),
        }
    }
}

/// One API request.
#[derive(Debug, Clone)]
pub struct ApiReq {
    /// Method.
    pub method: Method,
    /// Path under the base URL.
    pub path: String,
    /// Absolute same-origin URL overriding `path` (Link-header pagination).
    pub url: Option<String>,
    /// Query pairs.
    pub query: Vec<(String, String)>,
    /// JSON body.
    pub json: Option<Value>,
    /// Raw body.
    pub content: Option<Vec<u8>>,
    /// Extra headers (replace defaults of the same name).
    pub headers: Vec<(String, String)>,
    /// Write operation.
    pub write: bool,
}

impl ApiReq {
    /// New request.
    pub fn new(method: Method, path: impl Into<String>) -> Self {
        Self { method, path: path.into(), url: None, query: vec![], json: None, content: None, headers: vec![], write: false }
    }
    /// `GET path`.
    pub fn get(path: impl Into<String>) -> Self {
        Self::new(Method::Get, path)
    }
    /// `POST path` (write).
    pub fn post_write(path: impl Into<String>) -> Self {
        Self::new(Method::Post, path).write()
    }
    /// Mark as write.
    pub fn write(mut self) -> Self {
        self.write = true;
        self
    }
    /// Query pairs.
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
    /// Header.
    pub fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.to_string(), v.to_string()));
        self
    }
    /// Absolute URL override.
    pub fn url(mut self, u: Option<String>) -> Self {
        self.url = u;
        self
    }
}

fn merge_headers(spec: &RestSpec, secret: &str, extra: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![("Accept".into(), "application/json".into())];
    let layers = spec.extra_headers.iter().cloned().chain(std::iter::once(spec.auth_header(secret))).chain(extra.iter().cloned());
    for (k, v) in layers {
        out.retain(|(ek, _)| !ek.eq_ignore_ascii_case(&k));
        out.push((k, v));
    }
    out
}

async fn send(call: &mut Call, spec: &RestSpec, req: &ApiReq) -> Result<HttpResult> {
    let target = match &req.url {
        Some(u) => u.clone(),
        None => format!("{}{}", call.base_url(spec.default_base.as_deref())?, req.path),
    };
    let headers = merge_headers(spec, &call.secret, &req.headers);
    let mut r = Req::new(req.method, target);
    r.headers = headers;
    r.query = req.query.clone();
    r.json = req.json.clone();
    r.content = req.content.clone();
    r.write = req.write;
    call.http.request(r).await
}

/// Perform an API call, refreshing the credential first when the connector supports it and
/// retrying a rejected (401) read once after a forced refresh. Writes are never replayed.
pub async fn api(call: &mut Call, spec: &RestSpec, req: ApiReq) -> Result<HttpResult> {
    if spec.refresh.is_some() {
        auth::prepare_auth(call, spec, None).await?;
    }
    match send(call, spec, &req).await {
        Err(e)
            if e.code == ErrorCode::AuthFailed
                && e.status == Some(401)
                && spec.refresh.is_some()
                && !req.write
                && matches!(req.method, Method::Get | Method::Head)
                && !call.auth_retried
                && auth::is_record(&crate::connector::resolve_call_secret(call).await?) =>
        {
            call.auth_retried = true;
            let rejected = call.secret.clone();
            auth::prepare_auth(call, spec, Some(rejected)).await?;
            send(call, spec, &req).await
        }
        other => other,
    }
}

/// Convenience: JSON body of a response, as an object.
pub fn json_object(r: &HttpResult) -> Result<serde_json::Map<String, Value>> {
    match r.json()? {
        Value::Object(m) => Ok(m),
        _ => Err(ConnectorError::upstream("upstream returned an unexpected JSON shape")),
    }
}
