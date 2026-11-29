//! Agent2Agent (A2A) protocol 1.0 client and server for Nexura agents.
//!
//! * [`protocol`]: wire types, error codes, 0.3 conversions.
//! * [`card`] and [`signing`]: agent cards and Ed25519 JWS card signatures.
//! * [`client`]: [`A2aClient`] over `nexura_core::http::HttpTransport`.
//! * [`server`] and [`store`]: [`A2aServer`] (axum router) and the [`TaskStore`] trait.
#![warn(missing_docs)]

pub mod card;
pub mod client;
pub mod protocol;
pub mod server;
pub mod signing;
pub mod store;

pub use card::{AgentCapabilities, AgentCard, AgentCardSignature, AgentInterface, AgentSkill};
pub use client::{A2aClient, A2aClientBuilder, A2aEvent, A2aTask, ApproveChoice, ClientDecision, EventKind, ListTasksParams, ListTasksResult, PendingApproval, SendOptions};
pub use protocol::*;
pub use server::{A2aServer, A2aServerBuilder};
pub use signing::{sign_agent_card, verify_agent_card, TrustedKeys};
pub use store::{InMemoryTaskStore, StoreError, TaskFilter, TaskRecord, TaskStore};
