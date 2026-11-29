//! `/api/v1/login`, `/auto_login`, `/refresh`, `/session`, `/logout` (Langflow's `login.py`).

use axum::extract::{FromRequest, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{self, cookies, IssuedTokens, Via};
use crate::error::{ApiError, ApiResult};
use crate::model::User;
use crate::routes::both;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/login", post(login));
    let r = both(r, "/api/v1/auto_login", get(auto_login));
    let r = both(r, "/api/v1/refresh", post(refresh));
    let r = both(r, "/api/v1/session", get(session));
    both(r, "/api/v1/logout", post(logout))
}

#[derive(Deserialize)]
struct LoginForm {
    username: String,
    password: String,
}

/// `{access_token, refresh_token, token_type}` plus the session cookies.
pub(crate) fn token_response(st: &AppState, t: &IssuedTokens) -> Response {
    let mut r = Json(json!({"access_token": t.access, "refresh_token": t.refresh, "token_type": "bearer"})).into_response();
    cookies::set_session(r.headers_mut(), &st.config.auth, &t.access, &t.refresh);
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn bad_credentials() -> Response {
    let mut r = ApiError::unauthorized("Incorrect username or password").into_response();
    r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    r
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// After a successful authentication: stamp the login, make sure the default project exists, open a session.
async fn open_session(st: &AppState, mut user: User) -> ApiResult<Response> {
    user.last_login_at = Some(now());
    st.store.update_user(&user).await?;
    st.store.default_folder(&user.id, crate::DEFAULT_FOLDER_NAME).await?;
    let tokens = auth::start_session(st, &user).await?;
    Ok(token_response(st, &tokens))
}

async fn login(State(st): State<AppState>, req: Request) -> Response {
    let ip_key = auth::client_addr(req.extensions()).map(|a| format!("ip:{}", a.ip()));
    let form = match Form::<LoginForm>::from_request(req, &st).await {
        Ok(Form(f)) => f,
        Err(e) => return ApiError::unprocessable(e.body_text()).into_response(),
    };
    let user_key = format!("user:{}", form.username.trim().to_lowercase());
    if st.limiter.blocked(&user_key) || ip_key.as_deref().is_some_and(|k| st.limiter.blocked(k)) {
        let mut r = ApiError::new(StatusCode::TOO_MANY_REQUESTS, "Too many login attempts. Try again later.").into_response();
        if let Ok(v) = HeaderValue::from_str(&st.config.auth.login_window_secs.to_string()) {
            r.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return r;
    }
    let user = match st.store.get_user_by_username(form.username.trim()).await {
        Ok(u) => u,
        Err(e) => return ApiError::from(e).into_response(),
    };
    let verified = match &user {
        Some(u) => auth::password::verify(&form.password, &u.password).await,
        None => {
            // same work as for an existing account, so timing does not reveal valid usernames
            let _ = auth::password::verify(&form.password, &st.dummy_hash).await;
            false
        }
    };
    let Some(user) = user.filter(|_| verified) else {
        st.limiter.fail(&user_key);
        if let Some(k) = &ip_key {
            st.limiter.fail(k);
        }
        return bad_credentials();
    };
    if !user.is_active {
        return ApiError::unauthorized("Inactive user").into_response();
    }
    st.limiter.clear(&user_key);
    open_session(&st, user).await.unwrap_or_else(IntoResponse::into_response)
}

async fn auto_login(State(st): State<AppState>) -> ApiResult<Response> {
    if !st.config.auto_login() {
        return Err(ApiError::with_detail(StatusCode::FORBIDDEN, json!({"message": "Auto login is disabled.", "auto_login": false})));
    }
    let su = st.superuser().await?.ok_or_else(|| ApiError::internal("no active superuser"))?;
    open_session(&st, su).await
}

async fn refresh(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = cookies::read(&headers, cookies::REFRESH_COOKIE) else {
        return ApiError::unauthorized("Invalid refresh token").into_response();
    };
    match auth::rotate_session(&st, &token).await {
        Ok((_, tokens)) => token_response(&st, &tokens),
        Err(e) => {
            let mut r = e.into_response();
            cookies::clear_session(r.headers_mut(), &st.config.auth);
            r
        }
    }
}

async fn session(State(st): State<AppState>, headers: HeaderMap) -> Json<Value> {
    let user = match auth::resolve(&st, &headers, None).await {
        Ok(Some(p)) if p.via != Via::AutoLogin => st.store.get_user(&p.user_id).await.ok().flatten(),
        _ => None,
    };
    Json(json!({"authenticated": user.is_some(), "user": user.map(|u| u.read()), "store_api_key": null}))
}

async fn logout(State(st): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    if let Some(token) = cookies::read(&headers, cookies::REFRESH_COOKIE) {
        auth::end_session(&st, &token).await?;
    }
    let mut r = Json(json!({"message": "Logout successful"})).into_response();
    cookies::clear_session(r.headers_mut(), &st.config.auth);
    Ok(r)
}
