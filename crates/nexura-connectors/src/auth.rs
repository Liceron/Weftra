//! Refreshable credentials: a plain token, or a JSON "auth record" (OAuth2 refresh-token grant,
//! or a GitHub App installation) with single-flight refresh per (resolver, workspace,
//! credential, family) and persistence through [`CredentialResolver::update_secret`].
//!
//! OAuth record: `{auth_type?: "oauth2", access_token, expires_at, refresh_token, client_id,
//! client_secret, token_url?, refresh_expires_at?}`. The access token is reused while
//! `expires_at > now + 30`. GitHub App record: `{auth_type: "github_app", installation_id,
//! app_jwt | (private_key + app_id)}`; the installation token comes from
//! `POST {base}/app/installations/{id}/access_tokens` with an RS256 App JWT.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use nexura_core::http::Method;
use parking_lot::Mutex;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::signature::{SignatureEncoding, Signer};
use rsa::RsaPrivateKey;
use serde_json::{json, Map, Value};
use sha2::Sha256;
use url::Url;

use crate::connector::{resolve_call_secret, Call};
use crate::error::{ConnectorError, ErrorCode, Result};
use crate::http::{encode_query, safe_id, ConnectorHttp, Req};
use crate::redact::{secret_variants, SECRET_FIELDS};
use crate::rest::{RefreshSpec, RestSpec};

/// Whether a stored secret is a JSON auth record.
pub fn is_record(secret: &str) -> bool {
    secret.trim_start().starts_with('{')
}

fn bundle(secret: &str) -> Result<Option<Map<String, Value>>> {
    if !is_record(secret) {
        return Ok(None);
    }
    match serde_json::from_str::<Value>(secret) {
        Ok(Value::Object(m)) => Ok(Some(m)),
        Ok(_) => Err(ConnectorError::invalid_config("credential auth record must be a JSON object")),
        Err(_) => Err(ConnectorError::invalid_config("credential JSON is invalid; store a token or an auth record")),
    }
}

fn remember(http: &mut ConnectorHttp, data: &Map<String, Value>) {
    for k in SECRET_FIELDS {
        if let Some(Value::String(v)) = data.get(*k) {
            if !v.is_empty() {
                http.secrets.extend(secret_variants(v, false));
            }
        }
    }
}

fn expiry(v: Option<&Value>) -> Result<f64> {
    match v.and_then(Value::as_f64) {
        Some(e) if e.is_finite() && e >= 0.0 => Ok(e),
        _ => Err(ConnectorError::invalid_config("auth record expires_at must be a finite Unix timestamp")),
    }
}

fn token_valid(data: &Map<String, Value>, rejected: Option<&str>, now: f64) -> Result<bool> {
    let Some(tok) = data.get("access_token").and_then(Value::as_str).filter(|t| !t.is_empty()) else { return Ok(false) };
    if Some(tok) == rejected {
        return Ok(false);
    }
    Ok(expiry(Some(data.get("expires_at").unwrap_or(&json!(0))))? > now + 30.0)
}

type Flights = Mutex<HashMap<(usize, String, String, String), Arc<tokio::sync::Mutex<()>>>>;

fn flights() -> &'static Flights {
    static F: OnceLock<Flights> = OnceLock::new();
    F.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Make `call.secret` a usable bearer token: re-resolve the credential (so revocation is seen),
/// and when it is an expiring auth record refresh it (single-flight) and persist the result.
pub async fn prepare_auth(call: &mut Call, spec: &RestSpec, rejected: Option<String>) -> Result<()> {
    let raw = resolve_call_secret(call).await?;
    call.secret = raw.clone();
    call.http.secrets.extend(secret_variants(&raw, true));
    let Some(mut data) = bundle(&raw)? else { return Ok(()) };
    remember(&mut call.http, &data);
    if !token_valid(&data, rejected.as_deref(), call.http.now())? {
        let Some(refresh) = &spec.refresh else { return Ok(()) };
        if call.http.remaining_budget() <= 0.0 {
            return Err(ConnectorError::transport("operation timeout exhausted before refresh; retry this read later"));
        }
        let new_raw = refresh_single_flight(call, spec, refresh, rejected.as_deref()).await?;
        match bundle(&new_raw)? {
            Some(d) => data = d,
            None => {
                call.secret = new_raw;
                return Ok(());
            }
        }
        remember(&mut call.http, &data);
    }
    match data.get("access_token").and_then(Value::as_str).filter(|t| !t.is_empty()) {
        Some(t) => {
            call.secret = t.to_string();
            Ok(())
        }
        None => Err(ConnectorError::invalid_config("auth record access_token must be a nonempty string")),
    }
}

