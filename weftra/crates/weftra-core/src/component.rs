//! The component system: templates (what the frontend renders), the [`Component`] trait and the
//! per-build [`ComponentContext`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use crate::error::ComponentError;
use crate::events::{BuildEvent, EventSink};
use crate::hitl::PauseRequest;
use crate::util;
use crate::value::{Data, FlowValue, LfMessage, Secret, Table};
use crate::wire::{FrontendNode, Maybe, OutputSpec, TemplateEntry, TemplateField};

// ---------------------------------------------------------------------------------------------
// Template metadata
// ---------------------------------------------------------------------------------------------

/// Numeric range of int/float/slider inputs.
#[derive(Debug, Clone, PartialEq)]
pub struct RangeSpec {
    /// Minimum.
    pub min: f64,
    /// Maximum.
    pub max: f64,
    /// Step.
    pub step: f64,
}

/// Langflow input kinds. Each maps to a Python input class name, a wire `type` and default
/// connection types (see spec 3.2).
#[derive(Debug, Clone, PartialEq)]
pub enum InputKind {
    /// `StrInput`.
    Str,
    /// `MessageTextInput`.
    MessageText,
    /// `MessageInput`.
    Message,
    /// `MultilineInput`.
    Multiline,
    /// `SecretStrInput` (password, `load_from_db`).
    SecretStr,
    /// `MultilineSecretInput`.
    MultilineSecret,
    /// `DropdownInput`.
    Dropdown {
        /// Options.
        options: Vec<String>,
        /// Free text allowed.
        combobox: bool,
        /// Render as toggle.
        toggle: bool,
    },
    /// `IntInput`.
    Int {
        /// Optional range.
        range: Option<RangeSpec>,
    },
    /// `FloatInput`.
    Float {
        /// Optional range.
        range: Option<RangeSpec>,
    },
    /// `SliderInput`.
    Slider {
        /// Range.
        range: RangeSpec,
    },
    /// `BoolInput`.
    Bool,
    /// `HandleInput`: a pure connection handle.
    Handle {
        /// Accepted types.
        types: Vec<String>,
    },
    /// `DataInput` (`["Data","JSON"]` handle).
    DataInput,
    /// `DataFrameInput` (`["DataFrame","Table"]` handle).
    DataFrameInput,
    /// `TableInput` (rows editor, list).
    Table {
        /// Column schema entries.
        schema: Vec<Value>,
    },
    /// `DictInput`.
    Dict,
    /// `NestedDictInput`.
    NestedDict,
    /// `FileInput`.
    File {
        /// Accepted extensions.
        file_types: Vec<String>,
    },
    /// `PromptInput` / `MustachePromptInput`.
    Prompt {
        /// `{{var}}` syntax.
        mustache: bool,
    },
    /// `CodeInput`.
    Code,
    /// `TabInput`.
    Tab {
        /// Options.
        options: Vec<String>,
    },
    /// `MultiselectInput`.
    Multiselect {
        /// Options.
        options: Vec<String>,
    },
    /// `ToolsInput`.
    Tools,
    /// `ModelInput`.
    Model {
        /// `language` or `embedding`.
        model_type: String,
    },
    /// `SortableListInput`.
    SortableList {
        /// Options.
        options: Vec<Value>,
    },
    /// `QueryInput`.
    Query,
    /// Any other input class: `(class name, wire type)`.
    Other {
        /// `_input_type` class name.
        class: String,
        /// Wire `type`.
        wire_type: String,
    },
}

impl InputKind {
    /// The Python class name stored in `_input_type`.
    pub fn class_name(&self) -> String {
        match self {
            InputKind::Str => "StrInput",
            InputKind::MessageText => "MessageTextInput",
            InputKind::Message => "MessageInput",
            InputKind::Multiline => "MultilineInput",
            InputKind::SecretStr => "SecretStrInput",
            InputKind::MultilineSecret => "MultilineSecretInput",
            InputKind::Dropdown { .. } => "DropdownInput",
            InputKind::Int { .. } => "IntInput",
            InputKind::Float { .. } => "FloatInput",
            InputKind::Slider { .. } => "SliderInput",
            InputKind::Bool => "BoolInput",
            InputKind::Handle { .. } => "HandleInput",
            InputKind::DataInput => "DataInput",
            InputKind::DataFrameInput => "DataFrameInput",
            InputKind::Table { .. } => "TableInput",
            InputKind::Dict => "DictInput",
            InputKind::NestedDict => "NestedDictInput",
            InputKind::File { .. } => "FileInput",
            InputKind::Prompt { mustache: false } => "PromptInput",
            InputKind::Prompt { mustache: true } => "MustachePromptInput",
            InputKind::Code => "CodeInput",
            InputKind::Tab { .. } => "TabInput",
            InputKind::Multiselect { .. } => "MultiselectInput",
            InputKind::Tools => "ToolsInput",
            InputKind::Model { .. } => "ModelInput",
            InputKind::SortableList { .. } => "SortableListInput",
            InputKind::Query => "QueryInput",
            InputKind::Other { class, .. } => return class.clone(),
        }
        .to_owned()
    }

    /// The wire `type` of the template field.
    pub fn wire_type(&self) -> String {
        match self {
            InputKind::Str
            | InputKind::MessageText
            | InputKind::Message
            | InputKind::Multiline
            | InputKind::SecretStr
            | InputKind::MultilineSecret
            | InputKind::Dropdown { .. }
            | InputKind::Multiselect { .. } => "str",
            InputKind::Int { .. } => "int",
            InputKind::Float { .. } => "float",
            InputKind::Slider { .. } => "slider",
            InputKind::Bool => "bool",
            InputKind::Handle { .. } | InputKind::DataInput | InputKind::DataFrameInput => "other",
            InputKind::Table { .. } => "table",
            InputKind::Dict => "dict",
            InputKind::NestedDict => "NestedDict",
            InputKind::File { .. } => "file",
            InputKind::Prompt { mustache: false } => "prompt",
            InputKind::Prompt { mustache: true } => "mustache",
            InputKind::Code => "code",
            InputKind::Tab { .. } => "tab",
            InputKind::Tools => "tools",
            InputKind::Model { .. } => "model",
            InputKind::SortableList { .. } => "sortableList",
            InputKind::Query => "query",
            InputKind::Other { wire_type, .. } => return wire_type.clone(),
        }
        .to_owned()
    }

