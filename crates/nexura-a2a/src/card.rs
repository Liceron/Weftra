//! Agent card types (spec section 4.4).

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::protocol::{BINDING, PROTOCOL_VERSION};

/// One transport an agent is reachable on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInterface {
    /// Endpoint URL.
    pub url: String,
    /// Binding name (`JSONRPC`).
    pub protocol_binding: String,
    /// Protocol version spoken on this interface.
    pub protocol_version: String,
    /// Optional tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
}

impl AgentInterface {
    /// A 1.0 JSON-RPC interface at `url`.
    pub fn jsonrpc(url: impl Into<String>) -> Self {
        Self { url: url.into(), protocol_binding: BINDING.into(), protocol_version: PROTOCOL_VERSION.into(), tenant: None }
    }
}

/// Optional protocol features.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    /// SSE streaming supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<bool>,
    /// Push notifications supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_notifications: Option<bool>,
    /// Extended card supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extended_agent_card: Option<bool>,
    /// Declared extensions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<Value>,
}

/// A skill the agent advertises.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSkill {
    /// Skill id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// What the skill does.
    #[serde(default)]
    pub description: String,
    /// Tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Example prompts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<String>,
    /// Input media types.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_modes: Vec<String>,
    /// Output media types.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_modes: Vec<String>,
}

impl AgentSkill {
    /// A skill with id, name, description and tags.
    pub fn new(id: impl Into<String>, name: impl Into<String>, description: impl Into<String>, tags: Vec<String>) -> Self {
        Self { id: id.into(), name: name.into(), description: description.into(), tags, examples: vec![], input_modes: vec![], output_modes: vec![] }
    }
}

/// A detached JWS over the canonical card (spec section 8.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentCardSignature {
    /// base64url JWS protected header (`alg`, `kid`, `typ`, optional `jku`).
    pub protected: String,
    /// base64url signature.
    pub signature: String,
    /// Unprotected header values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<Map<String, Value>>,
}

/// The self-describing manifest served at `/.well-known/agent-card.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCard {
    /// Agent name.
    pub name: String,
    /// Agent description.
    #[serde(default)]
    pub description: String,
    /// The agent's own version (not the protocol version).
    #[serde(default)]
    pub version: String,
    /// Reachable interfaces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_interfaces: Vec<AgentInterface>,
    /// Documentation URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation_url: Option<String>,
    /// Capabilities.
    #[serde(default)]
    pub capabilities: AgentCapabilities,
    /// Security schemes by name (opaque JSON).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub security_schemes: Map<String, Value>,
    /// Security requirements (opaque JSON).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub security_requirements: Vec<Value>,
    /// Default input media types.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_input_modes: Vec<String>,
    /// Default output media types.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_output_modes: Vec<String>,
    /// Skills.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<AgentSkill>,
    /// Signatures over the canonical card.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<AgentCardSignature>,
    /// Fields this crate does not model (kept so a fetched card round-trips, e.g. 0.3 `url`).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl AgentCard {
    /// The `securitySchemes` / `securityRequirements` pair advertising HTTP bearer auth.
    pub fn bearer_security() -> (Map<String, Value>, Vec<Value>) {
        let mut schemes = Map::new();
        schemes.insert("bearer".into(), json!({"httpAuthSecurityScheme": {"scheme": "Bearer"}}));
        (schemes, vec![json!({"schemes": {"bearer": {"list": []}}})])
    }
}
