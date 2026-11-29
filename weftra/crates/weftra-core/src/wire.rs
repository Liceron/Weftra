//! Serde model of the Langflow flow JSON.
//!
//! Every struct keeps unknown keys in a flattened `extra` map and every optional key is a
//! [`Maybe`] so that "absent", "explicit null" and "value" survive a round trip:
//! `serde_json::to_value(FlowDoc::from_value(v)?) == v` for Langflow exports.

use std::sync::LazyLock;

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Number, Value};

use crate::error::{FlowError, Result};
use crate::handle::{self, HandleStyle};

/// Three-state optional: key absent, explicit `null`, or a value.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Maybe<T> {
    /// The key is not present.
    #[default]
    Absent,
    /// The key is present with a JSON `null`.
    Null,
    /// The key is present with a value.
    Value(T),
}

impl<T> Maybe<T> {
    /// True when the key is absent (used by `skip_serializing_if`).
    pub fn is_absent(&self) -> bool {
        matches!(self, Maybe::Absent)
    }
    /// The value, if any (null and absent both give `None`).
    pub fn get(&self) -> Option<&T> {
        match self {
            Maybe::Value(v) => Some(v),
            _ => None,
        }
    }
    /// Mutable access to the value, if any.
    pub fn get_mut(&mut self) -> Option<&mut T> {
        match self {
            Maybe::Value(v) => Some(v),
            _ => None,
        }
    }
    /// Convert into a plain option (null and absent give `None`).
    pub fn into_option(self) -> Option<T> {
        match self {
            Maybe::Value(v) => Some(v),
            _ => None,
        }
    }
    /// True when a value is present.
    pub fn is_value(&self) -> bool {
        matches!(self, Maybe::Value(_))
    }
}

impl<T> From<T> for Maybe<T> {
    fn from(v: T) -> Self {
        Maybe::Value(v)
    }
}

impl<T> From<Option<T>> for Maybe<T> {
    fn from(v: Option<T>) -> Self {
        match v {
            Some(v) => Maybe::Value(v),
            None => Maybe::Absent,
        }
    }
}

impl Maybe<bool> {
    /// The boolean, defaulting to `false`.
    pub fn is_true(&self) -> bool {
        matches!(self, Maybe::Value(true))
    }
}

impl Maybe<String> {
    /// The string slice, if present.
    pub fn as_str(&self) -> Option<&str> {
        self.get().map(String::as_str)
    }
}

impl<T> Maybe<Vec<T>> {
    /// The slice, empty when absent or null.
    pub fn as_slice(&self) -> &[T] {
        match self {
            Maybe::Value(v) => v,
            _ => &[],
        }
    }
}

impl<T: Serialize> Serialize for Maybe<T> {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Maybe::Value(v) => v.serialize(s),
            _ => s.serialize_none(),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Maybe<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Ok(match Option::<T>::deserialize(d)? {
            Some(v) => Maybe::Value(v),
            None => Maybe::Null,
        })
    }
}

/// Unknown-key bag.
pub type Extra = Map<String, Value>;

/// Canvas position (numbers kept as `Number` so integer-valued coordinates round-trip).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Position {
    /// X coordinate.
    pub x: Number,
    /// Y coordinate.
    pub y: Number,
    /// Unknown keys.
    #[serde(flatten)]
    pub extra: Extra,
}

impl Position {
    /// Build a position from floats.
    pub fn new(x: f64, y: f64) -> Self {
        Self { x: Number::from_f64(x).unwrap_or_else(|| 0.into()), y: Number::from_f64(y).unwrap_or_else(|| 0.into()), extra: Extra::new() }
    }
}

/// React Flow viewport.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Viewport {
    /// Pan x.
    pub x: Number,
    /// Pan y.
    pub y: Number,
    /// Zoom factor.
    pub zoom: Number,
    /// Unknown keys.
    #[serde(flatten)]
    pub extra: Extra,
}

/// One entry of `node.template`: a field object, or any other JSON (`_type`, note colours, ...).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TemplateEntry {
    /// A template field.
    Field(Box<TemplateField>),
    /// Anything that is not a field object (for example `"_type": "Component"`).
    Other(Value),
}

