//! SaaS, database and mail connectors for Nexura (port of the Python `nexura-connectors` pack).
//!
//! Every connector implements [`Connector`] (module id, credential type, operation table with
//! write flags, effect classes and strict parameter schemas). [`invoke`] runs one operation with
//! the full safety pipeline (param validation, approval gate for writes, credential resolution,
//! SSRF-guarded bounded HTTP, redaction) and [`as_tools`] exposes each operation as a
//! `nexura_core::Tool` (write operations require approval).
//!
//! ```no_run
//! use std::sync::Arc;
//! use nexura_connectors::{as_tools, ConnectorConfig, ConnectorEnv, SlackConnector, StaticCredentials};
//!
//! let creds = Arc::new(StaticCredentials::new().with("slack-prod", "slack_bot_token", "xoxb-..."));
//! let env = ConnectorEnv::new(creds); // real SSRF-pinned transport
//! let tools = as_tools(Arc::new(SlackConnector::new()), env, ConnectorConfig::with_ref("slack-prod"));
//! assert!(tools.iter().any(|t| t.name() == "slack_post_message" && t.requires_approval()));
//! ```

pub mod auth;
pub mod connector;
pub mod connectors;
pub mod env;
pub mod error;
pub mod http;
pub mod pagination;
pub mod params;
pub mod redact;
pub mod rest;
pub mod security;
pub mod sqlgate;

pub use connector::{as_tools, build_manifest, invoke, Call, Connector, ConnectorTool, EffectClass, OpDef, Outcome};
pub use env::{ConnectorConfig, ConnectorEnv, CredentialResolver, InvokeContext, StaticCredentials};
pub use error::{ConnectorError, ErrorCode};
pub use connectors::{
    AirtableConnector, DiscordConnector, GitHubConnector, GoogleDriveConnector, GoogleSheetsConnector, JiraConnector, NotionConnector, S3Connector,
    SlackConnector, TeamsConnector, WebhookConnector,
};

use std::sync::Arc;

/// Every pure-HTTP connector (the default feature set), ready to register.
pub fn http_connectors() -> Vec<Arc<dyn Connector>> {
    vec![
        Arc::new(SlackConnector::new()),
        Arc::new(GitHubConnector::new()),
        Arc::new(JiraConnector::new()),
        Arc::new(NotionConnector::new()),
        Arc::new(GoogleDriveConnector::new()),
        Arc::new(GoogleSheetsConnector::new()),
        Arc::new(AirtableConnector::new()),
        Arc::new(S3Connector::new()),
        Arc::new(WebhookConnector::new()),
        Arc::new(DiscordConnector::new()),
        Arc::new(TeamsConnector::new()),
    ]
}