    /// Default connection types (`input_types`); `None` means "not emitted".
    pub fn default_input_types(&self) -> Option<Vec<String>> {
        let v = |xs: &[&str]| Some(xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        match self {
            InputKind::MessageText | InputKind::Message | InputKind::Multiline => v(&["Message"]),
            InputKind::SecretStr | InputKind::MultilineSecret => v(&[]),
            InputKind::Handle { types } => Some(types.clone()),
            InputKind::DataInput => v(&["Data", "JSON"]),
            InputKind::DataFrameInput | InputKind::Table { .. } => v(&["DataFrame", "Table"]),
            _ => None,
        }
    }

    fn default_value(&self) -> Value {
        match self {
            InputKind::Int { .. } => json!(0),
            InputKind::Float { .. } | InputKind::Slider { .. } => json!(0.0),
            InputKind::Bool => json!(false),
            InputKind::Dict | InputKind::NestedDict => json!({}),
            InputKind::Table { .. } | InputKind::Tools | InputKind::Multiselect { .. } => json!([]),
            InputKind::Handle { .. } | InputKind::DataInput | InputKind::DataFrameInput | InputKind::Model { .. } => json!(""),
            _ => json!(""),
        }
    }
}

/// One input of a component.
#[derive(Debug, Clone, PartialEq)]
pub struct InputSpec {
    /// Field name (also the attribute name read by the component).
    pub name: String,
    /// Label.
    pub display_name: String,
    /// Kind.
    pub kind: InputKind,
    /// Default value; `None` uses the kind default.
    pub value: Option<Value>,
    /// Help text.
    pub info: String,
    /// Required.
    pub required: bool,
    /// Advanced panel.
    pub advanced: bool,
    /// Many edges may feed the field.
    pub list: bool,
    /// Exposed as tool argument in tool mode.
    pub tool_mode: bool,
    /// Value is a variable name (defaults on for secrets).
    pub load_from_db: bool,
    /// Editing triggers a template refresh.
    pub real_time_refresh: bool,
    /// Override the kind's connection types.
    pub input_types: Option<Vec<String>>,
    /// Placeholder text.
    pub placeholder: String,
    /// Hidden on the node.
    pub hidden: bool,
    /// Extra template attributes written last (`options` of picker inputs, `refresh_button`,
    /// `table_schema` details, `dynamic`, ...); they override the kind's defaults.
    pub extra: Map<String, Value>,
}

impl InputSpec {
    /// A new input of the given kind.
    pub fn new(name: &str, display_name: &str, kind: InputKind) -> Self {
        let load_from_db = matches!(kind, InputKind::SecretStr);
        Self {
            name: name.into(),
            display_name: display_name.into(),
            kind,
            value: None,
            info: String::new(),
            required: false,
            advanced: false,
            list: false,
            tool_mode: false,
            load_from_db,
            real_time_refresh: false,
            input_types: None,
            placeholder: String::new(),
            hidden: false,
            extra: Map::new(),
        }
    }
    /// Set an extra template attribute (see [`InputSpec::extra`]).
    pub fn attr(mut self, key: &str, value: Value) -> Self {
        self.extra.insert(key.to_owned(), value);
        self
    }
    /// Hide the field on the node (`show: false`).
    pub fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }
    /// `MessageTextInput`.
    pub fn message_text(name: &str, display_name: &str) -> Self {
        Self::new(name, display_name, InputKind::MessageText)
    }
    /// `MessageInput`.
    pub fn message(name: &str, display_name: &str) -> Self {
        Self::new(name, display_name, InputKind::Message)
    }
    /// `MultilineInput`.
    pub fn multiline(name: &str, display_name: &str) -> Self {
        Self::new(name, display_name, InputKind::Multiline)
    }
    /// `StrInput`.
    pub fn str(name: &str, display_name: &str) -> Self {
        Self::new(name, display_name, InputKind::Str)
    }
    /// `SecretStrInput`.
    pub fn secret(name: &str, display_name: &str) -> Self {
        Self::new(name, display_name, InputKind::SecretStr)
    }
    /// `DropdownInput`.
    pub fn dropdown(name: &str, display_name: &str, options: &[&str]) -> Self {
        Self::new(name, display_name, InputKind::Dropdown { options: options.iter().map(|s| (*s).to_owned()).collect(), combobox: false, toggle: false })
    }
    /// `IntInput`.
    pub fn int(name: &str, display_name: &str) -> Self {
        Self::new(name, display_name, InputKind::Int { range: None })
    }
    /// `FloatInput`.
    pub fn float(name: &str, display_name: &str) -> Self {
        Self::new(name, display_name, InputKind::Float { range: None })
    }
    /// `BoolInput`.
    pub fn bool(name: &str, display_name: &str) -> Self {
        Self::new(name, display_name, InputKind::Bool)
    }
    /// `SliderInput`.
    pub fn slider(name: &str, display_name: &str, min: f64, max: f64, step: f64) -> Self {
        Self::new(name, display_name, InputKind::Slider { range: RangeSpec { min, max, step } })
    }
    /// `HandleInput` accepting the given types.
    pub fn handle(name: &str, display_name: &str, types: &[&str]) -> Self {
        Self::new(name, display_name, InputKind::Handle { types: types.iter().map(|s| (*s).to_owned()).collect() })
    }
    /// `DataInput`.
    pub fn data(name: &str, display_name: &str) -> Self {
        Self::new(name, display_name, InputKind::DataInput)
    }
    /// `TableInput`.
    pub fn table(name: &str, display_name: &str) -> Self {
        let mut s = Self::new(name, display_name, InputKind::Table { schema: vec![] });
        s.list = true;
        s
    }
    /// `DictInput`.
    pub fn dict(name: &str, display_name: &str) -> Self {
        Self::new(name, display_name, InputKind::Dict)
    }
    /// `FileInput`.
    pub fn file(name: &str, display_name: &str, file_types: &[&str]) -> Self {
        Self::new(name, display_name, InputKind::File { file_types: file_types.iter().map(|s| (*s).to_owned()).collect() })
    }
    /// Default value.
    pub fn value(mut self, v: Value) -> Self {
        self.value = Some(v);
        self
    }
    /// Help text.
    pub fn info(mut self, s: &str) -> Self {
        self.info = s.into();
        self
    }
    /// Mark required.
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }
    /// Put in the advanced panel.
    pub fn advanced(mut self) -> Self {
        self.advanced = true;
        self
    }
    /// Many edges may feed the field.
    pub fn list(mut self) -> Self {
        self.list = true;
        self
    }
    /// Expose as a tool argument.
    pub fn tool_mode(mut self) -> Self {
        self.tool_mode = true;
        self
    }
    /// Trigger a template refresh on edit.
    pub fn real_time_refresh(mut self) -> Self {
        self.real_time_refresh = true;
        self
    }
    /// Override the connection types.
    pub fn with_input_types(mut self, types: &[&str]) -> Self {
        self.input_types = Some(types.iter().map(|s| (*s).to_owned()).collect());
        self
    }

    /// Render the template field exactly as the Langflow frontend expects it.
    pub fn to_template_field(&self) -> TemplateField {
        let mut f = TemplateField {
            name: self.name.clone().into(),
            display_name: self.display_name.clone().into(),
            ty: self.kind.wire_type().into(),
            value: self.value.clone().unwrap_or_else(|| self.kind.default_value()).into(),
            info: self.info.clone().into(),
            required: self.required.into(),
            show: (!self.hidden).into(),
            advanced: self.advanced.into(),
            dynamic: false.into(),
            placeholder: self.placeholder.clone().into(),
            title_case: false.into(),
            input_type: self.kind.class_name().into(),
            list: self.list.into(),
            override_skip: false.into(),
            track_in_telemetry: false.into(),
            tool_mode: self.tool_mode.into(),
            ..TemplateField::default()
        };
        let input_types = self.input_types.clone().or_else(|| self.kind.default_input_types());
        if let Some(it) = input_types {
            f.input_types = it.into();
        }
        if self.list {
            f.list_add_label = "Add More".to_owned().into();
        }
        if matches!(self.kind, InputKind::MessageText | InputKind::Message | InputKind::Multiline | InputKind::Str | InputKind::SecretStr) {
            f.load_from_db = self.load_from_db.into();
            f.trace_as_input = matches!(self.kind, InputKind::MessageText | InputKind::Message | InputKind::Multiline).into();
        }
        if matches!(self.kind, InputKind::MessageText | InputKind::Message | InputKind::Multiline | InputKind::Dropdown { .. } | InputKind::Bool | InputKind::Int { .. }) {
            f.trace_as_metadata = true.into();
        }
        if self.real_time_refresh {
            f.real_time_refresh = true.into();
        }
        let mut extra = Map::new();
        match &self.kind {
            InputKind::SecretStr => f.password = true.into(),
            InputKind::MultilineSecret => {
                f.password = true.into();
                f.multiline = true.into();
            }
            InputKind::Multiline => f.multiline = true.into(),
            InputKind::Dropdown { options, combobox, toggle } => {
                f.options = Maybe::Value(json!(options));
                f.combobox = (*combobox).into();
                f.toggle = (*toggle).into();
            }
            InputKind::Tab { options } | InputKind::Multiselect { options } => f.options = Maybe::Value(json!(options)),
            InputKind::SortableList { options } => f.options = Maybe::Value(json!(options)),
            InputKind::Int { range } | InputKind::Float { range } => {
                if let Some(r) = range {
                    f.range_spec = Maybe::Value(range_json(r, matches!(self.kind, InputKind::Int { .. })));
                }
            }
            InputKind::Slider { range } => f.range_spec = Maybe::Value(range_json(range, false)),
            InputKind::File { file_types } => {
                f.file_types = file_types.clone().into();
                f.file_path = Maybe::Value(json!(""));
            }
            InputKind::Table { schema } => f.table_schema = Maybe::Value(json!(schema)),
            InputKind::Model { model_type } => {
                extra.insert("model_type".into(), json!(model_type));
            }
            InputKind::Prompt { .. } => {}
            _ => {}
        }
        f.extra = extra;
        if self.extra.is_empty() {
            return f;
        }
        // extra attributes override known ones through the JSON form of the field
        let mut as_json = serde_json::to_value(&f).unwrap_or(Value::Null);
        if let Value::Object(m) = &mut as_json {
            for (k, v) in &self.extra {
                m.insert(k.clone(), v.clone());
            }
        }
        serde_json::from_value(as_json).unwrap_or(f)
    }
}