impl TemplateEntry {
    /// The field, when this entry is one.
    pub fn field(&self) -> Option<&TemplateField> {
        match self {
            TemplateEntry::Field(f) => Some(f),
            TemplateEntry::Other(_) => None,
        }
    }
    /// Mutable field access.
    pub fn field_mut(&mut self) -> Option<&mut TemplateField> {
        match self {
            TemplateEntry::Field(f) => Some(f),
            TemplateEntry::Other(_) => None,
        }
    }
}

/// A template field with every attribute the Langflow frontend knows about.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TemplateField {
    /// Field name.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub name: Maybe<String>,
    /// Label.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub display_name: Maybe<String>,
    /// Wire field type (`str`, `int`, `other`, `table`, ...).
    #[serde(rename = "type", default, skip_serializing_if = "Maybe::is_absent")]
    pub ty: Maybe<String>,
    /// Current value.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub value: Maybe<Value>,
    /// Help text.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub info: Maybe<String>,
    /// Required flag.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub required: Maybe<bool>,
    /// Visible on the node.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub show: Maybe<bool>,
    /// Hidden in the advanced panel.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub advanced: Maybe<bool>,
    /// Dynamic (user-added) field.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub dynamic: Maybe<bool>,
    /// Placeholder text.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub placeholder: Maybe<String>,
    /// Title-case the label.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub title_case: Maybe<bool>,
    /// Python input class (`MessageTextInput`, ...).
    #[serde(rename = "_input_type", default, skip_serializing_if = "Maybe::is_absent")]
    pub input_type: Maybe<String>,
    /// Accepted connection types.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub input_types: Maybe<Vec<String>>,
    /// Value is a list; many edges may target the field.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub list: Maybe<bool>,
    /// Label of the "add" button of list fields.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub list_add_label: Maybe<String>,
    /// Alternate list marker used by handle inputs.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub is_list: Maybe<bool>,
    /// Value is the name of a global variable.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub load_from_db: Maybe<bool>,
    /// Secret field.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub password: Maybe<bool>,
    /// Multi-line text area.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub multiline: Maybe<bool>,
    /// Dropdown / tab options (strings or objects).
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub options: Maybe<Value>,
    /// Dropdown accepts free text.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub combobox: Maybe<bool>,
    /// Dropdown renders as a toggle.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub toggle: Maybe<bool>,
    /// Exposed as a tool argument in tool mode.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub tool_mode: Maybe<bool>,
    /// Trace as input.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub trace_as_input: Maybe<bool>,
    /// Trace as metadata.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub trace_as_metadata: Maybe<bool>,
    /// Tweaks must not override this field.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub override_skip: Maybe<bool>,
    /// Editing triggers a template refresh.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub real_time_refresh: Maybe<bool>,
    /// Shows a refresh button.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub refresh_button: Maybe<bool>,
    /// May be edited through the API.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub api_editable: Maybe<bool>,
    /// Telemetry flag.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub track_in_telemetry: Maybe<bool>,
    /// Numeric range (`{min,max,step,step_type}`).
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub range_spec: Maybe<Value>,
    /// Accepted file extensions.
    #[serde(rename = "fileTypes", default, skip_serializing_if = "Maybe::is_absent")]
    pub file_types: Maybe<Vec<String>>,
    /// Stored path of file fields (tweaks write here).
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub file_path: Maybe<Value>,
    /// Column schema of table fields.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub table_schema: Maybe<Value>,
    /// Group-node proxy (`{id, field}`).
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub proxy: Maybe<Value>,
    /// Unknown attributes (`external_options`, `dialog_inputs`, `model_type`, `filters`, ...).
    #[serde(flatten)]
    pub extra: Extra,
}

