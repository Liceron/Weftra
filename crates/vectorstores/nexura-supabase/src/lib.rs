//! Supabase (PostgREST + pgvector) vector store connector implementing
//! [`nexura_core::VectorStore`].
//!
//! PostgREST cannot run DDL or pgvector operators, so a collection is a table plus a
//! `match_{table}` SQL function that the user installs with the SQL from [`setup_sql`] (or, opt-in,
//! through the `nexura_ensure_collection` admin function from [`admin_sql`]). See [`SupabaseStore`]
//! and [`SupabaseConfig`].

mod client;
mod config;
mod filter;
mod sql;

pub use client::SupabaseStore;
pub use config::{SupabaseConfig, DEFAULT_SCHEMA};
pub use filter::to_postgrest_filter;
pub use sql::{admin_sql, setup_sql, validate_collection_name, MAX_DIMENSIONS};