fn range_json(r: &RangeSpec, int: bool) -> Value {
    json!({"min": r.min, "max": r.max, "step": r.step, "step_type": if int { "int" } else { "float" }})
}

/// One output of a component.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputDef {
    /// Handle name.
    pub name: String,
    /// Label.
    pub display_name: String,
    /// Method name (the Langflow registry key; kept for wire compatibility).
    pub method: String,
    /// Type names.
    pub types: Vec<String>,
    /// Reuse a computed value within a run.
    pub cache: bool,
    /// Loop output.
    pub allows_loop: bool,
    /// Types accepted when fed back to a loop.
    pub loop_types: Option<Vec<String>>,
    /// UI shows all outputs without a dropdown.
    pub group_outputs: bool,
    /// May become a tool.
    pub tool_mode: bool,
    /// Help text used as the tool description.
    pub info: String,
    /// Inputs the output reads (tool schema fallback).
    pub required_inputs: Option<Vec<String>>,
}

impl OutputDef {
    /// A new output; `method` defaults to the name.
    pub fn new(name: &str, display_name: &str, types: &[&str]) -> Self {
        Self {
            name: name.into(),
            display_name: display_name.into(),
            method: name.into(),
            types: types.iter().map(|s| (*s).to_owned()).collect(),
            cache: true,
            allows_loop: false,
            loop_types: None,
            group_outputs: false,
            tool_mode: true,
            info: String::new(),
            required_inputs: None,
        }
    }
    /// Set the method name.
    pub fn method(mut self, m: &str) -> Self {
        self.method = m.into();
        self
    }
    /// Mark as loop output.
    pub fn allows_loop(mut self, loop_types: &[&str]) -> Self {
        self.allows_loop = true;
        self.loop_types = Some(loop_types.iter().map(|s| (*s).to_owned()).collect());
        self
    }
    /// UI groups outputs (routers).
    pub fn group_outputs(mut self) -> Self {
        self.group_outputs = true;
        self
    }
    /// Disable result caching.
    pub fn no_cache(mut self) -> Self {
        self.cache = false;
        self
    }
    /// Exclude from tool mode.
    pub fn no_tool(mut self) -> Self {
        self.tool_mode = false;
        self
    }
    /// Tool description.
    pub fn info(mut self, s: &str) -> Self {
        self.info = s.into();
        self
    }
    /// Declare the inputs this output reads.
    pub fn required_inputs(mut self, names: &[&str]) -> Self {
        self.required_inputs = Some(names.iter().map(|s| (*s).to_owned()).collect());
        self
    }
    /// Render the wire output.
    pub fn to_output_spec(&self) -> OutputSpec {
        OutputSpec {
            name: self.name.clone().into(),
            display_name: self.display_name.clone().into(),
            method: self.method.clone().into(),
            types: self.types.clone().into(),
            selected: self.types.first().cloned().into(),
            cache: self.cache.into(),
            allows_loop: self.allows_loop.into(),
            loop_types: match &self.loop_types {
                Some(t) => Maybe::Value(t.clone()),
                None => Maybe::Absent,
            },
            group_outputs: self.group_outputs.into(),
            tool_mode: self.tool_mode.into(),
            hidden: Maybe::Absent,
            required_inputs: match &self.required_inputs {
                Some(t) => Maybe::Value(t.clone()),
                None => Maybe::Absent,
            },
            options: Maybe::Absent,
            value: Maybe::Value(json!("__UNDEFINED__")),
            info: if self.info.is_empty() { Maybe::Absent } else { self.info.clone().into() },
            extra: Map::new(),
        }
    }
}

/// Component metadata + inputs + outputs: everything `GET /api/v1/all` shows.
#[derive(Debug, Clone, PartialEq)]
pub struct ComponentTemplate {
    /// The component type name (`data.type`).
    pub name: String,
    /// Label.
    pub display_name: String,
    /// Description.
    pub description: String,
    /// Icon.
    pub icon: String,
    /// Category (the key under which the palette lists it).
    pub category: String,
    /// Documentation URL.
    pub documentation: String,
    /// Legacy badge.
    pub legacy: bool,
    /// Beta badge.
    pub beta: bool,
    /// Minimised by default.
    pub minimized: bool,
    /// Palette priority.
    pub priority: Option<i64>,
    /// Outputs depend on field values (`update_outputs` implementors such as HumanInput, SmartRouter):
    /// template reconciliation keeps the outputs stored in a flow instead of the registry's.
    pub dynamic_outputs: bool,
    /// Search keywords.
    pub keywords: Vec<String>,
    /// Inputs in `field_order`.
    pub inputs: Vec<InputSpec>,
    /// Outputs.
    pub outputs: Vec<OutputDef>,
}

