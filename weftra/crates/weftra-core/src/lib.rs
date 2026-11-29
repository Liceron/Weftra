//! # weftra-core
//!
//! The engine of weftra, a from-scratch Rust equivalent of Langflow.
//!
//! * [`wire`], [`handle`]: serde model of the Langflow flow JSON (lossless round trip) and the
//!   `œ`-escaped handle codec.
//! * [`value`]: [`FlowValue`](value::FlowValue), conversion rules and the edge type-compatibility rule.
//! * [`component`], [`registry`]: the [`Component`](component::Component) trait, templates serialised to
//!   the node template the frontend expects, the registry with aliases and the `/api/v1/all` catalog.
//! * [`graph`], [`sort`], [`runstate`], [`engine`]: graph construction and validation, cycle
//!   detection, layered sort, dynamic scheduling, branching, loops, frozen cache, `/run` results.
//! * [`events`], [`agui`]: the build event vocabulary and the AG-UI mapping.
//! * [`tools`]: component tool mode and flow-as-tool.
//! * [`tweaks`]: per-run template overrides and global-variable default fields.
//! * [`hitl`]: human-in-the-loop pause requests, checkpoints and resume.
//! * [`reconcile`]: template reconciliation of imported nodes.
//! * [`prepared`]: per-flow prepared state (reconciled flow data, graph, sorts) reused across runs.
#![warn(missing_docs)]

pub mod agui;
pub mod component;
pub mod engine;
pub mod error;
pub mod events;
pub mod graph;
pub mod handle;
pub mod hitl;
pub mod prepared;
pub mod reconcile;
pub mod registry;
pub mod runstate;
pub mod sort;
pub mod tools;
pub mod tweaks;
pub mod util;
pub mod value;
pub mod wire;

pub use component::{Component, ComponentContext, ComponentTemplate, InputKind, InputSpec, OutputDef, RefreshContext};
pub use engine::{FlowEngine, RunRequest, RunResponse};
pub use error::{ComponentError, FlowError};
pub use hitl::{Checkpoint, PauseOption, PauseRequest, ResumeOutput, RunOutcome};
pub use events::{BuildEvent, EventSink};
pub use graph::Graph;
pub use registry::{ComponentFallback, ComponentRegistry};
pub use value::FlowValue;
pub use wire::FlowDoc;

#[cfg(test)]
mod tests;
