//! `/api/v1/users` (Langflow's `users.py`) and the per-user `/api/v1/api_key` routes.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::{self, generate_key, hash_key, require_superuser, Principal, Via};
use crate::error::{ApiError, ApiResult};
use crate::extract::ApiJson;
use crate::model::{ApiKeyRecord, User};
use crate::routes::both;
use crate::state::{new_user, AppState};
use crate::store::StoreError;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new();
    let r = both(r, "/api/v1/users", get(list_users).post(create_user));
    let r = both(r, "/api/v1/users/whoami", get(whoami));
    let r = both(r, "/api/v1/users/{id}", get(get_user).patch(patch_user).delete(delete_user));
    let r = both(r, "/api/v1/users/{id}/reset-password", patch(reset_password));
    let r = both(r, "/api/v1/api_key", get(list_keys).post(create_key));
    both(r, "/api/v1/api_key/{id}", delete(delete_key))
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn unavailable(e: StoreError) -> ApiError {
    match e {
        StoreError::Conflict(_) => ApiError::bad_request("This username is unavailable."),
        other => other.into(),
    }
}

fn valid_username(name: &str) -> ApiResult<String> {
    let n = name.trim();
    if n.is_empty() || n.len() > 255 || n.chars().any(char::is_control) {
        return Err(ApiError::unprocessable("username must be 1 to 255 printable characters"));
    }
    Ok(n.to_owned())
}

#[derive(Deserialize)]
struct NewUserBody {
    username: String,
    password: String,
    #[serde(default)]
    optins: Option<Value>,
    #[serde(default)]
    is_active: Option<bool>,
    #[serde(default)]
    is_superuser: Option<bool>,
}

async fn create_user(State(st): State<AppState>, p: Option<Principal>, ApiJson(b): ApiJson<NewUserBody>) -> ApiResult<(StatusCode, Json<Value>)> {
    let by_superuser = p.as_ref().is_some_and(|p| p.is_superuser);
    if !by_superuser && (st.config.auto_login() || !st.config.auth.enable_signup) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "Public user registration is disabled."));
    }
    let username = valid_username(&b.username)?;
    let hash = auth::password::hash(&b.password, st.config.auth.bcrypt_cost).await?;
    let is_active = if by_superuser { b.is_active.unwrap_or(true) } else { st.config.auth.new_user_is_active };
    let mut u = new_user(&username, hash, is_active, by_superuser && b.is_superuser.unwrap_or(false));
    u.optins = b.optins;
    let u = st.store.create_user(u).await.map_err(unavailable)?;
    st.store.default_folder(&u.id, crate::DEFAULT_FOLDER_NAME).await?;
    Ok((StatusCode::CREATED, Json(u.read())))
}

async fn whoami(State(st): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    let u = st.store.get_user(&p.user_id).await?.ok_or_else(|| ApiError::not_found("User not found"))?;
    Ok(Json(u.read()))
}

#[derive(Deserialize)]
struct ListQuery {
    skip: Option<i64>,
    limit: Option<i64>,
    search: Option<String>,
    username: Option<String>,
}

async fn list_users(State(st): State<AppState>, p: Principal, Query(q): Query<ListQuery>) -> ApiResult<Json<Value>> {
    require_superuser(&p)?;
    let limit = q.limit.unwrap_or(10);
    if !(1..=200).contains(&limit) {
        return Err(ApiError::unprocessable("limit must be between 1 and 200"));
    }
    let search = q.search.or(q.username);
    let (users, total) = st.store.list_users(q.skip.unwrap_or(0).max(0), limit, search.as_deref()).await?;
    Ok(Json(json!({"total_count": total, "users": users.iter().map(User::read).collect::<Vec<_>>(), "deletion_requests": {}})))
}

/// Self or a superuser; anyone else gets 404 (no id probing).
async fn visible_user(st: &AppState, p: &Principal, id: &str) -> ApiResult<User> {
    if p.user_id != id && !p.is_superuser {
        return Err(ApiError::not_found("User not found"));
    }
    st.store.get_user(id).await?.ok_or_else(|| ApiError::not_found("User not found"))
}

