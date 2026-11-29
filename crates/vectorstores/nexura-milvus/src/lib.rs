//! Milvus / Zilliz Cloud RESTful v2 connector implementing [`nexura_core::VectorStore`].
//!
//! Uses the `/v2/vectordb/...` REST API through an injectable
//! [`HttpTransport`](nexura_core::http::HttpTransport). See [`MilvusStore`] and [`MilvusConfig`].

mod client;
mod config;
mod filter;

pub use client::MilvusStore;
pub use config::{MilvusConfig, DEFAULT_MILVUS_URL};
pub use filter::to_milvus_filter;
