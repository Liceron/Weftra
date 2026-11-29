//! Authentication: users with bcrypt passwords, HS256 access tokens, rotating refresh sessions in
//! HttpOnly cookies, per-user API keys and the `AUTO_LOGIN` single-user mode.
//!
//! [`principal_layer`] runs on every `/api/*` request. It resolves the caller from (in order)
//! `Authorization: Bearer <jwt>`, the `access_token_lf` cookie, the `x-api-key` header or `?x-api-key=`
//! query, and stores a [`Principal`] in the request extensions. Without credentials the caller is the
//! superuser when auto-login is on; otherwise protected routes answer 401 (403 on the execution routes,
//! as Langflow does). Handlers take [`Principal`] (required) or `Option<Principal>` (public routes).

pub mod cookies;
pub mod jwt;
pub mod password;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, FromRequestParts, OptionalFromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use dashmap::DashMap;
use rand::RngCore;
use sha2::{Digest, Sha256};

use crate::error::{ApiError, ApiResult};
use crate::model::{RefreshSession, User};
use crate::state::AppState;

use self::jwt::TokenType;

/// Hex SHA-256 of an API key.
pub fn hash_key(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// A fresh `sk-...` key and its masked form `sk-...XXXX`.
pub fn generate_key() -> (String, String) {
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    let key = format!("sk-{}", URL_SAFE_NO_PAD.encode(b));
    let masked = format!("sk-...{}", &key[key.len() - 4..]);
    (key, masked)
}

/// The presented key: header first, then the query string.
pub fn presented_key(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        if !v.is_empty() {
            return Some(v.to_owned());
        }
    }
    query?.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == "x-api-key" && !v.is_empty()).then(|| v.to_owned())
    })
}

/// Equality whose running time does not depend on where the inputs differ.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A random URL-safe token (session ids, token ids, generated passwords).
pub fn random_token(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

/// How the caller authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// Access token (header or cookie).
    Jwt,
    /// API key (database or `API_KEY_SOURCE=env`).
    ApiKey,
    /// No credentials, auto-login mode: the superuser.
    AutoLogin,
}

/// The authenticated caller.
#[derive(Debug, Clone)]
pub struct Principal {
    /// User id (owner of everything this request reads or writes).
    pub user_id: String,
    /// Username.
    pub username: String,
    /// Administrator.
    pub is_superuser: bool,
    /// Credential kind.
    pub via: Via,
}

impl Principal {
    fn of(u: &User, via: Via) -> Self {
        Self { user_id: u.id.clone(), username: u.username.clone(), is_superuser: u.is_superuser, via }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteClass {
    /// login / auto_login / refresh / session / logout: credentials optional, never the auto-login fallback.
    Session,
    /// Public routes: credentials optional (invalid ones are ignored).
    Public,
    /// Run-style routes: missing credentials -> 403 like Langflow's API-key routes.
    Exec,
    /// Everything else: a principal is required.
    Protected,
}

fn classify(method: &Method, path: &str) -> RouteClass {
    let p = path.trim_end_matches('/');
    match p {
        "/api/v1/login" | "/api/v1/auto_login" | "/api/v1/refresh" | "/api/v1/session" | "/api/v1/logout" => return RouteClass::Session,
        "/api/v1/version" | "/api/v1/config" | "/api/v2/workflows/public" => return RouteClass::Public,
        "/api/v1/users" if method == Method::POST => return RouteClass::Public,
        _ => {}
    }
    if ["/api/v1/build_public_tmp/", "/api/v1/flows/public_flow/", "/api/v1/triggers/ingress/", "/api/v1/files/profile_pictures", "/api/v1/monitor/messages/shared"].iter().any(|pre| p.starts_with(pre)) {
        return RouteClass::Public;
    }
    // the agent card of a PUBLIC flow is readable anonymously (the handler checks)
    if p.starts_with("/api/v1/a2a/") && p.ends_with("/.well-known/agent-card.json") {
        return RouteClass::Public;
    }
    if p.starts_with("/api/v1/a2a/") && p.ends_with("/jsonrpc") {
        return RouteClass::Exec;
    }
    if ["/api/v1/run/", "/api/v1/webhook/", "/api/v1/webhook-events/", "/api/v2/workflows", "/api/v1/mcp", "/api/v1/responses"].iter().any(|pre| p.starts_with(pre)) {
        return RouteClass::Exec;
    }
    RouteClass::Protected
}

fn unauthenticated(class: RouteClass) -> Response {
    if class == RouteClass::Exec {
        return ApiError::new(StatusCode::FORBIDDEN, "An API key must be passed as query or header").into_response();
    }
    let mut r = ApiError::unauthorized("Not authenticated").into_response();
    r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    r
}

fn invalid_token() -> ApiError {
    ApiError::unauthorized("Could not validate credentials")
}

/// Resolve the user behind an access token.
pub(crate) async fn user_from_access_token(st: &AppState, token: &str) -> ApiResult<User> {
    let claims = jwt::verify(st.crypto.jwt_key(), token, TokenType::Access).ok_or_else(invalid_token)?;
    let user = st.store.get_user(&claims.sub).await?.ok_or_else(invalid_token)?;
    if claims.session_version.as_deref() != Some(user.session_version.as_str()) {
        return Err(invalid_token());
    }
    if !user.is_active {
        return Err(ApiError::unauthorized("Inactive user"));
    }
    Ok(user)
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, tok) = v.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !tok.trim().is_empty()).then(|| tok.trim())
}

