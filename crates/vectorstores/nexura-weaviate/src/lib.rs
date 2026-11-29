//! Weaviate REST + GraphQL connector implementing [`nexura_core::VectorStore`].
//!
//! Collections map to Weaviate classes (names are capitalised deterministically, see
//! [`class_name`]); all I/O goes through an injectable
//! [`HttpTransport`](nexura_core::http::HttpTransport). See [`WeaviateStore`] and
//! [`WeaviateConfig`].

mod client;
mod config;
mod filter;

pub use client::{class_name, object_id, WeaviateStore};
pub use config::{WeaviateConfig, DEFAULT_WEAVIATE_URL};
pub use filter::{render_where, to_weaviate_where, Where};
