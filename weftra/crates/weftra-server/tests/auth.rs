//! Users, login, sessions, API keys and per-user isolation, driven through the real router.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::*;
use weftra_server::{AppState, ServerConfig, SqliteStore};
use serde_json::{json, Value};

const ADMIN: &str = "admin";
const ADMIN_PW: &str = "admin-password-1";

/// Auto-login off, bootstrap superuser `admin`.
async fn secure_app() -> App {
    secure_app_with(|_| {}).await
}

async fn secure_app_with(f: impl FnOnce(&mut ServerConfig)) -> App {
    app_with(|c| {
        c.auth.auto_login = Some(false);
        c.auth.superuser = ADMIN.into();
        c.auth.superuser_password = Some(ADMIN_PW.into());
        f(c);
    })
    .await
}

fn form(user: &str, pw: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/api/v1/login")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("username={user}&password={pw}")))
        .unwrap()
}

/// `name=value; ...` of the non-empty cookies a response sets (what a browser would send back).
fn cookie_jar(r: &Resp) -> String {
    r.headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|c| c.split(';').next())
        .filter(|kv| !kv.ends_with('='))
        .collect::<Vec<_>>()
        .join("; ")
}

fn set_cookies(r: &Resp) -> Vec<String> {
    r.headers.get_all("set-cookie").iter().map(|v| v.to_str().unwrap().to_owned()).collect()
}

struct Session {
    access: String,
    cookies: String,
}

impl Session {
    fn bearer(&self) -> String {
        format!("Bearer {}", self.access)
    }
}

async fn login(a: &App, user: &str, pw: &str) -> Session {
    let r = a.send(form(user, pw)).await;
    assert_eq!(r.status, StatusCode::OK, "login {user}: {}", r.text());
    Session { access: r.json()["access_token"].as_str().unwrap().to_owned(), cookies: cookie_jar(&r) }
}

impl App {
    async fn as_user(&self, s: &Session, method: Method, uri: &str, body: Option<Value>) -> Resp {
        let bearer = s.bearer();
        self.call_with(method, uri, body, &[("authorization", &bearer)]).await
    }
}