impl TemplateField {
    /// Wire type or empty string.
    pub fn type_name(&self) -> &str {
        self.ty.as_str().unwrap_or("")
    }
    /// Accepted connection types (empty when none).
    pub fn input_types_slice(&self) -> &[String] {
        self.input_types.as_slice()
    }
    /// Whether many edges may target this field.
    pub fn is_list_field(&self) -> bool {
        self.list.is_true() || self.is_list.is_true()
    }
    /// Whether the value is a variable name to resolve at build time.
    pub fn is_load_from_db(&self) -> bool {
        self.load_from_db.is_true()
    }
    /// Whether the field holds a secret.
    pub fn is_secret(&self) -> bool {
        self.password.is_true()
    }
    /// The literal value (`Null` when absent).
    pub fn value_or_null(&self) -> Value {
        self.value.get().cloned().unwrap_or(Value::Null)
    }
}

/// One entry of `node.outputs`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct OutputSpec {
    /// Output (handle) name.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub name: Maybe<String>,
    /// Label.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub display_name: Maybe<String>,
    /// Python method name; the registry key for the implementation.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub method: Maybe<String>,
    /// Type names.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub types: Maybe<Vec<String>>,
    /// Currently selected type.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub selected: Maybe<String>,
    /// Reuse a computed value within a run.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub cache: Maybe<bool>,
    /// Loop output (feeds a loop body).
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub allows_loop: Maybe<bool>,
    /// Types accepted when fed back.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub loop_types: Maybe<Vec<String>>,
    /// UI shows every output without a dropdown.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub group_outputs: Maybe<bool>,
    /// May become a tool.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub tool_mode: Maybe<bool>,
    /// Hidden in the UI.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub hidden: Maybe<bool>,
    /// Inputs the method reads.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub required_inputs: Maybe<Vec<String>>,
    /// Extra options.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub options: Maybe<Value>,
    /// Sentinel value (`"__UNDEFINED__"`).
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub value: Maybe<Value>,
    /// Help text.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub info: Maybe<String>,
    /// Unknown keys.
    #[serde(flatten)]
    pub extra: Extra,
}

impl OutputSpec {
    /// Output name or empty string.
    pub fn name_str(&self) -> &str {
        self.name.as_str().unwrap_or("")
    }
    /// Method name or empty string.
    pub fn method_str(&self) -> &str {
        self.method.as_str().unwrap_or("")
    }
    /// Type names.
    pub fn types_slice(&self) -> &[String] {
        self.types.as_slice()
    }
    /// Cache flag (Langflow default true when absent).
    pub fn caches(&self) -> bool {
        !matches!(self.cache, Maybe::Value(false))
    }
    /// Loop output flag.
    pub fn is_loop_output(&self) -> bool {
        self.allows_loop.is_true()
    }
}

/// The frontend node (`data.node`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct FrontendNode {
    /// Template fields in order, plus `_type`/`code`.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub template: Maybe<IndexMap<String, TemplateEntry>>,
    /// Outputs.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub outputs: Maybe<Vec<OutputSpec>>,
    /// Union of output type names.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub base_classes: Maybe<Vec<String>>,
    /// Label.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub display_name: Maybe<String>,
    /// Description.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub description: Maybe<String>,
    /// Documentation URL.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub documentation: Maybe<String>,
    /// Icon name.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub icon: Maybe<String>,
    /// Field display order.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub field_order: Maybe<Vec<String>>,
    /// Beta badge.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub beta: Maybe<bool>,
    /// Legacy badge.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub legacy: Maybe<bool>,
    /// Frozen: cache the build result and skip rebuilds.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub frozen: Maybe<bool>,
    /// Pinned in the UI.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub pinned: Maybe<bool>,
    /// User edited the component code.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub edited: Maybe<bool>,
    /// Tool mode switched on.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub tool_mode: Maybe<bool>,
    /// Minimised node.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub minimized: Maybe<bool>,
    /// Legacy output types.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub output_types: Maybe<Vec<String>>,
    /// Conditional path names.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub conditional_paths: Maybe<Vec<Value>>,
    /// Custom fields (`{template: [...]}` for Prompt).
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub custom_fields: Maybe<Value>,
    /// `{code_hash, module, component_class_name, ...}`.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub metadata: Maybe<Value>,
    /// Input marker forced by the node.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub is_input: Maybe<bool>,
    /// Output marker forced by the node.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub is_output: Maybe<bool>,
    /// Unknown keys (`lf_version`, `priority`, `last_updated`, group `flow`, ...).
    #[serde(flatten)]
    pub extra: Extra,
}

