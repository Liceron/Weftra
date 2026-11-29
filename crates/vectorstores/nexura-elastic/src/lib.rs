//! Elasticsearch and OpenSearch kNN connector implementing [`nexura_core::VectorStore`].
//!
//! One client, two [`Dialect`]s: Elasticsearch (`dense_vector`, top-level `knn` search option)
//! and OpenSearch (`knn_vector`, `knn` query clause). All I/O goes through an injectable
//! [`HttpTransport`](nexura_core::http::HttpTransport). See [`ElasticStore`] and [`ElasticConfig`].

mod client;
mod config;
mod filter;

pub use client::ElasticStore;
pub use config::{Dialect, ElasticAuth, ElasticConfig, OpenSearchEngine};
pub use filter::to_elastic_filter;
