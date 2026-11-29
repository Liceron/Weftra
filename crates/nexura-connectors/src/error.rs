//! Connector errors with stable machine-readable codes (port of `errors.py`).

use std::fmt;
use std::time::Duration;

use nexura_core::NexuraError;
use serde_json::Value;

/// Stable error codes surfaced to workflows and agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// Operation parameters failed validation.
    InvalidParams,
    /// Module configuration is missing or unusable.
    InvalidConfig,
    /// A write was requested without an approval grant.
    ApprovalRequired,
    /// Credential reference absent, literal, wrong type or unresolvable.
    MissingCredential,
    /// Destination violates the outbound network policy.
    SsrfBlocked,
    /// Upstream response exceeded the size cap.
    ResponseTooLarge,
    /// Upstream rejected the credential (401/403).
    AuthFailed,
    /// Upstream throttled the request.
    RateLimited,
    /// Upstream error status or unusable body.
    UpstreamError,
    /// Upstream did not answer in time.
    Timeout,
    /// Connection to the upstream failed.
    UpstreamUnavailable,
    /// A write may or may not have been applied.
    IndeterminateEffect,
    /// A required optional backend is not available.
    MissingDependency,
}

impl ErrorCode {
    /// The wire string (`INVALID_PARAMS`, ...).
    pub fn as_str(&self) -> &'static str {
        match self {
            ErrorCode::InvalidParams => "INVALID_PARAMS",
            ErrorCode::InvalidConfig => "INVALID_CONFIG",
            ErrorCode::ApprovalRequired => "APPROVAL_REQUIRED",
            ErrorCode::MissingCredential => "MISSING_CREDENTIAL",
            ErrorCode::SsrfBlocked => "SSRF_BLOCKED",
            ErrorCode::ResponseTooLarge => "RESPONSE_TOO_LARGE",
            ErrorCode::AuthFailed => "AUTH_FAILED",
            ErrorCode::RateLimited => "RATE_LIMITED",
            ErrorCode::UpstreamError => "UPSTREAM_ERROR",
            ErrorCode::Timeout => "TIMEOUT",
            ErrorCode::UpstreamUnavailable => "UPSTREAM_UNAVAILABLE",
            ErrorCode::IndeterminateEffect => "INDETERMINATE_EFFECT",
            ErrorCode::MissingDependency => "MISSING_DEPENDENCY",
        }
    }

    /// Whether the same request may succeed later (rate limit, timeout, unavailable).
    pub fn retryable(&self) -> bool {
        matches!(self, ErrorCode::RateLimited | ErrorCode::Timeout | ErrorCode::UpstreamUnavailable)
    }
}

/// A connector failure. Messages are redacted by [`crate::invoke`] before they surface.
#[derive(Debug, Clone)]
pub struct ConnectorError {
    /// Error code.
    pub code: ErrorCode,
    /// Human-readable message (never contains secrets after redaction).
    pub message: String,
    /// HTTP status for `AuthFailed`.
    pub status: Option<u16>,
    /// Suggested wait for `RateLimited`.
    pub retry_after: Option<Duration>,
    /// Items gathered before a mid-pagination failure.
    pub partial_outputs: Option<Value>,
}

/// Result alias for connector code.
pub type Result<T> = std::result::Result<T, ConnectorError>;

impl fmt::Display for ConnectorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ConnectorError {}

impl ConnectorError {
    /// Build an error with a code and message.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), status: None, retry_after: None, partial_outputs: None }
    }
    /// `INVALID_PARAMS`.
    pub fn invalid_params(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidParams, m)
    }
    /// `INVALID_CONFIG`.
    pub fn invalid_config(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidConfig, m)
    }
    /// `APPROVAL_REQUIRED`.
    pub fn approval_required(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::ApprovalRequired, m)
    }
    /// `MISSING_CREDENTIAL`.
    pub fn missing_credential(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::MissingCredential, m)
    }
    /// `SSRF_BLOCKED`.
    pub fn ssrf(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::SsrfBlocked, m)
    }
    /// `RESPONSE_TOO_LARGE`.
    pub fn too_large(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::ResponseTooLarge, m)
    }
    /// `AUTH_FAILED`.
    pub fn auth_failed(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::AuthFailed, m)
    }
    /// `RATE_LIMITED` with an optional retry hint.
    pub fn rate_limited(m: impl Into<String>, retry_after: Option<Duration>) -> Self {
        let mut e = Self::new(ErrorCode::RateLimited, m);
        e.retry_after = retry_after;
        e
    }
    /// `UPSTREAM_ERROR`.
    pub fn upstream(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::UpstreamError, m)
    }
    /// `TIMEOUT`.
    pub fn timeout(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::Timeout, m)
    }
    /// `UPSTREAM_UNAVAILABLE`.
    pub fn transport(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::UpstreamUnavailable, m)
    }
    /// `INDETERMINATE_EFFECT`.
    pub fn indeterminate(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::IndeterminateEffect, m)
    }
    /// `MISSING_DEPENDENCY`.
    pub fn missing_dependency(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::MissingDependency, m)
    }
    /// Attach partial results.
    pub fn with_partial(mut self, v: Value) -> Self {
        self.partial_outputs = Some(v);
        self
    }

    /// Whether the error is retryable.
    pub fn retryable(&self) -> bool {
        self.code.retryable()
    }

    /// Convert to the shared core error (`ToolExecution` with the code as a message prefix).
    pub fn into_nexura(self, tool: &str) -> NexuraError {
        NexuraError::ToolExecution { tool: tool.to_string(), message: format!("{}: {}", self.code.as_str(), self.message) }
    }
}
