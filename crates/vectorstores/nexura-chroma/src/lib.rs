//! Chroma HTTP API v2 connector implementing [`nexura_core::VectorStore`].
//!
//! See [`ChromaStore`], [`ChromaConfig`] and [`to_chroma_filter`].

mod client;
mod config;
mod filter;

pub use client::ChromaStore;
pub use config::{ChromaAuth, ChromaConfig, DEFAULT_CHROMA_URL};
pub use filter::{to_chroma_filter, ChromaFilter, DOCUMENT_FIELD};