impl ComponentTemplate {
    /// A new template.
    pub fn new(name: &str, display_name: &str, category: &str) -> Self {
        Self {
            name: name.into(),
            display_name: display_name.into(),
            description: String::new(),
            icon: "code".into(),
            category: category.into(),
            documentation: String::new(),
            legacy: false,
            beta: false,
            minimized: false,
            priority: None,
            dynamic_outputs: false,
            keywords: vec![],
            inputs: vec![],
            outputs: vec![],
        }
    }
    /// Set the description.
    pub fn description(mut self, d: &str) -> Self {
        self.description = d.into();
        self
    }
    /// Set the icon.
    pub fn icon(mut self, i: &str) -> Self {
        self.icon = i.into();
        self
    }
    /// Mark the outputs as dynamic (see [`ComponentTemplate::dynamic_outputs`]).
    pub fn with_dynamic_outputs(mut self) -> Self {
        self.dynamic_outputs = true;
        self
    }
    /// Mark the component as legacy.
    pub fn legacy(mut self) -> Self {
        self.legacy = true;
        self
    }
    /// Set the search keywords.
    pub fn keywords(mut self, k: &[&str]) -> Self {
        self.keywords = k.iter().map(|s| (*s).to_owned()).collect();
        self
    }
    /// Add an input.
    pub fn input(mut self, i: InputSpec) -> Self {
        self.inputs.push(i);
        self
    }
    /// Add an output.
    pub fn output(mut self, o: OutputDef) -> Self {
        self.outputs.push(o);
        self
    }
    /// Look up an output by name.
    pub fn output_named(&self, name: &str) -> Option<&OutputDef> {
        self.outputs.iter().find(|o| o.name == name)
    }
    /// Look up an input by name.
    pub fn input_named(&self, name: &str) -> Option<&InputSpec> {
        self.inputs.iter().find(|i| i.name == name)
    }
    /// True when any input is `tool_mode` (the frontend's `checkHasToolMode`).
    pub fn has_tool_mode(&self) -> bool {
        self.inputs.iter().any(|i| i.tool_mode)
    }
    /// Union of output types, in first-seen order.
    pub fn base_classes(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for o in &self.outputs {
            for t in &o.types {
                if !out.contains(t) {
                    out.push(t.clone());
                }
            }
        }
        out
    }

    /// Render the frontend node (`data.node`) exactly like Langflow's `to_frontend_node`:
    /// fields in `field_order`, `_type: "Component"`, a stub `code` field, outputs with types and
    /// provenance metadata.
    pub fn to_frontend_node(&self) -> FrontendNode {
        let mut template: IndexMap<String, TemplateEntry> = IndexMap::new();
        template.insert("_type".into(), TemplateEntry::Other(json!("Component")));
        let code = TemplateField {
            name: "code".to_owned().into(),
            ty: "code".to_owned().into(),
            value: Maybe::Value(json!(format!("# native component: {}", self.name))),
            required: true.into(),
            show: true.into(),
            advanced: true.into(),
            dynamic: true.into(),
            placeholder: String::new().into(),
            list: false.into(),
            multiline: true.into(),
            password: false.into(),
            load_from_db: false.into(),
            title_case: false.into(),
            info: String::new().into(),
            file_types: Vec::<String>::new().into(),
            file_path: Maybe::Value(json!("")),
            api_editable: false.into(),
            ..TemplateField::default()
        };
        template.insert("code".into(), TemplateEntry::Field(Box::new(code)));
        for i in &self.inputs {
            template.insert(i.name.clone(), TemplateEntry::Field(Box::new(i.to_template_field())));
        }
        let hash_src = format!(
            "{}|{}",
            self.name,
            self.inputs.iter().map(|i| i.name.as_str()).chain(self.outputs.iter().map(|o| o.name.as_str())).collect::<Vec<_>>().join(",")
        );
        let mut metadata = json!({
            "code_hash": util::short_hash(&hash_src),
            "module": format!("nexura.{}.{}", self.category, self.name),
            "component_class_name": self.name,
        });
        if !self.keywords.is_empty() {
            metadata["keywords"] = json!(self.keywords);
        }
        let mut extra = Map::new();
        extra.insert("lf_version".into(), json!("1.7.0"));
        if let Some(p) = self.priority {
            extra.insert("priority".into(), json!(p));
        }
        FrontendNode {
            template: Maybe::Value(template),
            outputs: Maybe::Value(self.outputs.iter().map(OutputDef::to_output_spec).collect()),
            base_classes: Maybe::Value(self.base_classes()),
            display_name: self.display_name.clone().into(),
            description: self.description.clone().into(),
            documentation: self.documentation.clone().into(),
            icon: self.icon.clone().into(),
            field_order: Maybe::Value(self.inputs.iter().map(|i| i.name.clone()).collect()),
            beta: self.beta.into(),
            legacy: self.legacy.into(),
            frozen: false.into(),
            pinned: false.into(),
            edited: false.into(),
            tool_mode: false.into(),
            minimized: self.minimized.into(),
            output_types: Maybe::Value(vec![]),
            conditional_paths: Maybe::Value(vec![]),
            custom_fields: Maybe::Value(json!({})),
            metadata: Maybe::Value(metadata),
            is_input: Maybe::Absent,
            is_output: Maybe::Absent,
            extra,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Runtime context
// ---------------------------------------------------------------------------------------------

/// Branch-control request recorded by a component and applied by the engine after the vertex
/// finishes (section 2.7).
#[derive(Debug, Clone, PartialEq)]
pub enum BranchAction {
    /// `Component.stop(output)`: INACTIVE-mark the branch behind the output.
    Stop(String),
    /// `Component.start(output)`: re-activate the branch.
    Start(String),
    /// `exclude_branches_conditionally(outputs)`: persistent exclusion until the same vertex decides again.
    Exclude(Vec<String>),
    /// Clear this vertex's persistent exclusions (router max-iteration escape hatch).
    ClearExclusions,
    /// `activate_state(name)`: re-arm the state vertices (`Listen`) whose `context_key` contains `name`.
    ActivateState(String),
}

/// Resolves global variables (`load_from_db` fields and `ctx.get_variable`).
#[async_trait]
pub trait VariableResolver: Send + Sync {
    /// Value of the variable, or `None` when unknown.
    async fn resolve(&self, name: &str) -> Option<String>;
    /// Value of the variable for the run's user (`ComponentContext::user_id`). Multi-user hosts with one
    /// shared engine implement this; the default ignores the user and calls [`VariableResolver::resolve`].
    async fn resolve_for(&self, user: Option<&str>, name: &str) -> Option<String> {
        let _ = user;
        self.resolve(name).await
    }
}

/// Resolver with no variables.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoVariables;

#[async_trait]
impl VariableResolver for NoVariables {
    async fn resolve(&self, _name: &str) -> Option<String> {
        None
    }
}

/// Resolver backed by a fixed map.
#[derive(Debug, Default, Clone)]
pub struct MapVariables(pub HashMap<String, String>);

#[async_trait]
impl VariableResolver for MapVariables {
    async fn resolve(&self, name: &str) -> Option<String> {
        self.0.get(name).cloned()
    }
}

/// Resolver reading the process environment through an injected lookup function.
pub struct EnvVariables {
    lookup: EnvLookup,
}

type EnvLookup = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

impl EnvVariables {
    /// Resolver using `std::env::var`.
    pub fn from_process_env() -> Self {
        Self { lookup: Box::new(|n| std::env::var(n).ok()) }
    }
    /// Resolver using a custom lookup (tests inject one; `set_var` is unsafe in edition 2024).
    pub fn with_lookup(f: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        Self { lookup: Box::new(f) }
    }
}

#[async_trait]
impl VariableResolver for EnvVariables {
    async fn resolve(&self, name: &str) -> Option<String> {
        (self.lookup)(name)
    }
}

/// Runs a Loop component's body once per item in an isolated sub-run (section 2.2).
#[async_trait]
pub trait LoopRunner: Send + Sync {
    /// Execute the loop body for every item and return one aggregated result per item.
    async fn run_body(&self, items: Vec<FlowValue>) -> Result<Vec<FlowValue>, ComponentError>;
}

/// Side effects collected during one vertex build.
#[derive(Debug, Default)]
pub struct BuildEffects {
    /// Branch control requests in call order.
    pub branch: Vec<BranchAction>,
    /// Log entries by output name.
    pub logs: Map<String, Value>,
    /// Display status set by the component.
    pub status: Option<Value>,
    /// Messages the component stored/sent.
    pub messages: Vec<LfMessage>,
    /// Keys already claimed through [`ComponentContext::once`] during this build.
    pub once: std::collections::HashSet<String>,
    /// Values memoised through [`ComponentContext::memo_put`], with the inputs they were computed from.
    pub(crate) memo: HashMap<String, (Arc<IndexMap<String, FlowValue>>, FlowValue)>,
}

/// Graph-wide key/value context shared by all components of a run (`self.ctx` in Langflow).
#[derive(Debug, Default)]
pub struct SharedContext {
    map: Mutex<HashMap<String, Value>>,
}

impl SharedContext {
    /// Value for `key`.
    pub fn get(&self, key: &str) -> Option<Value> {
        self.map.lock().ok().and_then(|m| m.get(key).cloned())
    }
    /// Set `key`.
    pub fn set(&self, key: &str, value: Value) {
        if let Ok(mut m) = self.map.lock() {
            m.insert(key.to_owned(), value);
        }
    }
    /// Atomically add `by` to an integer counter and return the new value.
    pub fn incr(&self, key: &str, by: i64) -> i64 {
        let Ok(mut m) = self.map.lock() else { return 0 };
        let cur = m.get(key).and_then(Value::as_i64).unwrap_or(0) + by;
        m.insert(key.to_owned(), json!(cur));
        cur
    }
    /// Snapshot of all entries.
    pub fn snapshot(&self) -> HashMap<String, Value> {
        self.map.lock().map(|m| m.clone()).unwrap_or_default()
    }
}

/// Everything the engine hands to a component for one build.
#[derive(Clone)]
pub struct ComponentContext {
    /// Vertex id.
    pub vertex_id: String,
    /// Component type (`data.type`).
    pub component_type: String,
    /// Vertex display name.
    pub display_name: String,
    /// Flow id.
    pub flow_id: String,
    /// Chat session id.
    pub session_id: String,
    /// Run id.
    pub run_id: String,
    pub(crate) inputs: Arc<IndexMap<String, FlowValue>>,
    pub(crate) events: Arc<dyn EventSink>,
    pub(crate) cancel: CancellationToken,
    pub(crate) variables: Arc<dyn VariableResolver>,
    pub(crate) request_variables: Arc<HashMap<String, String>>,
    pub(crate) shared: Arc<SharedContext>,
    pub(crate) effects: Arc<Mutex<BuildEffects>>,
    pub(crate) loop_runner: Option<Arc<dyn LoopRunner>>,
    pub(crate) current_output: String,
    pub(crate) noop_messages: bool,
    pub(crate) user_id: Option<String>,
    pub(crate) decisions: Arc<HashMap<String, Value>>,
    pub(crate) files: Arc<Vec<String>>,
    pub(crate) model_override: Option<String>,
    pub(crate) connected_outputs: Option<Arc<Vec<String>>>,
}

impl std::fmt::Debug for ComponentContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComponentContext").field("vertex_id", &self.vertex_id).field("output", &self.current_output).finish()
    }
}

impl ComponentContext {
    /// Build a standalone context (tests, tool invocations, embedding the engine elsewhere).
    pub fn standalone(vertex_id: &str, inputs: IndexMap<String, FlowValue>) -> Self {
        Self {
            vertex_id: vertex_id.into(),
            component_type: vertex_id.split('-').next().unwrap_or("").into(),
            display_name: String::new(),
            flow_id: String::new(),
            session_id: String::new(),
            run_id: util::new_id(),
            inputs: Arc::new(inputs),
            events: Arc::new(crate::events::NullSink),
            cancel: CancellationToken::new(),
            variables: Arc::new(NoVariables),
            request_variables: Arc::new(HashMap::new()),
            shared: Arc::new(SharedContext::default()),
            effects: Arc::new(Mutex::new(BuildEffects::default())),
            loop_runner: None,
            current_output: String::new(),
            noop_messages: false,
            user_id: None,
            decisions: Arc::new(HashMap::new()),
            files: Arc::new(Vec::new()),
            model_override: None,
            connected_outputs: None,
        }
    }

