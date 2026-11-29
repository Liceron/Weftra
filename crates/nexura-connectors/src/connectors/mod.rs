//! The connector modules.

pub mod airtable;
pub mod github;
pub mod google;
pub mod jira;
pub mod notion;
pub mod s3;
pub mod slack;
pub mod webhooks;

#[cfg(feature = "mail")]
pub mod imap;
#[cfg(feature = "mail")]
pub mod mail;
#[cfg(feature = "mysql")]
pub mod mysql;
#[cfg(feature = "sql")]
pub mod sql;

pub use airtable::AirtableConnector;
pub use github::GitHubConnector;
pub use google::{GoogleDriveConnector, GoogleSheetsConnector};
pub use jira::JiraConnector;
pub use notion::NotionConnector;
pub use s3::S3Connector;
pub use slack::SlackConnector;
pub use webhooks::{DiscordConnector, TeamsConnector, WebhookConnector};
