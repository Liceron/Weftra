//! Pinecone REST connector implementing [`nexura_core::VectorStore`].
//!
//! Collections map to *namespaces* inside one pre-provisioned index; see [`PineconeStore`] for the
//! mapping and [`PineconeConfig`] for configuration. All I/O goes through an injectable
//! [`HttpTransport`](nexura_core::http::HttpTransport).

mod client;
mod config;
mod filter;

pub use client::{vector_id, IndexInfo, PineconeStore};
pub use config::{PineconeConfig, DEFAULT_API_VERSION, DEFAULT_CONTROL_URL};
pub use filter::to_pinecone_filter;
