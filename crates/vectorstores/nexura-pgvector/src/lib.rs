//! PostgreSQL + pgvector connector implementing [`nexura_core::VectorStore`].
//!
//! All SQL text and bind parameters are produced by pure functions in [`sql`] and [`filter`]
//! (unit-tested without a server); [`PgVectorStore`] only executes them through `sqlx`.

mod config;
mod filter;
mod sql;
mod store;

pub use config::{IndexKind, PgVectorConfig};
pub use filter::to_sql_filter;
pub use sql::{collection_table_name, parse_vector_literal, quote_ident, score_from_distance, vector_literal, SqlParam, SqlQuery};
pub use store::PgVectorStore;
