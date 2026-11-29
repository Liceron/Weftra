//! Redis Stack / Redis 8 (RediSearch) vector connector implementing [`nexura_core::VectorStore`].
//!
//! Every command (`FT.CREATE`, `FT.ALTER`, `FT.SEARCH`, `HSET`, ...) is built as an argument
//! vector by the pure functions in [`commands`], filters become RediSearch query expressions in
//! [`filter`], and replies are parsed from a plain-data [`Reply`] tree; [`RedisStore`] only
//! sends the commands.

pub mod commands;
mod config;
pub mod filter;
mod store;

pub use commands::{Cmd, FieldKind, Reply};
pub use config::{RedisConfig, VectorAlgorithm};
pub use filter::{to_redis_query, Query};
pub use store::RedisStore;