async fn get_user(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(visible_user(&st, &p, &id).await?.read()))
}

fn opt_str(v: &Value) -> ApiResult<Option<String>> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(ApiError::unprocessable("expected a string or null")),
    }
}

fn as_bool(v: &Value, field: &str) -> ApiResult<bool> {
    v.as_bool().ok_or_else(|| ApiError::unprocessable(format!("{field} must be a boolean")))
}

async fn patch_user(State(st): State<AppState>, p: Principal, Path(id): Path<String>, ApiJson(body): ApiJson<Map<String, Value>>) -> ApiResult<Json<Value>> {
    let mut u = visible_user(&st, &p, &id).await?;
    let is_self = p.user_id == id;
    let mut revoke = false;
    if !p.is_superuser {
        if body.contains_key("is_active") || body.contains_key("is_superuser") {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "You don't have the permission to update this user"));
        }
        if body.get("password").is_some_and(|v| !v.is_null()) {
            return Err(ApiError::bad_request("You can't change your password here"));
        }
    }
    if let Some(v) = body.get("username").filter(|v| !v.is_null()) {
        let name = valid_username(v.as_str().ok_or_else(|| ApiError::unprocessable("username must be a string"))?)?;
        if name != u.username && st.store.get_user_by_username(&name).await?.is_some() {
            return Err(ApiError::bad_request("This username is unavailable."));
        }
        u.username = name;
    }
    if let Some(v) = body.get("profile_image") {
        u.profile_image = opt_str(v)?;
    }
    if let Some(v) = body.get("optins") {
        u.optins = (!v.is_null()).then(|| v.clone());
    }
    if let Some(v) = body.get("is_active").filter(|v| !v.is_null()) {
        let active = as_bool(v, "is_active")?;
        if is_self && !active {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "You can't deactivate your own user account"));
        }
        revoke |= u.is_active && !active;
        u.is_active = active;
    }
    if let Some(v) = body.get("is_superuser").filter(|v| !v.is_null()) {
        let su = as_bool(v, "is_superuser")?;
        if is_self && !su {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "You can't remove your own superuser rights"));
        }
        revoke |= u.is_superuser && !su;
        u.is_superuser = su;
    }
    if let Some(v) = body.get("password").filter(|v| !v.is_null()) {
        let pw = v.as_str().ok_or_else(|| ApiError::unprocessable("password must be a string"))?;
        u.password = auth::password::hash(pw, st.config.auth.bcrypt_cost).await?;
        revoke = true;
    }
    if revoke {
        // deactivation, demotion and a new password invalidate every outstanding token of the user
        u.session_version = auth::random_token(12);
        st.store.revoke_user_sessions(&u.id).await?;
    }
    u.updated_at = now();
    let u = st.store.update_user(&u).await.map_err(unavailable)?;
    Ok(Json(u.read()))
}

#[derive(Deserialize)]
struct ResetBody {
    current_password: String,
    password: String,
}

async fn reset_password(State(st): State<AppState>, p: Principal, Path(id): Path<String>, ApiJson(b): ApiJson<ResetBody>) -> ApiResult<Response> {
    if p.via != Via::Jwt {
        let mut r = ApiError::new(StatusCode::FORBIDDEN, "Changing a password requires an interactive login").into_response();
        r.headers_mut().insert("X-Langflow-Error-Code", HeaderValue::from_static("interactive_login_required"));
        return Ok(r);
    }
    if p.user_id != id {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "You can only change your own password"));
    }
    let mut u = st.store.get_user(&id).await?.ok_or_else(|| ApiError::not_found("User not found"))?;
    if !auth::password::verify(&b.current_password, &u.password).await {
        return Err(ApiError::bad_request("Current password is incorrect"));
    }
    if auth::password::verify(&b.password, &u.password).await {
        return Err(ApiError::bad_request("You can't use your current password"));
    }
    u.password = auth::password::hash(&b.password, st.config.auth.bcrypt_cost).await?;
    u.session_version = auth::random_token(12);
    u.updated_at = now();
    let u = st.store.update_user(&u).await?;
    st.store.revoke_user_sessions(&u.id).await?;
    // every other session is gone; the caller continues with a fresh one
    let tokens = auth::start_session(&st, &u).await?;
    let mut r = Json(u.read()).into_response();
    auth::cookies::set_session(r.headers_mut(), &st.config.auth, &tokens.access, &tokens.refresh);
    Ok(r)
}