/// Credentials of a request: `Ok(None)` when none were presented, `Err` when they are invalid.
pub(crate) async fn resolve(st: &AppState, headers: &HeaderMap, query: Option<&str>) -> ApiResult<Option<Principal>> {
    let token = bearer(headers).map(str::to_owned).or_else(|| cookies::read(headers, cookies::ACCESS_COOKIE));
    if let Some(t) = token {
        let u = user_from_access_token(st, &t).await?;
        return Ok(Some(Principal::of(&u, Via::Jwt)));
    }
    let Some(key) = presented_key(headers, query) else { return Ok(None) };
    let digest = hash_key(&key);
    if let Some(env_key) = &st.config.auth.env_api_key {
        if constant_time_eq(hash_key(env_key).as_bytes(), digest.as_bytes()) {
            let su = st.superuser().await?.ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "Invalid or missing API key"))?;
            return Ok(Some(Principal::of(&su, Via::ApiKey)));
        }
    }
    let rec = st.store.authenticate_api_key(&digest).await?.ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "Invalid or missing API key"))?;
    let owner = st.store.get_user(&rec.user_id).await?.ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "Invalid or missing API key"))?;
    if !owner.is_active {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "User is inactive"));
    }
    Ok(Some(Principal::of(&owner, Via::ApiKey)))
}

/// Middleware: attach the [`Principal`] of every `/api/*` request (see the module docs).
pub async fn principal_layer(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    if !path.starts_with("/api/") {
        return next.run(req).await;
    }
    let class = classify(req.method(), &path);
    let resolved = resolve(&st, req.headers(), req.uri().query()).await;
    let principal = match resolved {
        Ok(p) => p,
        Err(_) if matches!(class, RouteClass::Session | RouteClass::Public) => None,
        Err(e) => {
            let mut r = e.into_response();
            if r.status() == StatusCode::UNAUTHORIZED {
                r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            }
            return r;
        }
    };
    let principal = match principal {
        Some(p) => Some(p),
        None if class != RouteClass::Session && st.config.auto_login() => st.superuser().await.ok().flatten().map(|u| Principal::of(&u, Via::AutoLogin)),
        None => None,
    };
    match principal {
        Some(p) => {
            req.extensions_mut().insert(p);
        }
        None if matches!(class, RouteClass::Exec | RouteClass::Protected) => return unauthenticated(class),
        None => {}
    }
    next.run(req).await
}

impl FromRequestParts<AppState> for Principal {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, _st: &AppState) -> Result<Self, Self::Rejection> {
        parts.extensions.get::<Principal>().cloned().ok_or_else(|| unauthenticated(RouteClass::Protected))
    }
}

impl OptionalFromRequestParts<AppState> for Principal {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut Parts, _st: &AppState) -> Result<Option<Self>, Self::Rejection> {
        Ok(parts.extensions.get::<Principal>().cloned())
    }
}

fn legacy_key_check(p: &Principal, required: bool) -> Result<(), ApiError> {
    if required && p.via != Via::ApiKey {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "An API key must be passed as query or header"));
    }
    Ok(())
}

/// Principal of a run-style endpoint. In legacy single-user mode with `--require-api-key` the caller
/// must have used an API key.
pub struct ExecAuth(pub Principal);

impl FromRequestParts<AppState> for ExecAuth {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let p = parts.extensions.get::<Principal>().cloned().ok_or_else(|| unauthenticated(RouteClass::Exec))?;
        legacy_key_check(&p, st.config.auto_login() && st.config.auth_enabled).map_err(IntoResponse::into_response)?;
        Ok(ExecAuth(p))
    }
}

