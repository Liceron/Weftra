//! DataStax Astra DB Data API connector implementing [`nexura_core::VectorStore`].
//!
//! Uses the JSON Data API (`POST {endpoint}/api/json/v1/{keyspace}[/{collection}]`) through an
//! injectable [`HttpTransport`](nexura_core::http::HttpTransport). See [`AstraStore`] and
//! [`AstraConfig`].

mod client;
mod config;
mod filter;

pub use client::AstraStore;
pub use config::{AstraConfig, DEFAULT_KEYSPACE};
pub use filter::to_astra_filter;
