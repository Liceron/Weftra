//! Error types for the flow engine.

use thiserror::Error;

use crate::hitl::PauseRequest;

/// Error raised by a component while it builds an output.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum ComponentError {
    /// Generic build failure with a user-facing message (Langflow `ComponentBuildError`).
    #[error("{0}")]
    Build(String),
    /// A required input was missing or empty.
    #[error("missing required input '{0}'")]
    MissingInput(String),
    /// An input had a value the component cannot use.
    #[error("invalid input '{name}': {reason}")]
    InvalidInput {
        /// Input name.
        name: String,
        /// Why the value was rejected.
        reason: String,
    },
    /// The run was cancelled while the component was working.
    #[error("cancelled")]
    Cancelled,
    /// The component type is not available in this build (placeholder vertex).
    #[error("component '{component}' is not available in Weftra{module_hint}")]
    Unavailable {
        /// The `data.type` of the node.
        component: String,
        /// Formatted ` (module X)` suffix, empty when unknown.
        module_hint: String,
    },
    /// The component asked the engine to pause the run for a human decision (section 3.3 of spec 10).
    /// Raised through [`crate::ComponentContext::pause`]; the engine turns it into a resumable pause.
    #[error("paused: human input required ({})", .0.request_id)]
    Paused(Box<PauseRequest>),
}

impl ComponentError {
    /// Shorthand for [`ComponentError::Build`].
    pub fn build(msg: impl Into<String>) -> Self {
        ComponentError::Build(msg.into())
    }
}

/// Errors of the wire model, graph construction and execution.
#[derive(Debug, Error)]
pub enum FlowError {
    /// Malformed flow JSON.
    #[error("invalid flow JSON: {0}")]
    Wire(String),
    /// Structurally invalid graph (duplicate ids, edge to a missing node, ...).
    #[error("invalid graph: {0}")]
    Graph(String),
    /// An edge failed type validation.
    #[error("Edge between {source_id} and {target_id} has no matched type")]
    InvalidEdge {
        /// Source vertex id.
        source_id: String,
        /// Target vertex id.
        target_id: String,
    },
    /// More than one ChatInput vertex (Langflow rejects this).
    #[error("Only one chat input is allowed in the graph")]
    MultipleChatInputs,
    /// A vertex id referenced by the caller does not exist.
    #[error("vertex '{0}' not found")]
    VertexNotFound(String),
    /// Request validation failed.
    #[error("invalid request: {0}")]
    Request(String),
    /// A vertex failed while building.
    #[error("vertex '{vertex_id}' failed: {error}")]
    Vertex {
        /// Failing vertex.
        vertex_id: String,
        /// Underlying error.
        error: ComponentError,
    },
    /// The run was cancelled.
    #[error("run cancelled")]
    Cancelled,
    /// A vertex ran more often than the configured cap (runaway cycle).
    #[error("vertex '{0}' exceeded the maximum number of runs (cycle did not terminate)")]
    IterationLimit(String),
    /// Internal invariant violation.
    #[error("internal error: {0}")]
    Internal(String),
    /// The run paused for human input. Returned by [`crate::FlowEngine::run`] / `build`; use
    /// `run_resumable` / `build_resumable` to receive a resumable checkpoint instead.
    #[error("run paused: human input required ({})", .0.request_id)]
    Paused(Box<PauseRequest>),
    /// A feature combination the engine does not support (for example human input inside a loop body).
    #[error("unsupported: {0}")]
    Unsupported(String),
}

impl From<serde_json::Error> for FlowError {
    fn from(e: serde_json::Error) -> Self {
        FlowError::Wire(e.to_string())
    }
}

/// Crate result alias.
pub type Result<T, E = FlowError> = std::result::Result<T, E>;