async fn refresh_single_flight(call: &mut Call, spec: &RestSpec, refresh: &RefreshSpec, rejected: Option<&str>) -> Result<String> {
    let owner = Arc::as_ptr(&call.env.credentials) as *const () as usize;
    let key = (
        owner,
        call.ctx.workspace_id.clone().unwrap_or_default(),
        call.cfg.credential_ref.clone().unwrap_or_default(),
        refresh.family.to_string(),
    );
    let lock = flights().lock().entry(key).or_default().clone();
    // The lock serialises exchanges; waiters re-resolve after acquiring it and find the token
    // another invocation already rotated, so exactly one exchange happens.
    let wait = Duration::from_secs_f64(call.http.remaining_budget().max(0.01));
    let _guard = match tokio::time::timeout(wait, lock.lock()).await {
        Ok(g) => g,
        Err(_) => return Err(ConnectorError::transport("refresh owner busy; retry this read later")),
    };
    exchange(call, spec, refresh, rejected).await
}

/// Build an RS256 GitHub App JWT (`iat = now - 60`, `exp = now + 540`, `iss = app_id`).
pub fn build_github_app_jwt(private_key_pem: &str, app_id: &str, now_unix: i64) -> Result<String> {
    let key = RsaPrivateKey::from_pkcs8_pem(private_key_pem)
        .or_else(|_| RsaPrivateKey::from_pkcs1_pem(private_key_pem))
        .map_err(|_| ConnectorError::invalid_config("GitHub App private_key is not a valid RSA PEM key"))?;
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"iat": now_unix - 60, "exp": now_unix + 540, "iss": app_id})).expect("json"));
    let signing_input = format!("{header}.{claims}");
    let sig = SigningKey::<Sha256>::new(key).sign(signing_input.as_bytes());
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig.to_bytes())))
}

async fn app_jwt(call: &Call, refresh: &RefreshSpec, data: &Map<String, Value>) -> Result<String> {
    if let Some(p) = refresh.app_jwt_provider.clone() {
        let jwt = tokio::task::spawn_blocking(move || p()).await.ok().flatten();
        return jwt.filter(|j| !j.is_empty()).ok_or_else(|| ConnectorError::invalid_config("GitHub App auth needs app_jwt or app_jwt_provider"));
    }
    if let Some(j) = data.get("app_jwt").and_then(Value::as_str).filter(|j| !j.is_empty()) {
        return Ok(j.to_string());
    }
    if let (Some(pem), Some(app_id)) = (
        data.get("private_key").and_then(Value::as_str).filter(|k| !k.is_empty()),
        data.get("app_id").map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())),
    ) {
        let (pem, now) = (pem.to_string(), call.http.now() as i64);
        return tokio::task::spawn_blocking(move || build_github_app_jwt(&pem, &app_id, now))
            .await
            .map_err(|_| ConnectorError::invalid_config("GitHub App JWT signing failed"))?;
    }
    Err(ConnectorError::invalid_config("GitHub App auth needs app_jwt or app_jwt_provider"))
}

async fn exchange(call: &mut Call, spec: &RestSpec, refresh: &RefreshSpec, rejected: Option<&str>) -> Result<String> {
    let raw = resolve_call_secret(call).await?;
    let Some(data) = bundle(&raw)? else { return Ok(raw) };
    remember(&mut call.http, &data);
    if token_valid(&data, rejected, call.http.now())? {
        return Ok(raw);
    }
    if !call.env.credentials.supports_update() {
        // Fail before consuming a rotating refresh token.
        return Err(ConnectorError::invalid_config(
            "refresh needs a writable credential resolver (update_secret); a read-only resolver can use static tokens",
        ));
    }
    let auth_type = data.get("auth_type").and_then(Value::as_str).unwrap_or("oauth2").to_string();
    let mut headers: Vec<(String, String)> = vec![("Accept".into(), "application/json".into())];
    let (endpoint, body): (String, Vec<u8>);
    if auth_type == "github_app" && refresh.github_app {
        let installation = safe_id(&data.get("installation_id").map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).unwrap_or_default(), "installation id")?;
        let jwt = app_jwt(call, refresh, &data).await?;
        call.http.secrets.extend(secret_variants(&jwt, false));
        endpoint = format!("{}/app/installations/{installation}/access_tokens", call.base_url(spec.default_base.as_deref())?);
        for (k, v) in spec.extra_headers.iter().cloned() {
            headers.retain(|(ek, _)| !ek.eq_ignore_ascii_case(&k));
            headers.push((k, v));
        }
        headers.push(("Authorization".into(), format!("Bearer {jwt}")));
        headers.push(("Content-Type".into(), "application/json".into()));
        body = b"{}".to_vec();
    } else if auth_type == "oauth2" {
        if let Some(re) = data.get("refresh_expires_at") {
            if expiry(Some(re))? <= call.http.now() {
                return Err(ConnectorError::auth_failed("refresh token expired; re-authorize this credential"));
            }
        }
        let mut pairs: Vec<(String, String)> = vec![("grant_type".into(), "refresh_token".into())];
        for k in ["refresh_token", "client_id", "client_secret"] {
            match data.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()) {
                Some(v) => pairs.push((k.into(), v.into())),
                None => return Err(ConnectorError::invalid_config("OAuth auth record needs refresh_token, client_id and client_secret")),
            }
        }
        endpoint = match data.get("token_url") {
            None => refresh.token_url.to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(ConnectorError::invalid_config("auth record token_url must be an HTTPS URL")),
        };
        headers.push(("Content-Type".into(), "application/x-www-form-urlencoded".into()));
        body = encode_query(&pairs).into_bytes();
    } else {
        return Err(ConnectorError::invalid_config("auth_type must be oauth2 (or github_app for GitHub)"));
    }

    if call.http.remaining_budget() <= 0.0 {
        return Err(ConnectorError::transport("operation timeout exhausted before token exchange; no API operation was sent"));
    }
    let token_default_host = Url::parse(refresh.token_url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase));
    let (transport, resolver) = (call.http.transport.clone(), call.http.resolver.clone());
    let mut token_http = ConnectorHttp::new(
        transport,
        resolver,
        call.http.allowed_hosts.clone(),
        call.http.timeout.min(Duration::from_secs_f64(call.http.remaining_budget())),
        call.http.max_bytes,
        0,
        call.http.secrets.clone(),
        call.http.sleeper.clone(),
        call.http.clock.clone(),
    );
    token_http.base_origin = Some(endpoint.clone());
    token_http.default_host = token_default_host;
    if auth_type != "github_app" {
        token_http.check_base_url(&endpoint)?;
    }
    let parsed = Url::parse(&endpoint).map_err(|_| ConnectorError::invalid_config("token endpoint is not a valid URL"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(ConnectorError::invalid_config("token endpoint must not contain userinfo, query or fragment"));
    }

    let mut req = Req::new(Method::Post, endpoint).content(body).write();
    req.headers = headers;
    let outcome = do_exchange(call, &mut token_http, req, &data, &auth_type, &raw).await;
    call.http.attempts_made += token_http.attempts_made;
    outcome.map_err(|e| match e.code {
        ErrorCode::RateLimited => {
            ConnectorError::rate_limited("token endpoint rate limited; wait for its Retry-After/reset before refreshing; no API operation was sent and the exchange was not retried", e.retry_after)
        }
        ErrorCode::Timeout | ErrorCode::UpstreamUnavailable | ErrorCode::IndeterminateEffect => ConnectorError::transport(
            "token endpoint temporarily unavailable; no API operation was sent; retry later. The exchange may have rotated the refresh token; re-authorize if it is no longer valid",
        ),
        _ => ConnectorError::auth_failed(
            "token refresh/installation exchange failed; check client credentials, refresh token or App JWT expiry, installation permissions and credential storage; re-authorize if revoked (no API operation was sent)",
        ),
    })
}