static EMPTY_TEMPLATE: LazyLock<IndexMap<String, TemplateEntry>> = LazyLock::new(IndexMap::new);

impl FrontendNode {
    /// The template map (empty when absent).
    pub fn template(&self) -> &IndexMap<String, TemplateEntry> {
        self.template.get().unwrap_or(&EMPTY_TEMPLATE)
    }
    /// Mutable template map, creating it when needed.
    pub fn template_mut(&mut self) -> &mut IndexMap<String, TemplateEntry> {
        if !self.template.is_value() {
            self.template = Maybe::Value(IndexMap::new());
        }
        self.template.get_mut().expect("template just created")
    }
    /// A template field by name.
    pub fn field(&self, name: &str) -> Option<&TemplateField> {
        self.template().get(name).and_then(TemplateEntry::field)
    }
    /// Mutable template field by name.
    pub fn field_mut(&mut self, name: &str) -> Option<&mut TemplateField> {
        self.template_mut().get_mut(name).and_then(TemplateEntry::field_mut)
    }
    /// Iterate fields (skipping `_type` and other non-field entries).
    pub fn fields(&self) -> impl Iterator<Item = (&String, &TemplateField)> {
        self.template().iter().filter_map(|(k, v)| v.field().map(|f| (k, f)))
    }
    /// The `_type` marker (`Component`, `CustomComponent`, ...).
    pub fn template_type(&self) -> Option<&str> {
        match self.template().get("_type") {
            Some(TemplateEntry::Other(Value::String(s))) => Some(s.as_str()),
            _ => None,
        }
    }
    /// Outputs as a slice.
    pub fn outputs(&self) -> &[OutputSpec] {
        self.outputs.as_slice()
    }
    /// Frozen flag.
    pub fn is_frozen(&self) -> bool {
        self.frozen.is_true()
    }
    /// `metadata.<key>` as a string.
    pub fn metadata_str(&self, key: &str) -> Option<&str> {
        self.metadata.get().and_then(|m| m.get(key)).and_then(Value::as_str)
    }
}

/// `node.data`: the component id/type and the frontend node.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct NodeData {
    /// Node id (must equal the wrapper id).
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub id: Maybe<String>,
    /// Component type name: the registry key.
    #[serde(rename = "type", default, skip_serializing_if = "Maybe::is_absent")]
    pub component: Maybe<String>,
    /// The self-describing template.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub node: Maybe<FrontendNode>,
    /// Output currently displayed by the UI.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub selected_output: Maybe<String>,
    /// Collapsed flag (UI).
    #[serde(rename = "showNode", default, skip_serializing_if = "Maybe::is_absent")]
    pub show_node: Maybe<bool>,
    /// Unknown keys (`display_name`, `description`, `buildStatus`, ...).
    #[serde(flatten)]
    pub extra: Extra,
}

static EMPTY_NODE: LazyLock<FrontendNode> = LazyLock::new(FrontendNode::default);

impl NodeData {
    /// The frontend node (empty when absent).
    pub fn frontend(&self) -> &FrontendNode {
        self.node.get().unwrap_or(&EMPTY_NODE)
    }
    /// Mutable frontend node, creating it when needed.
    pub fn frontend_mut(&mut self) -> &mut FrontendNode {
        if !self.node.is_value() {
            self.node = Maybe::Value(FrontendNode::default());
        }
        self.node.get_mut().expect("node just created")
    }
}

/// Kind of canvas node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind {
    /// A component node (`genericNode`, the default when `type` is absent).
    Generic,
    /// A sticky note, skipped by the engine.
    Note,
    /// Any other React Flow node type.
    Other(String),
}

/// A React Flow node wrapper.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeDoc {
    /// Node id (`<ComponentName>-<nanoid5>`).
    pub id: String,
    /// `genericNode` or `noteNode`.
    #[serde(rename = "type", default, skip_serializing_if = "Maybe::is_absent")]
    pub node_type: Maybe<String>,
    /// Canvas position.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub position: Maybe<Position>,
    /// Node payload.
    pub data: NodeData,
    /// UI cache keys (`measured`, `selected`, `dragging`, ...) and anything unknown.
    #[serde(flatten)]
    pub extra: Extra,
}

