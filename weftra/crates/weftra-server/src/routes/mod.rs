//! Router assembly.

use axum::routing::{any, MethodRouter};
use axum::Router;

use crate::error::ApiError;
use crate::state::AppState;

mod auth;
mod a2a;
mod custom;
mod responses;
#[cfg(feature = "builtin-components")]
mod knowledge;
pub(crate) mod files;
mod flows;
pub(crate) mod mcp;
pub(crate) mod mcp_servers;
mod misc;
pub(crate) mod models;
mod monitor;
mod projects;
pub(crate) mod public;
mod run;
mod starters;
mod triggers;

pub(crate) use starters::load_starters;
mod users;
mod variables;
mod versions;
pub(crate) mod workflows;

/// Register a handler with and without a trailing slash (Langflow's paths use both forms).
pub(crate) fn both(r: Router<AppState>, path: &str, m: MethodRouter<AppState>) -> Router<AppState> {
    let trimmed = path.trim_end_matches('/');
    r.route(trimmed, m.clone()).route(&format!("{trimmed}/"), m)
}

async fn api_not_found() -> ApiError {
    ApiError::not_found("Not Found")
}

/// All API routes (no CORS, no static files, no principal layer: see [`crate::build_router`]).
pub fn api_router() -> Router<AppState> {
    let r = Router::new().merge(misc::router()).merge(auth::router()).merge(custom::router());
    #[cfg(feature = "builtin-components")]
    let r = r.merge(knowledge::router());
    r.merge(users::router())
        .merge(a2a::router())
        .merge(responses::router())
        .merge(versions::router())
        .merge(starters::router())
        .merge(public::router())
        .merge(models::router())
        .merge(flows::router())
        .merge(projects::router())
        .merge(run::router())
        .merge(workflows::router())
        .merge(variables::router())
        .merge(files::router())
        .merge(monitor::router())
        .merge(mcp::router())
        .merge(mcp_servers::router())
        .merge(triggers::router())
        .route("/api/{*rest}", any(api_not_found))
}