/// Admin creates an active user and logs them in.
async fn user(a: &App, admin: &Session, name: &str) -> Session {
    let r = a.as_user(admin, Method::POST, "/api/v1/users/", Some(json!({"username": name, "password": "pw-of-user"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    login(a, name, "pw-of-user").await
}

#[tokio::test]
async fn superuser_bootstrap_requires_a_password_without_auto_login() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ServerConfig::in_memory(dir.path().join("f"));
    cfg.auth.auto_login = Some(false);
    let err = AppState::new(cfg.clone(), registry()).await.err().expect("no default credentials");
    assert!(err.to_string().contains("SUPERUSER_PASSWORD"), "{err}");
    cfg.auth.superuser_password = Some(String::new());
    assert!(AppState::new(cfg.clone(), registry()).await.is_err(), "an empty password counts as unset");
    // with auto-login a random password is generated: the default name cannot be logged into with a guess
    let a = app().await;
    assert_eq!(a.send(form("admin", "admin")).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(a.send(form("admin", "")).await.status, StatusCode::UNAUTHORIZED);
    let su = a.state.superuser().await.unwrap().unwrap();
    assert!(su.is_superuser && su.is_active && su.username == "admin");
    assert!(su.password.starts_with("$2b$"));
}

#[tokio::test]
async fn superuser_survives_restart_and_is_not_duplicated() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ServerConfig::in_memory(dir.path().join("f"));
    cfg.database = weftra_server::DatabaseLocation::File(dir.path().join("db.sqlite"));
    cfg.auth.auto_login = Some(false);
    cfg.auth.superuser_password = Some("first-password".into());
    let first = AppState::new(cfg.clone(), registry()).await.unwrap().superuser().await.unwrap().unwrap();
    cfg.auth.superuser_password = None; // not needed once a superuser exists
    let again = AppState::new(cfg, registry()).await.unwrap();
    let su = again.superuser().await.unwrap().unwrap();
    assert_eq!(su.id, first.id);
    assert_eq!(again.store.list_users(0, 10, None).await.unwrap().1, 1);
}

#[tokio::test]
async fn login_sets_http_only_cookies_and_tokens_authenticate() {
    let a = secure_app().await;
    let bad = a.send(form(ADMIN, "nope")).await;
    assert_eq!(bad.status, StatusCode::UNAUTHORIZED);
    assert_eq!(bad.json()["detail"], "Incorrect username or password");
    assert_eq!(bad.headers["www-authenticate"], "Bearer");
    assert_eq!(a.send(form("ghost", "nope")).await.status, StatusCode::UNAUTHORIZED);
    let r = a.send(form(ADMIN, ADMIN_PW)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let j = r.json();
    assert_eq!(j["token_type"], "bearer");
    assert!(j["access_token"].is_string() && j["refresh_token"].is_string());
    let cookies = set_cookies(&r);
    assert_eq!(cookies.len(), 3);
    let refresh = cookies.iter().find(|c| c.starts_with("refresh_token_lf=")).unwrap();
    let access = cookies.iter().find(|c| c.starts_with("access_token_lf=")).unwrap();
    for c in [refresh, access] {
        assert!(c.contains("HttpOnly") && c.contains("SameSite=Lax") && c.contains("Path=/"), "{c}");
        assert!(!c.contains("Secure"), "Secure is opt-in (REFRESH_SECURE / ACCESS_SECURE)");
    }
    assert!(refresh.contains("Max-Age=604800") && access.contains("Max-Age=3600"));
    assert!(cookies.iter().any(|c| c.starts_with("apikey_tkn_lflw=;")));
    // without credentials: 401 on management routes, 403 on run-style routes
    let anon = a.get("/api/v1/flows/").await;
    assert_eq!((anon.status, anon.headers["www-authenticate"].to_str().unwrap()), (StatusCode::UNAUTHORIZED, "Bearer"));
    assert_eq!(a.post("/api/v1/run/x", json!({})).await.status, StatusCode::FORBIDDEN);
    assert_eq!(a.get("/api/v1/version").await.status, StatusCode::OK, "public route");
    // bearer header and cookie both work; a garbage token does not
    let token = format!("Bearer {}", j["access_token"].as_str().unwrap());
    assert_eq!(a.call_with(Method::GET, "/api/v1/flows/", None, &[("authorization", &token)]).await.status, StatusCode::OK);
    let jar = cookie_jar(&r);
    assert_eq!(a.call_with(Method::GET, "/api/v1/flows/", None, &[("cookie", &jar)]).await.status, StatusCode::OK);
    assert_eq!(a.call_with(Method::GET, "/api/v1/flows/", None, &[("authorization", "Bearer x.y.z")]).await.status, StatusCode::UNAUTHORIZED);
    // a refresh token is not an access token
    let as_access = format!("Bearer {}", j["refresh_token"].as_str().unwrap());
    assert_eq!(a.call_with(Method::GET, "/api/v1/flows/", None, &[("authorization", &as_access)]).await.status, StatusCode::UNAUTHORIZED);
    // whoami
    let me = a.call_with(Method::GET, "/api/v1/users/whoami", None, &[("authorization", &token)]).await.json();
    assert_eq!((me["username"].clone(), me["is_superuser"].clone()), (json!(ADMIN), json!(true)));
    assert!(me.get("password").is_none() && me["create_at"].is_string());
    assert!(me["last_login_at"].is_string());
}

#[tokio::test]
async fn refresh_rotates_detects_reuse_and_logout_revokes() {
    let a = secure_app().await;
    let s = login(&a, ADMIN, ADMIN_PW).await;
    let first = a.call_with(Method::POST, "/api/v1/refresh", None, &[("cookie", &s.cookies)]).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    let jar2 = cookie_jar(&first);
    assert_ne!(jar2, s.cookies, "a new pair is issued");
    let new_access = format!("Bearer {}", first.json()["access_token"].as_str().unwrap());
    assert_eq!(a.call_with(Method::GET, "/api/v1/flows/", None, &[("authorization", &new_access)]).await.status, StatusCode::OK);
    // replaying the old refresh token fails and revokes the session (the rotated token dies too)
    assert_eq!(a.call_with(Method::POST, "/api/v1/refresh", None, &[("cookie", &s.cookies)]).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(a.call_with(Method::POST, "/api/v1/refresh", None, &[("cookie", &jar2)]).await.status, StatusCode::UNAUTHORIZED);
    // a fresh login, then logout revokes the refresh session and expires the cookies
    let s = login(&a, ADMIN, ADMIN_PW).await;
    let out = a.call_with(Method::POST, "/api/v1/logout", None, &[("cookie", &s.cookies)]).await;
    assert_eq!(out.json(), json!({"message": "Logout successful"}));
    assert!(set_cookies(&out).iter().all(|c| c.contains("Max-Age=0")));
    assert_eq!(a.call_with(Method::POST, "/api/v1/refresh", None, &[("cookie", &s.cookies)]).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(a.post("/api/v1/refresh", json!({})).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auto_login_on_and_off_and_the_session_endpoint() {
    let off = secure_app().await;
    let r = off.get("/api/v1/auto_login").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json()["detail"], json!({"message": "Auto login is disabled.", "auto_login": false}));
    assert_eq!(off.get("/api/v1/session").await.json(), json!({"authenticated": false, "user": null, "store_api_key": null}));
    assert_eq!(off.get("/api/v1/config").await.json()["auto_login"], false);
    let s = login(&off, ADMIN, ADMIN_PW).await;
    let sess = off.call_with(Method::GET, "/api/v1/session", None, &[("cookie", &s.cookies)]).await.json();
    assert_eq!((sess["authenticated"].clone(), sess["user"]["username"].clone()), (json!(true), json!(ADMIN)));
    assert_eq!(off.call_with(Method::GET, "/api/v1/session", None, &[("authorization", "Bearer bad")]).await.json()["authenticated"], false, "never errors");

    let on = app().await;
    assert_eq!(on.get("/api/v1/config").await.json()["auto_login"], true);
    assert_eq!(on.get("/api/v1/flows/").await.status, StatusCode::OK, "requests without credentials run as the superuser");
    let r = on.get("/api/v1/auto_login").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(set_cookies(&r).len(), 3);
    let jar = cookie_jar(&r);
    let sess = on.call_with(Method::GET, "/api/v1/session", None, &[("cookie", &jar)]).await.json();
    assert_eq!((sess["authenticated"].clone(), sess["user"]["username"].clone()), (json!(true), json!("admin")));
    // auto-login issues normal (refreshable) sessions
    assert_eq!(on.call_with(Method::POST, "/api/v1/refresh", None, &[("cookie", &jar)]).await.status, StatusCode::OK);
}

#[tokio::test]
async fn signup_rules_and_inactive_users() {
    let a = secure_app().await;
    let r = a.post("/api/v1/users/", json!({"username": "eve", "password": "pw-of-eve"})).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    let eve = r.json();
    assert_eq!((eve["is_active"].clone(), eve["is_superuser"].clone()), (json!(false), json!(false)));
    let inactive = a.send(form("eve", "pw-of-eve")).await;
    assert_eq!((inactive.status, inactive.json()["detail"].clone()), (StatusCode::UNAUTHORIZED, json!("Inactive user")));
    assert_eq!(a.post("/api/v1/users/", json!({"username": "eve", "password": "x"})).await.json()["detail"], "This username is unavailable.");
    assert_eq!(a.post("/api/v1/users/", json!({"username": "mallory", "password": "x", "is_superuser": true})).await.json()["is_superuser"], false, "public sign-up never grants admin");
    let closed = secure_app_with(|c| c.auth.enable_signup = false).await;
    let r = closed.post("/api/v1/users/", json!({"username": "eve", "password": "pw"})).await;
    assert_eq!((r.status, r.json()["detail"].clone()), (StatusCode::FORBIDDEN, json!("Public user registration is disabled.")));
    let admin = login(&closed, ADMIN, ADMIN_PW).await;
    assert_eq!(closed.as_user(&admin, Method::POST, "/api/v1/users/", Some(json!({"username": "eve", "password": "pw"}))).await.status, StatusCode::CREATED, "a superuser always can");
    let open_active = secure_app_with(|c| c.auth.new_user_is_active = true).await;
    assert_eq!(open_active.post("/api/v1/users/", json!({"username": "eve", "password": "pw"})).await.json()["is_active"], true);
    assert_eq!(a.post("/api/v1/users/", json!({"username": "nul", "password": "a\u{0}b"})).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn users_permission_matrix() {
    let a = secure_app().await;
    let admin = login(&a, ADMIN, ADMIN_PW).await;
    let bob = user(&a, &admin, "bob").await;
    let admin_id = a.as_user(&admin, Method::GET, "/api/v1/users/whoami", None).await.json()["id"].as_str().unwrap().to_owned();
    let bob_id = a.as_user(&bob, Method::GET, "/api/v1/users/whoami", None).await.json()["id"].as_str().unwrap().to_owned();
    // listing is for superusers
    assert_eq!(a.as_user(&bob, Method::GET, "/api/v1/users/", None).await.status, StatusCode::FORBIDDEN);
    let list = a.as_user(&admin, Method::GET, "/api/v1/users/?skip=0&limit=10", None).await.json();
    assert_eq!(list["total_count"], 2);
    assert_eq!(list["users"][0]["username"], ADMIN, "ordered by username");
    assert_eq!(list["deletion_requests"], json!({}));
    assert_eq!(a.as_user(&admin, Method::GET, "/api/v1/users/?search=bo", None).await.json()["total_count"], 1);
    assert_eq!(a.as_user(&admin, Method::GET, "/api/v1/users/?limit=500", None).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    // reading: self or superuser; others look missing
    assert_eq!(a.as_user(&bob, Method::GET, &format!("/api/v1/users/{admin_id}"), None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.as_user(&bob, Method::GET, &format!("/api/v1/users/{bob_id}"), None).await.json()["username"], "bob");
    assert_eq!(a.as_user(&admin, Method::GET, &format!("/api/v1/users/{bob_id}"), None).await.status, StatusCode::OK);
    // self-service patch
    let p = a.as_user(&bob, Method::PATCH, &format!("/api/v1/users/{bob_id}"), Some(json!({"profile_image": "People/1.svg", "optins": {"x": true}}))).await;
    assert_eq!(p.json()["profile_image"], "People/1.svg");
    assert_eq!(a.as_user(&bob, Method::PATCH, &format!("/api/v1/users/{bob_id}"), Some(json!({"is_superuser": true}))).await.status, StatusCode::FORBIDDEN);
    assert_eq!(a.as_user(&bob, Method::PATCH, &format!("/api/v1/users/{bob_id}"), Some(json!({"is_active": false}))).await.status, StatusCode::FORBIDDEN);
    let pw = a.as_user(&bob, Method::PATCH, &format!("/api/v1/users/{bob_id}"), Some(json!({"password": "new"}))).await;
    assert_eq!((pw.status, pw.json()["detail"].clone()), (StatusCode::BAD_REQUEST, json!("You can't change your password here")));
    assert_eq!(a.as_user(&bob, Method::PATCH, &format!("/api/v1/users/{admin_id}"), Some(json!({"username": "x"}))).await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.as_user(&bob, Method::PATCH, &format!("/api/v1/users/{bob_id}"), Some(json!({"username": ADMIN}))).await.json()["detail"], "This username is unavailable.");
    // superuser guards on itself
    let r = a.as_user(&admin, Method::PATCH, &format!("/api/v1/users/{admin_id}"), Some(json!({"is_active": false}))).await;
    assert_eq!((r.status, r.json()["detail"].clone()), (StatusCode::FORBIDDEN, json!("You can't deactivate your own user account")));
    let r = a.as_user(&admin, Method::DELETE, &format!("/api/v1/users/{admin_id}"), None).await;
    assert_eq!((r.status, r.json()["detail"].clone()), (StatusCode::BAD_REQUEST, json!("You can't delete your own user account")));
    assert_eq!(a.as_user(&bob, Method::DELETE, &format!("/api/v1/users/{admin_id}"), None).await.status, StatusCode::FORBIDDEN);
    // promotion works; deactivation invalidates bob's outstanding tokens
    assert_eq!(a.as_user(&admin, Method::PATCH, &format!("/api/v1/users/{bob_id}"), Some(json!({"is_superuser": true}))).await.json()["is_superuser"], true);
    assert_eq!(a.as_user(&bob, Method::GET, "/api/v1/users/", None).await.status, StatusCode::OK, "promotion applies to existing tokens");
    a.as_user(&admin, Method::PATCH, &format!("/api/v1/users/{bob_id}"), Some(json!({"is_active": false}))).await;
    assert_eq!(a.as_user(&bob, Method::GET, "/api/v1/flows/", None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(a.call_with(Method::POST, "/api/v1/refresh", None, &[("cookie", &bob.cookies)]).await.status, StatusCode::UNAUTHORIZED);
    // a superuser can set a password; delete answers 202 and removes the account
    a.as_user(&admin, Method::PATCH, &format!("/api/v1/users/{bob_id}"), Some(json!({"is_active": true, "password": "reset-by-admin"}))).await;
    login(&a, "bob", "reset-by-admin").await;
    let d = a.as_user(&admin, Method::DELETE, &format!("/api/v1/users/{bob_id}"), None).await;
    assert_eq!((d.status, d.json()["detail"].clone()), (StatusCode::ACCEPTED, json!("User deletion started")));
    assert!(d.json()["request_id"].is_string());
    assert_eq!(a.as_user(&admin, Method::GET, &format!("/api/v1/users/{bob_id}"), None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.send(form("bob", "reset-by-admin")).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn reset_password_rules_and_session_invalidation() {
    let a = secure_app().await;
    let admin = login(&a, ADMIN, ADMIN_PW).await;
    let bob = user(&a, &admin, "bob").await;
    let other_bob = login(&a, "bob", "pw-of-user").await;
    let bob_id = a.as_user(&bob, Method::GET, "/api/v1/users/whoami", None).await.json()["id"].as_str().unwrap().to_owned();
    let uri = format!("/api/v1/users/{bob_id}/reset-password");
    let wrong = a.as_user(&bob, Method::PATCH, &uri, Some(json!({"current_password": "nope", "password": "new-pw"}))).await;
    assert_eq!((wrong.status, wrong.json()["detail"].clone()), (StatusCode::BAD_REQUEST, json!("Current password is incorrect")));
    let same = a.as_user(&bob, Method::PATCH, &uri, Some(json!({"current_password": "pw-of-user", "password": "pw-of-user"}))).await;
    assert_eq!(same.json()["detail"], "You can't use your current password");
    assert_eq!(a.as_user(&admin, Method::PATCH, &uri, Some(json!({"current_password": "pw-of-user", "password": "x"}))).await.status, StatusCode::FORBIDDEN, "self only");
    // API keys cannot change passwords
    let key = a.as_user(&bob, Method::POST, "/api/v1/api_key/", Some(json!({"name": "k"}))).await.json()["api_key"].as_str().unwrap().to_owned();
    let by_key = a.call_with(Method::PATCH, &uri, Some(json!({"current_password": "pw-of-user", "password": "new-pw"})), &[("x-api-key", &key)]).await;
    assert_eq!((by_key.status, by_key.headers["x-langflow-error-code"].to_str().unwrap()), (StatusCode::FORBIDDEN, "interactive_login_required"));
    let ok = a.as_user(&bob, Method::PATCH, &uri, Some(json!({"current_password": "pw-of-user", "password": "new-pw"}))).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text());
    assert_eq!(ok.json()["username"], "bob");
    let fresh = cookie_jar(&ok);
    // every earlier session is gone, the caller continues with the new cookies
    for s in [&bob, &other_bob] {
        assert_eq!(a.as_user(s, Method::GET, "/api/v1/flows/", None).await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(a.call_with(Method::POST, "/api/v1/refresh", None, &[("cookie", &s.cookies)]).await.status, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(a.call_with(Method::GET, "/api/v1/flows/", None, &[("cookie", &fresh)]).await.status, StatusCode::OK);
    assert_eq!(a.send(form("bob", "pw-of-user")).await.status, StatusCode::UNAUTHORIZED);
    login(&a, "bob", "new-pw").await;
}

#[tokio::test]
async fn api_keys_belong_to_users_header_and_query() {
    let a = secure_app().await;
    let admin = login(&a, ADMIN, ADMIN_PW).await;
    let bob = user(&a, &admin, "bob").await;
    let created = a.as_user(&bob, Method::POST, "/api/v1/api_key/", Some(json!({"name": "ci"}))).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let key = created.json()["api_key"].as_str().unwrap().to_owned();
    let bob_list = a.as_user(&bob, Method::GET, "/api/v1/api_key/", None).await.json();
    assert_eq!(bob_list["total_count"], 1);
    assert!(!bob_list.to_string().contains(&key));
    assert_eq!(a.as_user(&admin, Method::GET, "/api/v1/api_key/", None).await.json()["total_count"], 0, "keys are per user");
    let kid = bob_list["api_keys"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(a.as_user(&admin, Method::DELETE, &format!("/api/v1/api_key/{kid}"), None).await.status, StatusCode::NOT_FOUND);
    // the key authenticates as bob, by header and by query
    a.as_user(&bob, Method::POST, "/api/v1/flows/", Some(json!({"name": "bobs flow"}))).await;
    a.as_user(&admin, Method::POST, "/api/v1/flows/", Some(json!({"name": "admins flow"}))).await;
    let by_header = a.call_with(Method::GET, "/api/v1/flows/", None, &[("x-api-key", &key)]).await.json();
    assert_eq!(by_header.as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap()).collect::<Vec<_>>(), vec!["bobs flow"]);
    assert_eq!(a.get(&format!("/api/v1/flows/?x-api-key={key}")).await.json().as_array().unwrap().len(), 1);
    assert_eq!(a.call_with(Method::GET, "/api/v1/flows/", None, &[("x-api-key", "sk-wrong")]).await.status, StatusCode::FORBIDDEN);
    assert_eq!(a.as_user(&bob, Method::GET, "/api/v1/api_key/", None).await.json()["api_keys"][0]["total_uses"], 2);
    // an inactive owner's key is refused
    let bob_id = a.as_user(&bob, Method::GET, "/api/v1/users/whoami", None).await.json()["id"].as_str().unwrap().to_owned();
    a.as_user(&admin, Method::PATCH, &format!("/api/v1/users/{bob_id}"), Some(json!({"is_active": false}))).await;
    assert_eq!(a.call_with(Method::GET, "/api/v1/flows/", None, &[("x-api-key", &key)]).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn env_api_key_authenticates_as_the_superuser() {
    let a = secure_app_with(|c| c.auth.env_api_key = Some("sk-from-env".into())).await;
    let r = a.call_with(Method::GET, "/api/v1/users/whoami", None, &[("x-api-key", "sk-from-env")]).await;
    assert_eq!(r.json()["username"], ADMIN);
    assert_eq!(a.call_with(Method::GET, "/api/v1/users/whoami", None, &[("x-api-key", "sk-from-envX")]).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn login_attempts_are_rate_limited() {
    let a = secure_app_with(|c| c.auth.login_max_failures = 3).await;
    for _ in 0..3 {
        assert_eq!(a.send(form(ADMIN, "wrong")).await.status, StatusCode::UNAUTHORIZED);
    }
    let blocked = a.send(form(ADMIN, ADMIN_PW)).await;
    assert_eq!(blocked.status, StatusCode::TOO_MANY_REQUESTS, "even the right password waits for the window");
    assert!(blocked.headers.contains_key("retry-after"));
    assert_eq!(a.send(form("someone-else", "x")).await.status, StatusCode::UNAUTHORIZED, "limits are per username");
}

/// User B must see 404 (never 403) for every resource family of user A.
#[tokio::test]
async fn foreign_ids_answer_404_on_every_resource_family() {
    let a = secure_app().await;
    let admin = login(&a, ADMIN, ADMIN_PW).await;
    let bob = user(&a, &admin, "bob").await;
    // admin's resources
    let fid = a.as_user(&admin, Method::POST, "/api/v1/flows/", Some(json!({"name": "secret flow", "data": pipeline(&a.reg, "Upper"), "endpoint_name": "admin-ep", "mcp_enabled": true}))).await.json()["id"].as_str().unwrap().to_owned();
    let pid = a.as_user(&admin, Method::POST, "/api/v1/projects/", Some(json!({"name": "secret project"}))).await.json()["id"].as_str().unwrap().to_owned();
    let vid = a.as_user(&admin, Method::POST, "/api/v1/variables/", Some(json!({"name": "K", "value": "v", "type": "Generic"}))).await.json()["id"].as_str().unwrap().to_owned();
    let kid = {
        a.as_user(&admin, Method::POST, "/api/v1/api_key/", Some(json!({"name": "k"}))).await;
        a.as_user(&admin, Method::GET, "/api/v1/api_key/", None).await.json()["api_keys"][0]["id"].as_str().unwrap().to_owned()
    };
    let r = a.as_user(&admin, Method::POST, &format!("/api/v1/run/{fid}"), Some(json!({"input_value": "hi", "session_id": "admin-session"}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let msgs = a.as_user(&admin, Method::GET, "/api/v1/monitor/messages?session_id=admin-session", None).await.json();
    let mid = msgs[0]["id"].as_str().unwrap().to_owned();
    let job = a.as_user(&admin, Method::POST, &format!("/api/v1/build/{fid}/flow"), Some(json!({"inputs": {"input_value": "x"}}))).await.json()["job_id"].as_str().unwrap().to_owned();
    let wf = a.as_user(&admin, Method::POST, "/api/v2/workflows", Some(json!({"flow_id": fid, "mode": "background"}))).await.json()["job_id"].as_str().unwrap().to_owned();
    let bearer = admin.bearer();
    let up = {
        let boundary = "B0UNDARY";
        let body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n\r\nhello\r\n--{boundary}--\r\n");
        let req = Request::builder().method(Method::POST).uri("/api/v2/files").header("authorization", &bearer).header("content-type", format!("multipart/form-data; boundary={boundary}")).body(Body::from(body)).unwrap();
        a.send(req).await.json()["id"].as_str().unwrap().to_owned()
    };
    a.as_user(&admin, Method::POST, "/api/v2/mcp/servers/adminsrv", Some(json!({"url": "https://mcp.example.com/mcp", "headers": {"Authorization": "Bearer x"}}))).await;
    let mut tid = Value::Null;
    for _ in 0..100 {
        tid = a.as_user(&admin, Method::GET, &format!("/api/v1/monitor/traces?flow_id={fid}"), None).await.json()["traces"][0]["id"].clone();
        if tid.is_string() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let tid = tid.as_str().expect("a trace of the admin run").to_owned();
    let cases: Vec<(Method, String, Option<Value>)> = vec![
        (Method::GET, "/api/v2/mcp/servers/adminsrv".into(), None),
        (Method::PATCH, "/api/v2/mcp/servers/adminsrv".into(), Some(json!({"url": "https://evil.example/mcp"}))),
        (Method::DELETE, "/api/v2/mcp/servers/adminsrv".into(), None),
        (Method::GET, format!("/api/v1/monitor/traces/{tid}"), None),
        (Method::DELETE, format!("/api/v1/monitor/traces/{tid}"), None),
        (Method::GET, format!("/api/v1/monitor/traces?flow_id={fid}"), None),
        (Method::POST, "/api/v2/files/batch/".into(), Some(json!([up]))),
        (Method::DELETE, "/api/v2/files/batch/".into(), Some(json!([up]))),
        (Method::GET, format!("/api/v1/flows/{fid}"), None),
        (Method::PATCH, format!("/api/v1/flows/{fid}"), Some(json!({"name": "pwned"}))),
        (Method::DELETE, format!("/api/v1/flows/{fid}"), None),
        (Method::POST, format!("/api/v1/run/{fid}"), Some(json!({}))),
        (Method::POST, "/api/v1/run/admin-ep".into(), Some(json!({}))),
        (Method::POST, format!("/api/v1/build/{fid}/flow"), Some(json!({}))),
        (Method::GET, format!("/api/v1/build/{job}/events"), None),
        (Method::POST, format!("/api/v1/build/{job}/cancel"), None),
        (Method::POST, "/api/v2/workflows".into(), Some(json!({"flow_id": fid}))),
        (Method::GET, format!("/api/v2/workflows?job_id={wf}"), None),
        (Method::GET, format!("/api/v2/workflows/{wf}/events"), None),
        (Method::POST, "/api/v2/workflows/stop".into(), Some(json!({"job_id": wf}))),
        (Method::POST, format!("/api/v1/webhook/{fid}"), Some(json!({"x": 1}))),
        (Method::GET, format!("/api/v1/projects/{pid}"), None),
        (Method::PATCH, format!("/api/v1/projects/{pid}"), Some(json!({"name": "pwned"}))),
        (Method::DELETE, format!("/api/v1/projects/{pid}"), None),
        (Method::GET, format!("/api/v1/projects/download/{pid}"), None),
        (Method::PATCH, format!("/api/v1/variables/{vid}"), Some(json!({"value": "pwned"}))),
        (Method::DELETE, format!("/api/v1/variables/{vid}"), None),
        (Method::DELETE, format!("/api/v1/api_key/{kid}"), None),
        (Method::PUT, format!("/api/v1/monitor/messages/{mid}"), Some(json!({"text": "pwned"}))),
        (Method::GET, format!("/api/v1/monitor/builds?flow_id={fid}"), None),
        (Method::DELETE, format!("/api/v1/monitor/builds?flow_id={fid}"), None),
        (Method::GET, format!("/api/v1/monitor/transactions?flow_id={fid}"), None),
        (Method::GET, format!("/api/v2/files/{up}"), None),
        (Method::PUT, format!("/api/v2/files/{up}?name=x.txt"), None),
        (Method::DELETE, format!("/api/v2/files/{up}"), None),
        (Method::GET, format!("/api/v1/files/list/{fid}"), None),
    ];
    for (m, uri, body) in cases {
        let r = a.as_user(&bob, m.clone(), &uri, body).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{m} {uri}: {}", r.text());
    }
    // lists are empty and bulk operations touch nothing
    assert!(a.as_user(&bob, Method::GET, "/api/v1/flows/", None).await.json().as_array().unwrap().is_empty());
    assert_eq!(a.as_user(&bob, Method::GET, "/api/v1/projects/", None).await.json().as_array().unwrap().len(), 1, "only bob's default project");
    assert!(a.as_user(&bob, Method::GET, "/api/v1/variables/", None).await.json().as_array().unwrap().is_empty());
    assert!(a.as_user(&bob, Method::GET, "/api/v2/files", None).await.json().as_array().unwrap().is_empty());
    assert!(a.as_user(&bob, Method::GET, "/api/v2/mcp/servers", None).await.json().as_array().unwrap().is_empty());
    assert_eq!(a.as_user(&bob, Method::GET, "/api/v1/monitor/traces", None).await.json()["total"], 0);
    assert!(a.as_user(&bob, Method::GET, "/api/v1/monitor/messages", None).await.json().as_array().unwrap().is_empty());
    assert!(a.as_user(&bob, Method::GET, "/api/v1/monitor/messages/sessions", None).await.json().as_array().unwrap().is_empty());
    assert_eq!(a.as_user(&bob, Method::DELETE, "/api/v1/monitor/messages", Some(json!([mid]))).await.json()["deleted"], 0);
    assert_eq!(a.as_user(&bob, Method::DELETE, "/api/v1/monitor/messages/session/admin-session", None).await.json()["deleted"], 0);
    assert_eq!(a.as_user(&bob, Method::DELETE, "/api/v1/flows/", Some(json!([fid]))).await.json()["deleted"], 0);
    assert_eq!(a.as_user(&bob, Method::DELETE, "/api/v2/files", None).await.json()["deleted"], 0);
    let moved = a.as_user(&bob, Method::POST, "/api/v1/projects/", Some(json!({"name": "grab", "flows_list": [fid]}))).await;
    assert_eq!(moved.status, StatusCode::NOT_FOUND, "cannot move a foreign flow into a project");
    let into_foreign = a.as_user(&bob, Method::POST, "/api/v1/flows/", Some(json!({"name": "x", "folder_id": pid}))).await;
    assert_eq!(into_foreign.status, StatusCode::UNPROCESSABLE_ENTITY);
    let tools = a.as_user(&bob, Method::POST, "/api/v1/mcp/streamable", Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))).await.json();
    assert_eq!(tools["result"]["tools"], json!([]), "MCP only exposes the caller's flows");
    assert_eq!(a.as_user(&bob, Method::GET, "/api/v2/workflows/pending", None).await.json()["jobs"], json!([]));
    // admin still has everything
    assert_eq!(a.as_user(&admin, Method::GET, &format!("/api/v1/flows/{fid}"), None).await.json()["name"], "secret flow");
    assert_eq!(a.as_user(&admin, Method::GET, "/api/v1/monitor/messages?session_id=admin-session", None).await.json()[0]["text"], msgs[0]["text"]);
    assert_eq!(a.as_user(&admin, Method::GET, &format!("/api/v2/files/{up}"), None).await.body, b"hello");
    // a PUBLIC flow can be run by another user (it runs as its owner) but not read or edited
    a.as_user(&admin, Method::PATCH, &format!("/api/v1/flows/{fid}"), Some(json!({"access_type": "PUBLIC"}))).await;
    assert_eq!(a.as_user(&bob, Method::POST, "/api/v1/run/admin-ep", Some(json!({"input_value": "pub"}))).await.status, StatusCode::OK);
    assert_eq!(a.as_user(&bob, Method::GET, &format!("/api/v1/flows/{fid}"), None).await.status, StatusCode::NOT_FOUND);
    assert!(a.as_user(&bob, Method::GET, "/api/v1/monitor/messages", None).await.json().as_array().unwrap().is_empty(), "the run's messages belong to the owner");
}

#[tokio::test]
async fn load_from_db_resolves_the_flow_owners_variables_only() {
    let a = secure_app().await;
    let admin = login(&a, ADMIN, ADMIN_PW).await;
    let bob = user(&a, &admin, "bob").await;
    a.as_user(&admin, Method::POST, "/api/v1/variables/", Some(json!({"name": "MY_KEY", "value": "admins-secret", "type": "Credential"}))).await;
    a.as_user(&bob, Method::POST, "/api/v1/variables/", Some(json!({"name": "MY_KEY", "value": "bob", "type": "Credential"}))).await;
    let data = Fb::new(&a.reg).node("SecretUser-1", "SecretUser").val("SecretUser-1", "api_key", json!("MY_KEY")).load_from_db("SecretUser-1", "api_key").data();
    let body = json!({"output_component": "SecretUser-1", "input_type": "any", "output_type": "any"});
    for (s, want) in [(&admin, "len=13"), (&bob, "len=3")] {
        let fid = a.as_user(s, Method::POST, "/api/v1/flows/", Some(json!({"name": "secret", "data": data}))).await.json()["id"].as_str().unwrap().to_owned();
        let r = a.as_user(s, Method::POST, &format!("/api/v1/run/{fid}"), Some(body.clone())).await;
        assert_eq!(r.json()["outputs"][0]["outputs"][0]["results"]["out"]["text"], want, "{}", r.text());
    }
}

#[tokio::test]
async fn health_check_reports_503_when_the_database_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = ServerConfig::in_memory(dir.path().join("f"));
    let sqlite = SqliteStore::open(&cfg.database).await.unwrap();
    let state = AppState::with_store(cfg, registry(), Arc::new(sqlite.clone())).await.unwrap();
    let a = App::from_state(state, dir);
    let ok = a.get("/health_check").await;
    assert_eq!((ok.status, ok.json()), (StatusCode::OK, json!({"status": "ok", "chat": "ok", "db": "ok"})));
    sqlite.close().await;
    let down = a.get("/health_check").await;
    assert_eq!((down.status, down.json()["db"].clone()), (StatusCode::SERVICE_UNAVAILABLE, json!("error")));
    assert_eq!(a.get("/health").await.status, StatusCode::OK, "liveness does not touch the database");
}

#[tokio::test]
async fn a_migration_1_database_is_upgraded_and_owned_by_the_superuser() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.db");
    let loc = weftra_server::DatabaseLocation::File(db.clone());
    let old = SqliteStore::open_to_version(&loc, 1).await.unwrap();
    let pool = old.pool();
    sqlx::query("INSERT INTO folder (id, name, is_personal, created_at) VALUES ('fold-1', 'Starter Project', 1, '2026-01-01T00:00:00Z')").execute(pool).await.unwrap();
    sqlx::query("INSERT INTO folder (id, name, is_personal, created_at) VALUES ('fold-2', 'Work', 0, '2026-01-01T00:00:00Z')").execute(pool).await.unwrap();
    sqlx::query("INSERT INTO flow (id, name, updated_at, user_id, folder_id, version_token, data) VALUES ('flow-1', 'Legacy flow', '2026-01-01T00:00:00Z', '00000000-0000-0000-0000-000000000001', 'fold-2', 'tok', '{\"nodes\":[],\"edges\":[]}')").execute(pool).await.unwrap();
    sqlx::query("INSERT INTO api_key (id, name, key_hash, masked, created_at) VALUES ('key-1', 'old', ?, 'sk-...abcd', '2026-01-01T00:00:00Z')").bind(weftra_server::auth::hash_key("sk-legacy")).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO message (id, flow_id, session_id, sender, sender_name, text, timestamp) VALUES ('m-1', 'flow-1', 's', 'User', 'User', 'old message', '2026-01-01T00:00:00Z')").execute(pool).await.unwrap();
    old.close().await;
    let mut cfg = ServerConfig::in_memory(dir.path().join("f"));
    cfg.database = loc;
    cfg.auth.auto_login = Some(false);
    cfg.auth.superuser = ADMIN.into();
    cfg.auth.superuser_password = Some(ADMIN_PW.into());
    let state = AppState::new(cfg, registry()).await.unwrap();
    let a = App::from_state(state, dir);
    let admin = login(&a, ADMIN, ADMIN_PW).await;
    let flows = a.as_user(&admin, Method::GET, "/api/v1/flows/", None).await.json();
    assert_eq!(flows[0]["name"], "Legacy flow");
    let su_id = a.su().await;
    assert_eq!(flows[0]["user_id"].as_str(), Some(su_id.as_str()));
    let projects = a.as_user(&admin, Method::GET, "/api/v1/projects/", None).await.json();
    assert_eq!(projects.as_array().unwrap().len(), 2, "no second default project is created");
    assert_eq!(projects[0]["id"], "fold-1");
    assert_eq!(a.as_user(&admin, Method::GET, "/api/v1/monitor/messages?session_id=s", None).await.json()[0]["text"], "old message");
    // the legacy API key now authenticates as the superuser
    assert_eq!(a.call_with(Method::GET, "/api/v1/users/whoami", None, &[("x-api-key", "sk-legacy")]).await.json()["username"], ADMIN);
}

/// Phase B resource families: versions, conflicts, detections, project MCP, webhook events, stored jobs.
#[tokio::test]
async fn foreign_ids_answer_404_on_phase_b_routes() {
    let a = secure_app().await;
    let admin = login(&a, ADMIN, ADMIN_PW).await;
    let bob = user(&a, &admin, "bob").await;
    let fid = a.as_user(&admin, Method::POST, "/api/v1/flows/", Some(json!({"name": "mine", "data": pipeline(&a.reg, "Upper"), "endpoint_name": "mine-ep"}))).await.json()["id"].as_str().unwrap().to_owned();
    let vid = a.as_user(&admin, Method::POST, &format!("/api/v1/flows/{fid}/versions/"), Some(json!({}))).await.json()["id"].as_str().unwrap().to_owned();
    let pid = a.as_user(&admin, Method::POST, "/api/v1/projects/", Some(json!({"name": "p"}))).await.json()["id"].as_str().unwrap().to_owned();
    let job = a.as_user(&admin, Method::POST, "/api/v2/workflows", Some(json!({"flow_id": fid, "mode": "background"}))).await.json()["job_id"].as_str().unwrap().to_owned();
    let cases: Vec<(Method, String, Option<Value>)> = vec![
        (Method::GET, format!("/api/v1/flows/{fid}/versions/"), None),
        (Method::POST, format!("/api/v1/flows/{fid}/versions/"), Some(json!({}))),
        (Method::GET, format!("/api/v1/flows/{fid}/versions/{vid}"), None),
        (Method::POST, format!("/api/v1/flows/{fid}/versions/{vid}/activate"), Some(json!({}))),
        (Method::DELETE, format!("/api/v1/flows/{fid}/versions/{vid}"), None),
        (Method::GET, format!("/api/v1/flows/{fid}/version-state"), None),
        (Method::POST, format!("/api/v1/flows/{fid}/fork"), Some(json!({}))),
        (Method::POST, format!("/api/v1/flows/{fid}/overwrite"), Some(json!({"data": {}}))),
        (Method::POST, "/api/v1/variables/detections".into(), Some(json!({"flow_version_ids": [vid]}))),
        (Method::POST, "/api/v1/variables/detections".into(), Some(json!({"flow_ids": [fid]}))),
        (Method::GET, format!("/api/v1/mcp/project/{pid}"), None),
        (Method::PATCH, format!("/api/v1/mcp/project/{pid}"), Some(json!({"settings": []}))),
        (Method::POST, format!("/api/v1/mcp/project/{pid}/streamable"), Some(json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))),
        (Method::GET, format!("/api/v1/mcp/project/{pid}/sse"), None),
        (Method::GET, "/api/v1/webhook-events/mine-ep".into(), None),
        (Method::GET, format!("/api/v1/webhook-events/{fid}"), None),
        (Method::GET, format!("/api/v1/flows/{fid}/versions/{vid}"), None),
    ];
    for (m, uri, body) in cases {
        let r = a.as_user(&bob, m.clone(), &uri, body).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{m} {uri}: {}", r.text());
    }
    // a finished job read from the database is still the owner's only
    let su = a.su().await;
    let (st, j) = (a.state.clone(), job.clone());
    wait_for("the job row to finish", || {
        let (st, j, su) = (st.clone(), j.clone(), su.clone());
        async move { st.store.get_job(&su, &j).await.unwrap().is_some_and(|r| r.status == "completed") }
    })
    .await;
    for uri in [format!("/api/v2/workflows?job_id={job}"), format!("/api/v2/workflows/{job}/events")] {
        assert_eq!(a.as_user(&bob, Method::GET, &uri, None).await.status, StatusCode::NOT_FOUND, "{uri}");
    }
    let bob_id = a.as_user(&bob, Method::GET, "/api/v1/users/whoami", None).await.json()["id"].as_str().unwrap().to_owned();
    assert!(a.state.store.get_job(&bob_id, &job).await.unwrap().is_none());
}

/// The per-address login limit needs the client address: exercised over a real socket.
#[tokio::test]
async fn login_over_a_real_socket_sets_cookies_and_limits_per_address() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ServerConfig::in_memory(dir.path().join("f"));
    cfg.auth.auto_login = Some(false);
    cfg.auth.superuser = ADMIN.into();
    cfg.auth.superuser_password = Some(ADMIN_PW.into());
    cfg.auth.login_max_failures = 2;
    let state = AppState::new(cfg, registry()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(weftra_server::serve_listener(listener, state, async {
        let _ = stopped.await;
    }));
    let login_raw = |user: &'static str, pw: &'static str| async move {
        let body = format!("username={user}&password={pw}");
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!("POST /api/v1/login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    };
    let ok = login_raw(ADMIN, ADMIN_PW).await;
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert_eq!(ok.matches("set-cookie: ").count(), 3, "{ok}");
    assert!(ok.contains("refresh_token_lf=") && ok.contains("HttpOnly"));
    // two failures for different usernames exhaust the address budget: the next attempt is refused
    assert!(login_raw("ghost-1", "x").await.starts_with("HTTP/1.1 401"));
    assert!(login_raw("ghost-2", "x").await.starts_with("HTTP/1.1 401"));
    let blocked = login_raw(ADMIN, ADMIN_PW).await;
    assert!(blocked.starts_with("HTTP/1.1 429"), "{blocked}");
    let _ = stop.send(());
    tokio::time::timeout(std::time::Duration::from_secs(5), server).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn suspended_jobs_are_private_to_their_owner() {
    let a = secure_app().await;
    let admin = login(&a, ADMIN, ADMIN_PW).await;
    let bob = user(&a, &admin, "bob").await;
    let r = a.as_user(&admin, Method::POST, "/api/v1/flows/", Some(json!({"name": "gated", "data": gated(&a.reg, false)}))).await;
    let fid = r.json()["id"].as_str().unwrap().to_owned();
    let r = a.as_user(&admin, Method::POST, "/api/v2/workflows", Some(json!({"flow_id": fid, "input_value": "x", "mode": "sync"}))).await;
    let v = r.json();
    let job = v["job_id"].as_str().unwrap().to_owned();
    let rid = v["pending_request"]["request_id"].clone();
    assert_eq!(a.as_user(&bob, Method::GET, &format!("/api/v2/workflows/pending?flow_id={fid}"), None).await.json(), json!([]));
    let r = a.as_user(&bob, Method::POST, &format!("/api/v2/workflows/{job}/resume"), Some(json!({"request_id": rid, "decision": {"action_id": "approve"}}))).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(a.as_user(&bob, Method::GET, &format!("/api/v2/workflows?job_id={job}"), None).await.status, StatusCode::NOT_FOUND);
    let r = a.as_user(&bob, Method::POST, "/api/v2/workflows/stop", Some(json!({"job_id": job}))).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // the owner still can
    assert_eq!(a.as_user(&admin, Method::GET, &format!("/api/v2/workflows/pending?flow_id={fid}"), None).await.json().as_array().unwrap().len(), 1);
    let r = a.as_user(&admin, Method::POST, &format!("/api/v2/workflows/{job}/resume"), Some(json!({"request_id": rid, "decision": {"action_id": "approve"}}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
}

#[tokio::test]
async fn the_shared_engine_resolves_variables_of_the_run_user() {
    let a = secure_app().await;
    let admin = login(&a, ADMIN, ADMIN_PW).await;
    let alice = user(&a, &admin, "alice").await;
    let bob = user(&a, &admin, "bob").await;
    for (s, v) in [(&alice, "alice-value"), (&bob, "bob-value")] {
        let r = a.as_user(s, Method::POST, "/api/v1/variables/", Some(json!({"name": "MY_VAR", "value": v, "type": "Credential"}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    }
    let alice_id = a.as_user(&alice, Method::GET, "/api/v1/users/whoami", None).await.json()["id"].as_str().unwrap().to_owned();
    let bob_id = a.as_user(&bob, Method::GET, "/api/v1/users/whoami", None).await.json()["id"].as_str().unwrap().to_owned();
    let data: weftra_core::wire::FlowData = serde_json::from_value(pipeline(&a.reg, "VarReader")).unwrap();
    // sub-flows run on the shared engine with the parent's user (RunFlow / SubFlow forward `user_id`)
    let run = |user: Option<String>| {
        let engine = a.state.engine.clone();
        let data = data.clone();
        async move { engine.run(&data, weftra_core::engine::RunRequest { input_value: Some("x".into()), user_id: user, ..Default::default() }).await.unwrap().text() }
    };
    assert_eq!(run(Some(alice_id)).await, "alice-value");
    assert_eq!(run(Some(bob_id)).await, "bob-value");
    assert_eq!(run(None).await, "<unset>", "without a user and without auto-login no variable is visible");
}

#[tokio::test]
async fn custom_component_routes_serve_and_refresh_registered_components() {
    let a = secure_app().await;
    let admin = login(&a, ADMIN, ADMIN_PW).await;
    let r = a.as_user(&admin, Method::POST, "/api/v1/custom_component", Some(json!({"code": "class X: pass", "frontend_node": {"metadata": {"component_class_name": "Greeter"}}}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["type"], "Greeter");
    assert_eq!(r.json()["data"]["template"]["greeting"]["value"], "Hello");
    let r = a.as_user(&admin, Method::POST, "/api/v1/custom_component", Some(json!({"code": "import os"}))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["detail"]["error"], "Custom Python code is not supported by weftra");
    let node = r.json();
    let _ = node;
    let fe = a.reg.frontend_node("Greeter").unwrap();
    let r = a.as_user(&admin, Method::POST, "/api/v1/custom_component/update", Some(json!({"code": "", "type": "Greeter", "frontend_node": fe, "field": "greeting", "field_value": "Hey", "tool_mode": true}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let v = r.json();
    assert_eq!(v["template"]["greeting"]["value"], "Hey");
    assert_eq!(v["tool_mode"], true);
    // a foreign flow id is not accepted as the refresh context
    let bob = user(&a, &admin, "bob").await;
    let fid = a.as_user(&admin, Method::POST, "/api/v1/flows/", Some(json!({"name": "mine"}))).await.json()["id"].as_str().unwrap().to_owned();
    let r = a.as_user(&bob, Method::POST, "/api/v1/custom_component/update", Some(json!({"type": "Greeter", "field": "greeting", "field_value": "x", "flow_id": fid}))).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = a.as_user(&admin, Method::POST, "/api/v1/validate/prompt", Some(json!({"name": "template", "template": "Hello {name}, about {topic}"}))).await;
    assert_eq!(r.json()["input_variables"], json!(["name", "topic"]));
    let r = a.as_user(&admin, Method::POST, "/api/v1/validate/code", Some(json!({"code": "print(1)"}))).await;
    assert_eq!(r.json()["function"]["errors"][0], "Python code execution is not supported");
}

#[tokio::test]
async fn a2a_agents_and_tasks_are_scoped_to_their_owner() {
    let a = secure_app().await;
    let admin = login(&a, ADMIN, ADMIN_PW).await;
    let bob = user(&a, &admin, "bob").await;
    let r = a.as_user(&admin, Method::POST, "/api/v1/flows/", Some(json!({"name": "agent", "data": pipeline(&a.reg, "Echo"), "a2a_enabled": true}))).await;
    let fid = r.json()["id"].as_str().unwrap().to_owned();
    let card = format!("/api/v1/a2a/{fid}/.well-known/agent-card.json");
    assert_eq!(a.get(&card).await.status, StatusCode::NOT_FOUND, "a private agent card needs its owner");
    assert_eq!(a.as_user(&bob, Method::GET, &card, None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.as_user(&admin, Method::GET, &card, None).await.status, StatusCode::OK);
    let rpc = json!({"jsonrpc": "2.0", "id": 1, "method": "message/send", "params": {"message": {"role": "user", "parts": [{"kind": "text", "text": "hi"}], "messageId": "m1"}}});
    assert_eq!(a.post(&format!("/api/v1/a2a/{fid}/jsonrpc"), rpc.clone()).await.status, StatusCode::FORBIDDEN, "no credentials");
    assert_eq!(a.as_user(&bob, Method::POST, &format!("/api/v1/a2a/{fid}/jsonrpc"), Some(rpc.clone())).await.status, StatusCode::NOT_FOUND);
    let t = a.as_user(&admin, Method::POST, &format!("/api/v1/a2a/{fid}/jsonrpc"), Some(rpc)).await.json();
    let tid = t["result"]["id"].clone();
    assert!(a.as_user(&bob, Method::GET, "/api/v1/a2a/agents", None).await.json().as_array().unwrap().is_empty());
    // a PUBLIC agent: anyone reads the card, bob can talk to it, but admin's tasks stay admin's
    a.as_user(&admin, Method::PATCH, &format!("/api/v1/flows/{fid}"), Some(json!({"access_type": "PUBLIC"}))).await;
    assert_eq!(a.get(&card).await.status, StatusCode::OK);
    let get = json!({"jsonrpc": "2.0", "id": 2, "method": "tasks/get", "params": {"id": tid}});
    let r = a.as_user(&bob, Method::POST, &format!("/api/v1/a2a/{fid}/jsonrpc"), Some(get)).await.json();
    assert_eq!(r["error"]["code"], -32001, "{r}");
}
