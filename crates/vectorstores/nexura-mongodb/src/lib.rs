//! MongoDB Atlas Vector Search connector implementing [`nexura_core::VectorStore`].
//!
//! Aggregation pipelines, filter documents, index definitions and result parsing are built by
//! pure functions over `serde_json` values ([`ops`], [`filter`]); [`MongoDbStore`] converts them
//! to BSON and runs them with the official `mongodb` driver.

mod config;
pub mod filter;
pub mod ops;
mod store;

pub use config::MongoDbConfig;
pub use filter::{to_mql_filter, FilterMode};
pub use store::MongoDbStore;