async fn delete_user(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<(StatusCode, Json<Value>)> {
    require_superuser(&p)?;
    if p.user_id == id {
        return Err(ApiError::bad_request("You can't delete your own user account"));
    }
    if st.store.get_user(&id).await?.is_none() {
        return Err(ApiError::not_found("User not found"));
    }
    let files = st.store.list_files(&id).await?;
    let (flows, _) = st.store.list_flows(&crate::model::FlowQuery { user_id: Some(id.clone()), ..Default::default() }).await?;
    for j in st.jobs.pending(&id) {
        j.cancel.cancel();
    }
    st.flush_telemetry().await;
    st.store.delete_user(&id).await?;
    st.forget_user(&id);
    for f in files {
        let _ = tokio::fs::remove_file(st.config.files_dir.join(&f.path)).await;
    }
    for f in flows {
        let _ = tokio::fs::remove_dir_all(st.config.files_dir.join(&f.id)).await;
    }
    Ok((StatusCode::ACCEPTED, Json(json!({"detail": "User deletion started", "request_id": uuid::Uuid::new_v4().to_string()}))))
}

// ---- API keys ----------------------------------------------------------------------------------

fn key_json(k: &ApiKeyRecord) -> Value {
    json!({"id": k.id, "name": k.name, "last_used_at": k.last_used_at, "total_uses": k.total_uses, "is_active": k.is_active, "api_key": k.api_key, "created_at": k.created_at, "expires_at": k.expires_at})
}

async fn list_keys(State(st): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    let keys = st.store.list_api_keys(&p.user_id).await?;
    Ok(Json(json!({"total_count": keys.len(), "user_id": p.user_id, "api_keys": keys.iter().map(key_json).collect::<Vec<_>>()})))
}

#[derive(Deserialize)]
struct CreateKey {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    expires_at: Option<String>,
}

async fn create_key(State(st): State<AppState>, p: Principal, ApiJson(b): ApiJson<CreateKey>) -> ApiResult<(StatusCode, Json<Value>)> {
    let expires_at = match b.expires_at.filter(|s| !s.is_empty()) {
        Some(s) => Some(
            chrono::DateTime::parse_from_rfc3339(&s).map_err(|_| ApiError::unprocessable("expires_at must be an RFC 3339 timestamp"))?.with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        ),
        None => None,
    };
    let (key, masked) = generate_key();
    let rec = ApiKeyRecord {
        id: uuid::Uuid::new_v4().to_string(),
        name: b.name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "Untitled".into()),
        key_hash: hash_key(&key),
        api_key: masked,
        created_at: now(),
        last_used_at: None,
        total_uses: 0,
        is_active: true,
        user_id: p.user_id.clone(),
        expires_at,
    };
    let rec = st.store.create_api_key(rec).await?;
    let mut out = key_json(&rec);
    out["api_key"] = Value::String(key); // shown once, only the hash is stored
    out["user_id"] = Value::String(p.user_id);
    Ok((StatusCode::CREATED, Json(out)))
}

async fn delete_key(State(st): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    if st.store.delete_api_key(&p.user_id, &id).await? {
        Ok(Json(json!({"detail": "API Key deleted"})))
    } else {
        Err(ApiError::not_found("API Key not found"))
    }
}