impl NodeDoc {
    /// Node kind.
    pub fn kind(&self) -> NodeKind {
        match self.node_type.as_str() {
            None | Some("genericNode") => NodeKind::Generic,
            Some("noteNode") => NodeKind::Note,
            Some(o) => NodeKind::Other(o.to_owned()),
        }
    }
    /// Component type: `data.type`, else the id prefix before the first `-`.
    pub fn component_type(&self) -> String {
        self.data.component.as_str().map(str::to_owned).unwrap_or_else(|| self.id.split('-').next().unwrap_or("").to_owned())
    }
    /// Display name from `data.node.display_name`, else `data.display_name`.
    pub fn display_name(&self) -> Option<&str> {
        self.data.frontend().display_name.as_str().or_else(|| self.data.extra.get("display_name").and_then(Value::as_str))
    }
}

/// Source handle (`edge.data.sourceHandle`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SourceHandle {
    /// Component type of the source node.
    #[serde(rename = "dataType", default, skip_serializing_if = "Maybe::is_absent")]
    pub data_type: Maybe<String>,
    /// Source node id.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub id: Maybe<String>,
    /// Output name.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub name: Maybe<String>,
    /// Output types.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub output_types: Maybe<Vec<String>>,
    /// Legacy base classes.
    #[serde(rename = "baseClasses", default, skip_serializing_if = "Maybe::is_absent")]
    pub base_classes: Maybe<Vec<String>>,
    /// Legacy conditional path.
    #[serde(rename = "conditionalPath", default, skip_serializing_if = "Maybe::is_absent")]
    pub conditional_path: Maybe<Value>,
    /// Unknown keys.
    #[serde(flatten)]
    pub extra: Extra,
}

impl SourceHandle {
    /// Build a handle.
    pub fn new(data_type: &str, id: &str, name: &str, output_types: &[&str]) -> Self {
        Self {
            data_type: Maybe::Value(data_type.into()),
            id: Maybe::Value(id.into()),
            name: Maybe::Value(name.into()),
            output_types: Maybe::Value(output_types.iter().map(|s| (*s).to_owned()).collect()),
            ..Self::default()
        }
    }
    /// Output name or empty string.
    pub fn name_str(&self) -> &str {
        self.name.as_str().unwrap_or("")
    }
}

/// Target handle (`edge.data.targetHandle`): either a field handle or a loop handle.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TargetHandle {
    /// Target field (field handles).
    #[serde(rename = "fieldName", default, skip_serializing_if = "Maybe::is_absent")]
    pub field_name: Maybe<String>,
    /// Target node id.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub id: Maybe<String>,
    /// Accepted types (`null` means "compare against `type`").
    #[serde(rename = "inputTypes", default, skip_serializing_if = "Maybe::is_absent")]
    pub input_types: Maybe<Vec<String>>,
    /// Field wire type (field handles).
    #[serde(rename = "type", default, skip_serializing_if = "Maybe::is_absent")]
    pub ty: Maybe<String>,
    /// Group proxy.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub proxy: Maybe<Value>,
    /// Loop handles: component type.
    #[serde(rename = "dataType", default, skip_serializing_if = "Maybe::is_absent")]
    pub data_type: Maybe<String>,
    /// Loop handles: the loop output name.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub name: Maybe<String>,
    /// Loop handles: output types.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub output_types: Maybe<Vec<String>>,
    /// Unknown keys.
    #[serde(flatten)]
    pub extra: Extra,
}

