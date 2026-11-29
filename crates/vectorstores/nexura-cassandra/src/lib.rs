//! Apache Cassandra 5 vector search connector implementing [`nexura_core::VectorStore`].
//!
//! Cassandra speaks the CQL native protocol over TCP, so this crate uses the `scylla` driver
//! (which supports Apache Cassandra) instead of `HttpTransport`. All statement text and bind
//! parameters come from pure functions in [`cql`] and [`filter`] (unit-tested without a server);
//! [`CassandraStore`] only executes them.

mod config;
pub mod cql;
mod filter;
mod store;

pub use config::{CassandraConfig, ConsistencyLevel, DEFAULT_CONTACT_POINT};
pub use cql::{
    ann_index_name, collection_table_name, meta_index_name, quote_ident, score_from_similarity, CqlParam, CqlQuery, MAX_ANN_LIMIT,
};
pub use filter::{plan_filter, FilterPlan};
pub use store::CassandraStore;