async fn do_exchange(call: &mut Call, token_http: &mut ConnectorHttp, req: Req, data: &Map<String, Value>, auth_type: &str, raw: &str) -> Result<String> {
    let resp = token_http.request(req).await?;
    let payload = match resp.json()? {
        Value::Object(m) => m,
        _ => return Err(ConnectorError::auth_failed("token exchange rejected")),
    };
    let truthy = |k: &str| payload.get(k).is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)) && v != &json!("") && v != &json!(0));
    if payload.get("ok") == Some(&Value::Bool(false)) || truthy("error") {
        return Err(ConnectorError::auth_failed("token exchange rejected"));
    }
    let app = auth_type == "github_app";
    let token = payload
        .get(if app { "token" } else { "access_token" })
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| ConnectorError::auth_failed("token exchange returned no access token"))?
        .to_string();
    remember(&mut call.http, &payload);
    let now = call.http.now();
    let expires = if app {
        let s = payload.get("expires_at").and_then(Value::as_str).ok_or_else(|| ConnectorError::auth_failed("token exchange returned no expiry"))?;
        chrono::DateTime::parse_from_rfc3339(s).map_err(|_| ConnectorError::auth_failed("bad expiry"))?.timestamp() as f64
    } else {
        now + expiry(payload.get("expires_in"))?
    };
    if !expires.is_finite() || expires <= now + 30.0 {
        return Err(ConnectorError::auth_failed("token exchange returned an unusable expiry"));
    }
    let mut updated = data.clone();
    updated.insert("access_token".into(), json!(token));
    updated.insert("expires_at".into(), json!(expires));
    if app {
        updated.remove("app_jwt");
    }
    if let Some(rt) = payload.get("refresh_token") {
        match rt.as_str().filter(|s| !s.is_empty()) {
            Some(s) => {
                updated.insert("refresh_token".into(), json!(s));
            }
            None => return Err(ConnectorError::auth_failed("token exchange returned an invalid refresh token")),
        }
    }
    if let Some(v) = payload.get("refresh_token_expires_in") {
        updated.insert("refresh_expires_at".into(), json!(now + expiry(Some(v))?));
    }
    let result = Value::Object(updated).to_string();
    let r = call.cfg.credential_ref.clone().unwrap_or_default();
    // Do not replace a credential an operator changed while the exchange was in flight.
    if call.env.credentials.resolve(&r, &call.credential_type).await.as_deref() != Some(raw) {
        return Err(ConnectorError::auth_failed("credential changed during refresh; re-resolve it"));
    }
    call.env
        .credentials
        .update_secret(&r, &call.credential_type, &result)
        .await
        .map_err(|_| ConnectorError::auth_failed("refreshed token could not be persisted"))?;
    Ok(result)
}