impl TargetHandle {
    /// Build a field handle.
    pub fn field(field_name: &str, id: &str, input_types: &[&str], ty: &str) -> Self {
        Self {
            field_name: Maybe::Value(field_name.into()),
            id: Maybe::Value(id.into()),
            input_types: Maybe::Value(input_types.iter().map(|s| (*s).to_owned()).collect()),
            ty: Maybe::Value(ty.into()),
            ..Self::default()
        }
    }
    /// Loop target handle (built from the loop component's `allows_loop` output).
    pub fn is_loop(&self) -> bool {
        self.name.is_value() && !self.field_name.is_value()
    }
    /// The parameter the edge feeds: `fieldName`, or `name` for loop handles.
    pub fn param(&self) -> &str {
        self.field_name.as_str().or_else(|| self.name.as_str()).unwrap_or("")
    }
    /// Types the target accepts (`inputTypes`, or `output_types` for loop handles).
    pub fn accepted_types(&self) -> Option<&[String]> {
        match &self.input_types {
            Maybe::Value(v) => Some(v),
            _ if self.is_loop() => Some(self.output_types.as_slice()),
            _ => None,
        }
    }
}

/// `edge.data`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct EdgeData {
    /// Authoritative source handle.
    #[serde(rename = "sourceHandle", default, skip_serializing_if = "Maybe::is_absent")]
    pub source_handle: Maybe<SourceHandle>,
    /// Authoritative target handle.
    #[serde(rename = "targetHandle", default, skip_serializing_if = "Maybe::is_absent")]
    pub target_handle: Maybe<TargetHandle>,
    /// Unknown keys.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A React Flow edge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgeDoc {
    /// Opaque edge id (never parsed).
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub id: Maybe<String>,
    /// Source node id.
    pub source: String,
    /// Target node id.
    pub target: String,
    /// `œ`-escaped source handle string (or a legacy pipe string).
    #[serde(rename = "sourceHandle", default, skip_serializing_if = "Maybe::is_absent")]
    pub source_handle: Maybe<String>,
    /// `œ`-escaped target handle string (or a legacy pipe string).
    #[serde(rename = "targetHandle", default, skip_serializing_if = "Maybe::is_absent")]
    pub target_handle: Maybe<String>,
    /// Handle objects; authoritative when present.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub data: Maybe<EdgeData>,
    /// UI keys (`animated`, `className`, `selected`) and anything unknown.
    #[serde(flatten)]
    pub extra: Extra,
}

/// Handles resolved from an edge by the rules of the compatibility plan.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedEdge {
    /// Source handle.
    pub source: SourceHandle,
    /// Target handle.
    pub target: TargetHandle,
    /// True when only legacy pipe handles were available (no type validation).
    pub legacy: bool,
}

impl EdgeDoc {
    /// Resolve the handles: `data` first, then the `œ` strings, then the legacy pipe form.
    pub fn resolve(&self) -> Result<ResolvedEdge> {
        if let Some(d) = self.data.get() {
            if let (Some(s), Some(t)) = (d.source_handle.get(), d.target_handle.get()) {
                return Ok(ResolvedEdge { source: s.clone(), target: t.clone(), legacy: false });
            }
        }
        let (Some(sh), Some(th)) = (self.source_handle.as_str(), self.target_handle.as_str()) else {
            return Err(FlowError::Wire(format!("edge {}->{} has neither data nor handle strings", self.source, self.target)));
        };
        match (handle::decode_source_handle(sh), handle::decode_target_handle(th)) {
            (Ok(s), Ok(t)) => Ok(ResolvedEdge { source: s, target: t, legacy: false }),
            _ => {
                let lt = handle::parse_legacy_handle(th)
                    .ok_or_else(|| FlowError::Wire(format!("edge {}->{}: unparseable target handle", self.source, self.target)))?;
                let ls = handle::parse_legacy_handle(sh);
                let source = SourceHandle {
                    data_type: Maybe::Value(self.source.split('-').next().unwrap_or("").to_owned()),
                    id: Maybe::Value(self.source.clone()),
                    base_classes: Maybe::Value(ls.map(|l| l.types).unwrap_or_default()),
                    ..SourceHandle::default()
                };
                let target = TargetHandle {
                    field_name: lt.param.map(Maybe::Value).unwrap_or_default(),
                    id: Maybe::Value(self.target.clone()),
                    ..TargetHandle::default()
                };
                Ok(ResolvedEdge { source, target, legacy: true })
            }
        }
    }

