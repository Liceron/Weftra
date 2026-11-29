//! # weftra-server
//!
//! The axum HTTP backend of weftra, a Rust equivalent of Langflow. It serves Langflow-compatible
//! REST paths (flows, projects, run, build, webhook, v2 workflows, variables, API keys, files, monitor),
//! exposes flows marked `mcp_enabled` as MCP tools, persists chat history, build logs and encrypted variables
//! in SQLite, and can serve the web UI build with SPA fallback.
//!
//! ```no_run
//! # async fn demo() -> Result<(), weftra_server::ServerError> {
//! use std::sync::Arc;
//! use weftra_core::ComponentRegistry;
//! let registry = Arc::new(ComponentRegistry::with_default_aliases()); // add components here
//! weftra_server::serve(weftra_server::ServerConfig::default(), registry).await
//! # }
//! ```
#![warn(missing_docs)]

pub mod auth;
pub mod config;
pub mod crypto;
pub mod error;
mod exec;
mod extract;
mod hitl;
pub mod outbound;
#[cfg(feature = "builtin-components")]
pub mod host;
#[cfg(feature = "builtin-components")]
mod kb;
pub mod jobs;
pub mod model;
mod routes;
pub mod sink;
pub mod sqlite;
pub mod state;
pub mod store;
pub mod workers;
pub mod telemetry;
pub mod triggers;
mod ziputil;

use std::sync::Arc;

use axum::http::{HeaderValue, Method};
use axum::Router;
use weftra_core::ComponentRegistry;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};

pub use config::{DatabaseLocation, SecretKeySource, ServerConfig, TelemetrySettings};
pub use error::{ApiError, ApiResult};
pub use sqlite::SqliteStore;
pub use state::{AppState, ServerError, StateHandle};
pub use store::{FlowStore, StoreError, StoreResult};

/// Name of the project created for flows without an explicit project.
pub const DEFAULT_FOLDER_NAME: &str = "Starter Project";

/// The complete application: API routes, CORS (when configured) and the static web UI (when present).
pub fn build_router(state: AppState) -> Router {
    let cfg = &state.config;
    // the principal layer sits inside CORS, so preflight requests are answered before authentication
    let mut app = routes::api_router().layer(axum::middleware::from_fn_with_state(state.clone(), auth::principal_layer));
    if let Some(dir) = cfg.static_dir.as_ref().filter(|d| d.join("index.html").is_file()) {
        let serve = ServeDir::new(dir).fallback(ServeFile::new(dir.join("index.html")));
        app = app.fallback_service(serve);
    }
    app = app.layer(axum::extract::DefaultBodyLimit::max(cfg.max_upload_bytes.max(64 * 1024 * 1024)));
    if let Some(cors) = cors_layer(&cfg.cors_origins) {
        app = app.layer(cors);
    }
    app.with_state(state)
}

fn cors_layer(origins: &[String]) -> Option<CorsLayer> {
    if origins.is_empty() {
        return None;
    }
    let allow = if origins.iter().any(|o| o == "*") {
        AllowOrigin::any()
    } else {
        AllowOrigin::list(origins.iter().filter_map(|o| HeaderValue::from_str(o).ok()))
    };
    Some(
        CorsLayer::new()
            .allow_origin(allow)
            .allow_methods([Method::GET, Method::POST, Method::PUT, Method::PATCH, Method::DELETE, Method::OPTIONS, Method::HEAD])
            .allow_headers(Any)
            .expose_headers(Any),
    )
}

/// Serve on an already bound listener until `shutdown` resolves, then stop the trigger worker and drain the
/// telemetry writer.
pub async fn serve_listener(listener: tokio::net::TcpListener, state: AppState, shutdown: impl std::future::Future<Output = ()> + Send + 'static) -> Result<(), ServerError> {
    // schedule triggers and the trigger dispatcher run beside the server and stop with it
    let worker = triggers::TriggerWorker::start(&state);
    // connect info feeds the per-address login rate limit
    let served = axum::serve(listener, build_router(state.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>()).with_graceful_shutdown(shutdown).await;
    worker.stop().await;
    state.shutdown_telemetry().await;
    served?;
    Ok(())
}

/// Validate the bind address (loopback only unless `allow_network`), open storage and serve until Ctrl-C.
pub async fn serve(config: ServerConfig, registry: Arc<ComponentRegistry>) -> Result<(), ServerError> {
    let addr = config.bind_addr().map_err(ServerError::Config)?;
    let state = AppState::new(config, registry).await?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("weftra listening on http://{}", listener.local_addr()?);
    serve_listener(listener, state, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}