    /// Builder: run on behalf of `user` (standalone contexts; the engine sets it from `RunRequest.user_id`).
    pub fn with_user_id(mut self, user: impl Into<String>) -> Self {
        self.user_id = Some(user.into());
        self
    }
    /// Builder: decisions visible to [`ComponentContext::decision`] (keyed by request id).
    pub fn with_decisions(mut self, decisions: HashMap<String, Value>) -> Self {
        self.decisions = Arc::new(decisions);
        self
    }
    /// Builder: files attached to the run (`RunRequest.files`).
    pub fn with_files(mut self, files: Vec<String>) -> Self {
        self.files = Arc::new(files);
        self
    }
    /// Builder: per-run model override (`RunRequest.model_override`).
    pub fn with_model_override(mut self, provider: impl Into<String>) -> Self {
        self.model_override = Some(provider.into());
        self
    }
    /// Builder: names of the outputs that have a consumer (standalone contexts; the engine fills it).
    pub fn with_connected_outputs(mut self, outputs: &[&str]) -> Self {
        self.connected_outputs = Some(Arc::new(outputs.iter().map(|s| (*s).to_owned()).collect()));
        self
    }
    /// Builder: deliver events to `sink`.
    pub fn with_events(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.events = sink;
        self
    }
    /// Builder: share a graph-wide context (several standalone builds of one simulated run).
    pub fn with_shared(mut self, shared: Arc<SharedContext>) -> Self {
        self.shared = shared;
        self
    }
    /// Builder: set the run id.
    pub fn with_run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = run_id.into();
        self
    }
    /// Builder: set the session id.
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = session_id.into();
        self
    }
    /// Builder: set the flow id.
    pub fn with_flow_id(mut self, flow_id: impl Into<String>) -> Self {
        self.flow_id = flow_id.into();
        self
    }
    /// Branch requests recorded so far in this build (stop/start/exclude/activate_state).
    pub fn recorded_branch_actions(&self) -> Vec<BranchAction> {
        self.effects.lock().map(|e| e.branch.clone()).unwrap_or_default()
    }
    /// Status set so far in this build.
    pub fn recorded_status(&self) -> Option<Value> {
        self.effects.lock().ok().and_then(|e| e.status.clone())
    }

    pub(crate) fn for_output(&self, output: &str) -> Self {
        let mut c = self.clone();
        c.current_output = output.to_owned();
        c
    }

    /// Name of the output currently being computed.
    pub fn current_output(&self) -> &str {
        &self.current_output
    }

    // ---- run context (spec 10, 3.7) ---------------------------------------------------------

    /// Authenticated user the run belongs to (`None` in standalone runs).
    pub fn user_id(&self) -> Option<&str> {
        self.user_id.as_deref()
    }
    /// Flow id of the run.
    pub fn flow_id(&self) -> &str {
        &self.flow_id
    }
    /// Chat session id of the run.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
    /// Run id (stable across pause/resume).
    pub fn run_id(&self) -> &str {
        &self.run_id
    }
    /// Files attached to the run (`RunRequest.files`: v1 paths or v2 file ids), for `ChatInput`.
    pub fn files(&self) -> &[String] {
        &self.files
    }
    /// Per-run model override (`RunRequest.model_override`): a model-registry provider name such as
    /// `fake` that every model component must resolve through.
    pub fn model_override(&self) -> Option<&str> {
        self.model_override.as_deref()
    }
    /// Names of this vertex's outputs that have at least one consumer, or `None` outside a graph.
    pub fn connected_outputs(&self) -> Option<&[String]> {
        self.connected_outputs.as_deref().map(Vec::as_slice)
    }

    // ---- human in the loop (spec 10, 3.3) ---------------------------------------------------

    /// The request id of a pause raised by this vertex: `"<vertex_id>:<run_id>"`.
    pub fn request_id(&self) -> String {
        format!("{}:{}", self.vertex_id, self.run_id)
    }
    /// The request id of an agent interrupt: `"<vertex_id>:<run_id>:<interrupt_id>"`.
    pub fn interrupt_request_id(&self, interrupt_id: &str) -> String {
        format!("{}:{}:{}", self.vertex_id, self.run_id, interrupt_id)
    }
    /// Pause the run for a human decision: always returns `Err(ComponentError::Paused)`, which the
    /// component propagates with `?`. On resume the vertex runs again and [`ComponentContext::decision`]
    /// returns the answer.
    pub fn pause(&self, request: PauseRequest) -> Result<std::convert::Infallible, ComponentError> {
        Err(ComponentError::Paused(Box::new(request)))
    }
    /// The decision injected for this vertex's request (`"<vertex_id>:<run_id>"`), if resumed.
    pub fn decision(&self) -> Option<Value> {
        self.decisions.get(&self.request_id()).cloned()
    }
    /// The decision injected for any request id (agent tool approvals use [`Self::interrupt_request_id`]).
    pub fn decision_for(&self, request_id: &str) -> Option<Value> {
        self.decisions.get(request_id).cloned()
    }

    // ---- state vertices (spec 10, 3.4) -------------------------------------------------------

    /// Re-arm every state vertex (`Listen`) whose `context_key` contains `name`, plus their successors,
    /// after this vertex finishes (Langflow `activate_state_vertices`).
    pub fn activate_state(&self, name: &str) {
        self.push_branch(BranchAction::ActivateState(name.to_owned()));
    }

    // ---- inputs ----------------------------------------------------------------------------

    /// All resolved inputs.
    pub fn inputs(&self) -> &IndexMap<String, FlowValue> {
        &self.inputs
    }
    /// A resolved input (`None` when absent or null).
    pub fn input(&self, name: &str) -> Option<&FlowValue> {
        self.inputs.get(name).filter(|v| !v.is_null())
    }
    /// A required input.
    pub fn require(&self, name: &str) -> Result<&FlowValue, ComponentError> {
        self.input(name).ok_or_else(|| ComponentError::MissingInput(name.to_owned()))
    }
    /// Input converted to text; empty string when absent.
    pub fn text(&self, name: &str) -> Result<String, ComponentError> {
        self.input(name).map(FlowValue::to_text).transpose().map(Option::unwrap_or_default)
    }
    /// Input converted to text; `None` when absent.
    pub fn text_opt(&self, name: &str) -> Result<Option<String>, ComponentError> {
        self.input(name).map(FlowValue::to_text).transpose()
    }
    /// Input converted to a message.
    pub fn message(&self, name: &str) -> Result<LfMessage, ComponentError> {
        self.require(name)?.to_message()
    }
    /// Input converted to `Data`.
    pub fn data(&self, name: &str) -> Result<Data, ComponentError> {
        self.require(name)?.to_data()
    }
    /// Input converted to a table.
    pub fn table(&self, name: &str) -> Result<Table, ComponentError> {
        self.require(name)?.to_table()
    }
    /// Input as an integer (`default` when absent).
    pub fn int_or(&self, name: &str, default: i64) -> Result<i64, ComponentError> {
        match self.input(name) {
            Some(v) => v.to_number()?.as_i64().ok_or_else(|| ComponentError::InvalidInput { name: name.into(), reason: "not an integer".into() }),
            None => Ok(default),
        }
    }
    /// Input as a float (`default` when absent).
    pub fn float_or(&self, name: &str, default: f64) -> Result<f64, ComponentError> {
        match self.input(name) {
            Some(v) => Ok(v.to_number()?.as_f64().unwrap_or(default)),
            None => Ok(default),
        }
    }
    /// Input as a boolean (`default` when absent).
    pub fn bool_or(&self, name: &str, default: bool) -> Result<bool, ComponentError> {
        match self.input(name) {
            Some(v) => v.to_bool(),
            None => Ok(default),
        }
    }
    /// Items of a list input (values from several edges, flattened one level); empty when absent.
    pub fn list(&self, name: &str) -> Vec<FlowValue> {
        match self.input(name) {
            Some(FlowValue::List(l)) => l.clone(),
            Some(other) => vec![other.clone()],
            None => vec![],
        }
    }
    /// A secret input.
    pub fn secret(&self, name: &str) -> Option<Secret> {
        match self.input(name)? {
            FlowValue::Secret(s) => Some(s.clone()),
            FlowValue::Text(t) if !t.is_empty() => Some(Secret::new(t.clone())),
            _ => None,
        }
    }

    // ---- cancellation ----------------------------------------------------------------------

    /// True when the run was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
    /// Error out when cancelled.
    pub fn check_cancelled(&self) -> Result<(), ComponentError> {
        if self.cancel.is_cancelled() { Err(ComponentError::Cancelled) } else { Ok(()) }
    }
    /// Future that completes when the run is cancelled (use in `select!`).
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }
    /// The cancellation token (for passing to nexura-core `ExecutionContext`).
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    // ---- variables -------------------------------------------------------------------------

    /// Resolve a global variable: request overrides first, then the resolver for the run's user
    /// ([`VariableResolver::resolve_for`]).
    pub async fn get_variable(&self, name: &str) -> Option<String> {
        if let Some(v) = self.request_variables.get(name).or_else(|| self.request_variables.get(&name.to_uppercase())) {
            return Some(v.clone());
        }
        self.variables.resolve_for(self.user_id.as_deref(), name).await
    }

    // ---- shared graph context --------------------------------------------------------------

    /// Read a key of the graph-wide context.
    pub fn ctx_get(&self, key: &str) -> Option<Value> {
        self.shared.get(key)
    }
    /// Write a key of the graph-wide context.
    pub fn ctx_set(&self, key: &str, value: Value) {
        self.shared.set(key, value);
    }
    /// Increment an integer counter of the graph-wide context.
    pub fn ctx_incr(&self, key: &str) -> i64 {
        self.shared.incr(key, 1)
    }

    // ---- branch control --------------------------------------------------------------------

    fn push_branch(&self, a: BranchAction) {
        if let Ok(mut e) = self.effects.lock() {
            if !e.branch.contains(&a) {
                e.branch.push(a);
            }
        }
    }
    /// Stop the branch behind `output` (INACTIVE marking; idempotent per build).
    pub fn stop(&self, output: &str) {
        self.push_branch(BranchAction::Stop(output.to_owned()));
    }
    /// Re-activate the branch behind `output`.
    pub fn start(&self, output: &str) {
        self.push_branch(BranchAction::Start(output.to_owned()));
    }
    /// Persistently exclude the branch behind `output` until this vertex decides again.
    pub fn exclude_branch(&self, output: &str) {
        self.push_branch(BranchAction::Exclude(vec![output.to_owned()]));
    }
    /// Persistently exclude several branches at once.
    pub fn exclude_branches(&self, outputs: &[&str]) {
        self.push_branch(BranchAction::Exclude(outputs.iter().map(|s| (*s).to_owned()).collect()));
    }
    /// Clear this vertex's persistent exclusions.
    pub fn clear_exclusions(&self) {
        self.push_branch(BranchAction::ClearExclusions);
    }

    /// True the first time `key` is claimed during this vertex build (Langflow's per-build
    /// `__iteration_updated` style guards). Shared by all outputs computed in the same build.
    pub fn once(&self, key: &str) -> bool {
        self.effects.lock().map(|mut e| e.once.insert(key.to_owned())).unwrap_or(false)
    }

    /// Memoise a value for the rest of this vertex build (components that compute several outputs in one
    /// step, such as out-of-process workers, store the other outputs here). The entry is tied to this
    /// context's inputs: a context with different inputs (a tool call with its own arguments) never sees it.
    pub fn memo_put(&self, key: &str, value: FlowValue) {
        if let Ok(mut e) = self.effects.lock() {
            e.memo.insert(key.to_owned(), (self.inputs.clone(), value));
        }
    }

    /// Take a value stored by [`ComponentContext::memo_put`] during this build for the same inputs.
    pub fn memo_take(&self, key: &str) -> Option<FlowValue> {
        let mut e = self.effects.lock().ok()?;
        match e.memo.get(key) {
            Some((inputs, _)) if Arc::ptr_eq(inputs, &self.inputs) => e.memo.remove(key).map(|(_, v)| v),
            _ => None,
        }
    }

    // ---- logging / status ------------------------------------------------------------------

    /// Append a log entry for the named output.
    pub fn log(&self, name: &str, entry: Value) {
        if let Ok(mut e) = self.effects.lock() {
            let slot = e.logs.entry(name.to_owned()).or_insert_with(|| json!([]));
            if let Value::Array(a) = slot {
                a.push(entry);
            }
        }
    }
    /// Set the display status of the vertex.
    pub fn set_status(&self, status: Value) {
        if let Ok(mut e) = self.effects.lock() {
            e.status = Some(status);
        }
    }

    // ---- events / messages -----------------------------------------------------------------

    fn stamp(&self, msg: &mut LfMessage) {
        if msg.id.is_none() {
            msg.id = Some(util::new_id());
        }
        if msg.flow_id.is_none() && !self.flow_id.is_empty() {
            msg.flow_id = Some(self.flow_id.clone());
        }
        if msg.session_id.is_none() && !self.session_id.is_empty() {
            msg.session_id = Some(self.session_id.clone());
        }
        msg.component_id = Some(self.vertex_id.clone());
        if msg.timestamp.is_none() {
            msg.timestamp = Some(util::now_iso());
        }
        if !msg.properties.contains_key("state") {
            msg.properties.insert("state".into(), json!("complete"));
        }
        if !msg.properties.contains_key("source") {
            msg.properties.insert("source".into(), json!({"id": self.vertex_id, "display_name": self.display_name, "source": self.component_type}));
        }
    }

    /// Store and announce a message (`add_message`). Returns the stamped message.
    /// A no-op announcement in tool mode (Langflow replaces `send_message` with a noop there).
    pub fn send_message(&self, mut msg: LfMessage) -> LfMessage {
        self.stamp(&mut msg);
        if !self.noop_messages {
            self.events.send(BuildEvent::AddMessage(msg.to_json()));
            if let Ok(mut e) = self.effects.lock() {
                e.messages.push(msg.clone());
            }
        }
        msg
    }
    /// Emit one streamed token for the message `message_id`.
    pub fn emit_token(&self, message_id: &str, chunk: &str) {
        if !self.noop_messages {
            self.events.send(BuildEvent::Token { chunk: chunk.to_owned(), id: message_id.to_owned() });
        }
    }
    /// Retract a message.
    pub fn remove_message(&self, message_id: &str) {
        if !self.noop_messages {
            self.events.send(BuildEvent::RemoveMessage { id: message_id.to_owned() });
        }
    }
    /// Stream a message: `add_message{state: partial}` at the first chunk, one `token` per chunk, then the
    /// final `add_message{state: complete}` with the full text (section 2.9). Returns the final message.
    pub async fn stream_message<S>(&self, mut msg: LfMessage, chunks: S) -> Result<LfMessage, ComponentError>
    where
        S: Stream<Item = String> + Unpin,
    {
        self.stamp(&mut msg);
        let id = msg.id.clone().unwrap_or_default();
        let mut chunks = chunks;
        let mut full = String::new();
        let mut first = true;
        loop {
            let next = tokio::select! {
                n = chunks.next() => n,
                () = self.cancel.cancelled() => return Err(ComponentError::Cancelled),
            };
            let Some(chunk) = next else { break };
            full.push_str(&chunk);
            if first {
                first = false;
                if !self.noop_messages {
                    let mut partial = msg.clone();
                    partial.text = chunk.clone();
                    partial.properties.insert("state".into(), json!("partial"));
                    self.events.send(BuildEvent::AddMessage(partial.to_json()));
                }
            }
            self.emit_token(&id, &chunk);
        }
        msg.text = full;
        msg.properties.insert("state".into(), json!("complete"));
        if !self.noop_messages {
            self.events.send(BuildEvent::AddMessage(msg.to_json()));
            if let Ok(mut e) = self.effects.lock() {
                e.messages.push(msg.clone());
            }
        }
        Ok(msg)
    }

    // ---- loops -----------------------------------------------------------------------------

    /// Run the loop body once per item (only available to vertices that have a loop output).
    pub async fn run_loop_body(&self, items: Vec<FlowValue>) -> Result<Vec<FlowValue>, ComponentError> {
        match &self.loop_runner {
            Some(r) => r.run_body(items).await,
            None => Err(ComponentError::build("run_loop_body is only available to components with an allows_loop output that sit in a loop")),
        }
    }
}

