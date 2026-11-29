//! Qdrant REST connector implementing [`nexura_core::VectorStore`].
//!
//! Uses Qdrant's HTTP API (not gRPC) through an injectable
//! [`HttpTransport`](nexura_core::http::HttpTransport). See [`QdrantStore`] and [`QdrantConfig`].

mod client;
mod config;
mod filter;

pub use client::{point_id, QdrantStore};
pub use config::{QdrantConfig, DEFAULT_QDRANT_URL};
pub use filter::to_qdrant_filter;