/// Principal of the webhook endpoint (legacy `webhook_auth` applies in auto-login mode).
pub struct WebhookAuth(pub Principal);

impl FromRequestParts<AppState> for WebhookAuth {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let p = parts.extensions.get::<Principal>().cloned().ok_or_else(|| unauthenticated(RouteClass::Exec))?;
        legacy_key_check(&p, st.config.auto_login() && st.config.webhook_auth_enabled()).map_err(IntoResponse::into_response)?;
        Ok(WebhookAuth(p))
    }
}

/// Require a superuser.
pub fn require_superuser(p: &Principal) -> ApiResult<()> {
    if p.is_superuser {
        Ok(())
    } else {
        Err(ApiError::new(StatusCode::FORBIDDEN, "The user doesn't have enough privileges"))
    }
}

// ---- sessions ------------------------------------------------------------------------------------

/// Tokens of a session.
pub struct IssuedTokens {
    /// Access token.
    pub access: String,
    /// Refresh token.
    pub refresh: String,
}

/// `sha256(sid || user_id)` hex: the refresh-session key.
pub fn session_digest(sid: &str, user_id: &str) -> String {
    hex::encode(Sha256::digest(format!("{sid}{user_id}").as_bytes()))
}

fn expiry(ttl: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(ttl)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Open a new refresh session for `user` and sign its first token pair.
pub async fn start_session(st: &AppState, user: &User) -> ApiResult<IssuedTokens> {
    let cfg = &st.config.auth;
    let sid = random_token(16);
    let jti = random_token(16);
    st.store
        .create_refresh_session(RefreshSession { session_digest: session_digest(&sid, &user.id), user_id: user.id.clone(), jti_digest: hash_key(&jti), expires_at: expiry(cfg.refresh_token_ttl), revoked: false })
        .await?;
    let key = st.crypto.jwt_key();
    Ok(IssuedTokens {
        access: jwt::issue(key, TokenType::Access, &user.id, &user.session_version, cfg.access_token_ttl, None, None),
        refresh: jwt::issue(key, TokenType::Refresh, &user.id, &user.session_version, cfg.refresh_token_ttl, Some(&jti), Some(&sid)),
    })
}

/// Validate a refresh token and rotate it (same session id, new token id). Presenting an already rotated
/// token revokes the whole session (token theft detection).
pub async fn rotate_session(st: &AppState, refresh_token: &str) -> ApiResult<(User, IssuedTokens)> {
    let bad = || ApiError::unauthorized("Invalid refresh token");
    let cfg = &st.config.auth;
    let key = st.crypto.jwt_key();
    let claims = jwt::verify(key, refresh_token, TokenType::Refresh).ok_or_else(bad)?;
    let (Some(sid), Some(jti)) = (claims.sid.as_deref(), claims.jti.as_deref()) else { return Err(bad()) };
    let user = st.store.get_user(&claims.sub).await?.ok_or_else(bad)?;
    if !user.is_active || claims.session_version.as_deref() != Some(user.session_version.as_str()) {
        return Err(bad());
    }
    let digest = session_digest(sid, &user.id);
    let new_jti = random_token(16);
    if !st.store.rotate_refresh_session(&digest, &hash_key(jti), &hash_key(&new_jti), &expiry(cfg.refresh_token_ttl)).await? {
        if st.store.get_refresh_session(&digest).await?.is_some_and(|s| !s.revoked) {
            tracing::warn!("refresh token reuse detected for user {}; session revoked", user.id);
            st.store.revoke_refresh_session(&digest).await?;
        }
        return Err(bad());
    }
    let tokens = IssuedTokens {
        access: jwt::issue(key, TokenType::Access, &user.id, &user.session_version, cfg.access_token_ttl, None, None),
        refresh: jwt::issue(key, TokenType::Refresh, &user.id, &user.session_version, cfg.refresh_token_ttl, Some(&new_jti), Some(sid)),
    };
    Ok((user, tokens))
}

/// Revoke the session a refresh token belongs to (signature checked, expiry ignored).
pub async fn end_session(st: &AppState, refresh_token: &str) -> ApiResult<()> {
    let mut v = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
    v.validate_exp = false;
    v.set_required_spec_claims(&["sub"]);
    let Ok(data) = jsonwebtoken::decode::<jwt::Claims>(refresh_token, &jsonwebtoken::DecodingKey::from_secret(st.crypto.jwt_key()), &v) else { return Ok(()) };
    if let (Some(sid), "refresh") = (data.claims.sid.as_deref(), data.claims.typ.as_str()) {
        st.store.revoke_refresh_session(&session_digest(sid, &data.claims.sub)).await?;
    }
    Ok(())
}

// ---- login rate limit ----------------------------------------------------------------------------

/// Counts failed logins per key (`user:<name>`, `ip:<addr>`) in a fixed window.
pub struct LoginLimiter {
    max: u32,
    window: Duration,
    hits: DashMap<String, (u32, Instant)>,
}

impl LoginLimiter {
    /// `max` failures per `window`.
    pub fn new(max: u32, window: Duration) -> Self {
        Self { max: max.max(1), window, hits: DashMap::new() }
    }
    /// True when the key used up its failures in the current window.
    pub fn blocked(&self, key: &str) -> bool {
        self.hits.get(key).is_some_and(|e| e.1.elapsed() < self.window && e.0 >= self.max)
    }
    /// Record a failure.
    pub fn fail(&self, key: &str) {
        if self.hits.len() > 10_000 {
            let window = self.window;
            self.hits.retain(|_, v| v.1.elapsed() < window);
        }
        let mut e = self.hits.entry(key.to_owned()).or_insert((0, Instant::now()));
        if e.1.elapsed() >= self.window {
            *e = (0, Instant::now());
        }
        e.0 += 1;
    }
    /// Forget a key (successful login).
    pub fn clear(&self, key: &str) {
        self.hits.remove(key);
    }
}

/// Client address when the server was started with connect info.
pub fn client_addr(parts_ext: &axum::http::Extensions) -> Option<SocketAddr> {
    parts_ext.get::<ConnectInfo<SocketAddr>>().map(|c| c.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_hashed_masked_and_found_in_header_or_query() {
        let (k, m) = generate_key();
        assert!(k.starts_with("sk-") && k.len() > 40);
        assert!(m.starts_with("sk-...") && m.len() == 10 && k.ends_with(&m[6..]));
        assert_eq!(hash_key("a").len(), 64);
        assert_ne!(hash_key("a"), hash_key("b"));
        let mut h = HeaderMap::new();
        assert_eq!(presented_key(&h, Some("a=1&x-api-key=sk-q")).as_deref(), Some("sk-q"));
        assert_eq!(presented_key(&h, Some("x-api-key=")), None);
        h.insert("x-api-key", "sk-h".parse().unwrap());
        assert_eq!(presented_key(&h, Some("x-api-key=sk-q")).as_deref(), Some("sk-h"));
    }

    #[test]
    fn routes_are_classified() {
        assert_eq!(classify(&Method::POST, "/api/v1/login"), RouteClass::Session);
        assert_eq!(classify(&Method::GET, "/api/v1/session/"), RouteClass::Session);
        assert_eq!(classify(&Method::POST, "/api/v1/users/"), RouteClass::Public);
        assert_eq!(classify(&Method::GET, "/api/v1/users/"), RouteClass::Protected);
        assert_eq!(classify(&Method::GET, "/api/v1/config"), RouteClass::Public);
        assert_eq!(classify(&Method::POST, "/api/v1/run/x"), RouteClass::Exec);
        assert_eq!(classify(&Method::POST, "/api/v2/workflows"), RouteClass::Exec);
        assert_eq!(classify(&Method::POST, "/api/v2/workflows/public"), RouteClass::Public);
        assert_eq!(classify(&Method::GET, "/api/v1/flows/"), RouteClass::Protected);
        assert_eq!(classify(&Method::GET, "/api/v1/flows/public_flow/x"), RouteClass::Public);
    }

    #[test]
    fn limiter_blocks_after_max_failures_and_clears() {
        let l = LoginLimiter::new(2, Duration::from_secs(60));
        assert!(!l.blocked("k"));
        l.fail("k");
        assert!(!l.blocked("k"));
        l.fail("k");
        assert!(l.blocked("k"));
        l.clear("k");
        assert!(!l.blocked("k"));
        let short = LoginLimiter::new(1, Duration::from_millis(0));
        short.fail("k");
        assert!(!short.blocked("k"), "the window elapsed");
        assert!(constant_time_eq(b"abc", b"abc") && !constant_time_eq(b"abc", b"abd") && !constant_time_eq(b"a", b"ab"));
        assert_eq!(session_digest("s", "u"), hex::encode(Sha256::digest(b"su")));
    }
}