    /// Rewrite `data`, the handle strings and the edge id to the canonical form (importer step 3).
    pub fn canonicalize(&mut self, id_prefix: &str, style: HandleStyle) -> Result<()> {
        let r = self.resolve()?;
        if r.legacy {
            return Ok(());
        }
        self.source_handle = Maybe::Value(handle::encode_source_handle(&r.source, style));
        self.target_handle = Maybe::Value(handle::encode_target_handle(&r.target, style));
        self.id = Maybe::Value(handle::edge_id(id_prefix, &self.source, &r.source, &self.target, &r.target));
        let mut d = self.data.get().cloned().unwrap_or_default();
        d.source_handle = Maybe::Value(r.source);
        d.target_handle = Maybe::Value(r.target);
        self.data = Maybe::Value(d);
        Ok(())
    }
}

/// `flow.data`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlowData {
    /// Nodes.
    pub nodes: Vec<NodeDoc>,
    /// Edges.
    pub edges: Vec<EdgeDoc>,
    /// Canvas viewport (UI only).
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub viewport: Maybe<Viewport>,
    /// Unknown keys.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A flow export (envelope plus graph).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlowDoc {
    /// Flow id.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub id: Maybe<String>,
    /// Name.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub name: Maybe<String>,
    /// Description.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub description: Maybe<String>,
    /// Saved component rather than a runnable flow.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub is_component: Maybe<bool>,
    /// URL alias.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub endpoint_name: Maybe<String>,
    /// Tags.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub tags: Maybe<Vec<String>>,
    /// Langflow version that last ran the flow.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub last_tested_version: Maybe<String>,
    /// UI lock.
    #[serde(default, skip_serializing_if = "Maybe::is_absent")]
    pub locked: Maybe<bool>,
    /// The graph.
    pub data: FlowData,
    /// Unknown keys (`icon`, `webhook`, `mcp_enabled`, ...).
    #[serde(flatten)]
    pub extra: Extra,
}

impl FlowDoc {
    /// Parse a flow export.
    pub fn from_value(v: Value) -> Result<Self> {
        Ok(serde_json::from_value(v)?)
    }
    /// Parse from text.
    pub fn from_json_str(s: &str) -> Result<Self> {
        Ok(serde_json::from_str(s)?)
    }
    /// Serialise back to JSON.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
    /// Wrap a bare `{nodes, edges, viewport}` graph in an envelope.
    pub fn from_graph(name: &str, data: FlowData) -> Self {
        Self {
            id: Maybe::Absent,
            name: Maybe::Value(name.into()),
            description: Maybe::Absent,
            is_component: Maybe::Value(false),
            endpoint_name: Maybe::Absent,
            tags: Maybe::Absent,
            last_tested_version: Maybe::Absent,
            locked: Maybe::Absent,
            data,
            extra: Extra::new(),
        }
    }
}

/// Item produced by [`parse_import`].
#[derive(Debug, Clone, PartialEq)]
pub enum ImportItem {
    /// A runnable flow.
    Flow(Box<FlowDoc>),
    /// A single saved component (`is_component: true`, `data` is one node); kept raw.
    Component(Value),
}

/// Accept `{flow}`, `{flows: [...]}`, a bare `{nodes, edges}` graph or a single-component export.
pub fn parse_import(v: Value) -> Result<Vec<ImportItem>> {
    let Value::Object(map) = &v else {
        return Err(FlowError::Wire("import payload must be a JSON object".into()));
    };
    if let Some(Value::Array(flows)) = map.get("flows") {
        let mut out = Vec::new();
        for f in flows.clone() {
            out.extend(parse_import(f)?);
        }
        return Ok(out);
    }
    if map.contains_key("nodes") && map.contains_key("edges") && !map.contains_key("data") {
        let data: FlowData = serde_json::from_value(v)?;
        return Ok(vec![ImportItem::Flow(Box::new(FlowDoc::from_graph("Imported flow", data)))]);
    }
    let is_component = map.get("is_component").and_then(Value::as_bool).unwrap_or(false);
    let has_graph = map.get("data").and_then(|d| d.get("nodes")).is_some();
    if is_component && !has_graph {
        return Ok(vec![ImportItem::Component(v)]);
    }
    Ok(vec![ImportItem::Flow(Box::new(FlowDoc::from_value(v)?))])
}
