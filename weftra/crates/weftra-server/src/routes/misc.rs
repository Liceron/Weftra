//! Health, catalog, version and config endpoints.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Json;
use serde_json::{json, Value};

use crate::error::ApiResult;
use crate::routes::both;
use crate::state::AppState;

pub(crate) fn router() -> axum::Router<AppState> {
    let r = axum::Router::new().route("/health", get(health)).route("/health_check", get(health_check));
    let r = both(r, "/api/v1/all", get(all_components));
    let r = both(r, "/api/v1/version", get(version));
    both(r, "/api/v1/config", get(config))
}

async fn health() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

/// Readiness: `SELECT 1` against the database; 503 when it fails.
async fn health_check(State(st): State<AppState>) -> (StatusCode, Json<Value>) {
    match st.store.ping().await {
        Ok(()) => (StatusCode::OK, Json(json!({"status": "ok", "chat": "ok", "db": "ok"}))),
        Err(e) => {
            tracing::warn!("health check: database unavailable: {e}");
            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"status": "error", "chat": "ok", "db": "error"})))
        }
    }
}

async fn all_components(State(st): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(st.registry.all_types()))
}

async fn version() -> Json<Value> {
    Json(json!({"version": env!("CARGO_PKG_VERSION"), "package": "weftra"}))
}

/// Public configuration (Langflow's `ConfigResponse` fields the frontend reads, plus the auth mode).
async fn config(State(st): State<AppState>) -> Json<Value> {
    let auto_login = st.config.auto_login();
    Json(json!({
        "feature_flags": {},
        "max_file_size_upload": st.config.max_upload_bytes / (1024 * 1024),
        "event_delivery": "streaming",
        "auth_enabled": st.config.auth_enabled,
        "auto_login": auto_login,
        "enable_signup": st.config.auth.enable_signup && !auto_login,
        "auto_saving": true,
        "auto_saving_interval": 1000,
        "frontend_timeout": 0,
        "webhook_auth_enable": st.config.webhook_auth_enabled(),
        "default_folder_name": crate::DEFAULT_FOLDER_NAME,
        "hide_logout_button": auto_login,
        "voice_mode_available": false,
        "type": "full",
    }))
}