/// Who is refreshing a node (`/custom_component/update`) and in which flow. Both are `None` in standalone
/// use; servers fill them from the authenticated user and the flow being edited.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefreshContext {
    /// Authenticated user id.
    pub user_id: Option<String>,
    /// Flow being edited.
    pub flow_id: Option<String>,
}

impl RefreshContext {
    /// Context for `user_id` editing `flow_id`.
    pub fn new(user_id: Option<String>, flow_id: Option<String>) -> Self {
        Self { user_id, flow_id }
    }
    /// The user id as `Option<&str>` (the shape the host-service traits take).
    pub fn user(&self) -> Option<&str> {
        self.user_id.as_deref()
    }
}

/// A component implementation. Instances are shared between vertices of the same type, so they
/// must be stateless; per-build state lives in the [`ComponentContext`].
#[async_trait]
pub trait Component: Send + Sync + 'static {
    /// Metadata, inputs and outputs.
    fn template(&self) -> ComponentTemplate;

    /// Compute ONE named output from the resolved inputs.
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError>;

    /// Dynamic template editing (Langflow `update_build_config`): called when `field` changes.
    fn update_build_config(&self, _node: &mut FrontendNode, _field: &str, _value: &Value) -> Result<(), ComponentError> {
        Ok(())
    }

    /// Async form of [`Component::update_build_config`] for options that come from async host services
    /// (flows, knowledge bases, memory bases, MCP servers, models). Defaults to the sync hook; used by
    /// [`crate::registry::ComponentRegistry::refresh_node_async`].
    async fn update_build_config_async(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        self.update_build_config(node, field, value)
    }

    /// [`Component::update_build_config_async`] with the caller's context (who is editing which flow), so
    /// dropdowns filled from per-user host services (flows, knowledge bases, memory bases, MCP servers) show
    /// that user's entries. Defaults to the context-free hook; used by
    /// [`crate::registry::ComponentRegistry::refresh_node_for`].
    async fn update_build_config_for(&self, node: &mut FrontendNode, field: &str, value: &Value, rctx: &RefreshContext) -> Result<(), ComponentError> {
        let _ = rctx;
        self.update_build_config_async(node, field, value).await
    }

    /// Dynamic outputs (Langflow `update_outputs`): called after [`Component::update_build_config`] when
    /// `field` changes; may rewrite `node.outputs`. Components that implement it should also mark their
    /// template with [`ComponentTemplate::with_dynamic_outputs`].
    fn update_outputs(&self, _node: &mut FrontendNode, _field: &str, _value: &Value) -> Result<(), ComponentError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_renders_frontend_node_shape() {
        let t = ComponentTemplate::new("Echo", "Echo", "test")
            .description("d")
            .input(InputSpec::message_text("input_value", "Input").tool_mode().info("text"))
            .input(InputSpec::secret("api_key", "Key").advanced())
            .input(InputSpec::dropdown("mode", "Mode", &["a", "b"]).value(json!("a")))
            .input(InputSpec::slider("temp", "Temp", 0.0, 1.0, 0.01))
            .input(InputSpec::handle("tools", "Tools", &["Tool"]).list())
            .output(OutputDef::new("out", "Out", &["Message"]).method("run_out"))
            .output(OutputDef::new("model", "Model", &["LanguageModel"]).allows_loop(&["Message"]));
        let n = t.to_frontend_node();
        assert_eq!(n.template_type(), Some("Component"));
        assert_eq!(n.field_order.as_slice(), ["input_value", "api_key", "mode", "temp", "tools"]);
        let f = n.field("input_value").unwrap();
        assert_eq!(f.type_name(), "str");
        assert_eq!(f.input_types_slice(), ["Message"]);
        assert_eq!(f.input_type.as_str(), Some("MessageTextInput"));
        assert!(f.tool_mode.is_true());
        let k = n.field("api_key").unwrap();
        assert!(k.is_secret() && k.is_load_from_db());
        assert_eq!(k.input_types_slice().len(), 0);
        assert_eq!(n.field("mode").unwrap().options, Maybe::Value(json!(["a", "b"])));
        assert_eq!(n.field("temp").unwrap().type_name(), "slider");
        assert_eq!(n.field("temp").unwrap().range_spec.get().unwrap()["step"], json!(0.01));
        let tools = n.field("tools").unwrap();
        assert!(tools.is_list_field());
        assert_eq!(tools.type_name(), "other");
        assert_eq!(n.base_classes.as_slice(), ["Message", "LanguageModel"]);
        assert_eq!(n.outputs()[0].method_str(), "run_out");
        assert!(n.outputs()[1].is_loop_output());
        assert_eq!(n.outputs()[0].value, Maybe::Value(json!("__UNDEFINED__")));
        assert!(n.field("code").is_some());
        assert!(n.metadata_str("module").unwrap().starts_with("nexura.test."));
        assert!(t.has_tool_mode());
        // the node round-trips through JSON (what the UI receives)
        let v = serde_json::to_value(&n).unwrap();
        let back: FrontendNode = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), v);
    }

    #[test]
    fn context_accessors_and_branch_recording() {
        let mut inputs = IndexMap::new();
        inputs.insert("a".to_owned(), FlowValue::Text("5".into()));
        inputs.insert("l".to_owned(), FlowValue::List(vec![FlowValue::Text("x".into()), FlowValue::Text("y".into())]));
        let ctx = ComponentContext::standalone("Echo-1", inputs);
        assert_eq!(ctx.int_or("a", 0).unwrap(), 5);
        assert_eq!(ctx.int_or("zz", 7).unwrap(), 7);
        assert_eq!(ctx.list("l").len(), 2);
        assert!(matches!(ctx.require("missing"), Err(ComponentError::MissingInput(_))));
        ctx.stop("false_result");
        ctx.stop("false_result");
        ctx.exclude_branch("false_result");
        assert_eq!(ctx.effects.lock().unwrap().branch.len(), 2);
        assert_eq!(ctx.ctx_incr("n"), 1);
        assert_eq!(ctx.ctx_incr("n"), 2);
    }

    #[tokio::test]
    async fn stream_message_emits_partial_tokens_complete() {
        let sink = Arc::new(crate::events::VecSink::new());
        let mut ctx = ComponentContext::standalone("LM-1", IndexMap::new());
        ctx.events = sink.clone();
        let chunks = futures::stream::iter(vec!["He".to_owned(), "llo".to_owned()]);
        let m = ctx.stream_message(LfMessage::new("").with_sender("Machine", "AI"), chunks).await.unwrap();
        assert_eq!(m.text, "Hello");
        assert_eq!(sink.names(), vec!["add_message", "token", "token", "add_message"]);
        let evs = sink.events();
        let BuildEvent::AddMessage(first) = &evs[0] else { panic!() };
        assert_eq!(first["properties"]["state"], "partial");
        assert_eq!(first["text"], "He");
        let BuildEvent::AddMessage(last) = &evs[3] else { panic!() };
        assert_eq!(last["properties"]["state"], "complete");
        assert_eq!(last["text"], "Hello");
    }

    #[tokio::test]
    async fn variables_prefer_request_overrides() {
        let mut ctx = ComponentContext::standalone("A-1", IndexMap::new());
        ctx.variables = Arc::new(MapVariables([("K".to_owned(), "stored".to_owned())].into()));
        assert_eq!(ctx.get_variable("K").await.as_deref(), Some("stored"));
        ctx.request_variables = Arc::new([("K".to_owned(), "override".to_owned())].into());
        assert_eq!(ctx.get_variable("K").await.as_deref(), Some("override"));
        assert_eq!(ctx.get_variable("nope").await, None);
    }
}
