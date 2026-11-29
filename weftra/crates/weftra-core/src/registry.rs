//! Component registry with alias support and the `GET /api/v1/all` catalog.

use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use crate::component::{Component, ComponentTemplate, OutputDef};
use crate::wire::{FrontendNode, Maybe, NodeData, OutputSpec, TemplateEntry, TemplateField};

/// Name of the synthetic output a tool-mode component exposes.
pub const TOOL_OUTPUT_NAME: &str = "component_as_tool";
/// Method of the synthetic tool output.
pub const TOOL_OUTPUT_METHOD: &str = "to_toolkit";
/// Name of the `ToolsInput` field holding the per-tool metadata rows.
pub const TOOLS_METADATA_FIELD: &str = "tools_metadata";

/// Legacy / alternate `data.type` names mapped to the canonical (current Langflow) component names
/// (spec 10.2). Registering a component under the canonical name makes imports of older flows work.
pub const DEFAULT_ALIASES: &[(&str, &str)] = &[
    ("Prompt", "Prompt Template"),
    ("PromptComponent", "Prompt Template"),
    ("parser", "ParserComponent"),
    ("Parser", "ParserComponent"),
    ("WebSearchComponent", "UnifiedWebSearch"),
    ("WebSearch", "UnifiedWebSearch"),
    ("URL", "URLComponent"),
    ("KnowledgeRetrieve", "Knowledge"),
    ("LanguageModel", "LanguageModelComponent"),
    ("Loop", "LoopComponent"),
    ("Calculator", "CalculatorComponent"),
    ("PythonREPL", "PythonREPLComponent"),
    ("TypeConverter", "TypeConverterComponent"),
    ("SQL", "SQLComponent"),
    ("ArXiv", "ArXivComponent"),
    ("BatchRun", "BatchRunComponent"),
    ("QdrantVectorStore", "QdrantVectorStoreComponent"),
    ("If-Else", "ConditionalRouter"),
    ("Conditional Router", "ConditionalRouter"),
];

struct Entry {
    component: Arc<dyn Component>,
    template: ComponentTemplate,
}

/// Resolves nodes that no registered component matches (an opt-in host extension: for example the
/// server's out-of-process Python custom components, spec 10 section 2.8). Consulted by
/// [`ComponentRegistry::resolve_for_node`] only after every registry candidate failed.
pub trait ComponentFallback: Send + Sync {
    /// An implementation for the node (with the type name reported for it), or `None` to leave the
    /// vertex a placeholder that fails as unavailable when run.
    fn resolve(&self, node_id: &str, data: &NodeData) -> Option<(String, Arc<dyn Component>)>;
}

/// Registry of native components keyed by the `data.type` name.
#[derive(Default)]
pub struct ComponentRegistry {
    by_name: IndexMap<String, Entry>,
    aliases: IndexMap<String, String>,
    fallback: Option<Arc<dyn ComponentFallback>>,
}

impl ComponentRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }
    /// An empty registry preloaded with [`DEFAULT_ALIASES`].
    pub fn with_default_aliases() -> Self {
        let mut r = Self::new();
        for (a, c) in DEFAULT_ALIASES {
            r.register_alias(a, c);
        }
        r
    }
    /// Register a component under its template name.
    pub fn register<C: Component>(&mut self, component: C) -> &mut Self {
        self.register_arc(Arc::new(component))
    }
    /// Register a shared component.
    pub fn register_arc(&mut self, component: Arc<dyn Component>) -> &mut Self {
        let template = component.template();
        self.by_name.insert(template.name.clone(), Entry { component, template });
        self
    }
    /// Map `alias` to a canonical component name.
    pub fn register_alias(&mut self, alias: &str, canonical: &str) -> &mut Self {
        self.aliases.insert(alias.to_owned(), canonical.to_owned());
        self
    }
    /// Canonical name for a type name (exact, alias, then case-insensitive match), if registered.
    pub fn canonical_name(&self, type_name: &str) -> Option<&str> {
        if let Some((k, _)) = self.by_name.get_key_value(type_name) {
            return Some(k);
        }
        if let Some(c) = self.aliases.get(type_name) {
            if let Some((k, _)) = self.by_name.get_key_value(c.as_str()) {
                return Some(k);
            }
        }
        let lower = type_name.to_ascii_lowercase();
        self.by_name.keys().find(|k| k.to_ascii_lowercase() == lower).map(String::as_str)
    }
    /// Look up a component by type name or alias.
    pub fn get(&self, type_name: &str) -> Option<Arc<dyn Component>> {
        self.canonical_name(type_name).and_then(|n| self.by_name.get(n)).map(|e| e.component.clone())
    }
    /// The template of a component by type name or alias.
    pub fn template(&self, type_name: &str) -> Option<&ComponentTemplate> {
        self.canonical_name(type_name).and_then(|n| self.by_name.get(n)).map(|e| &e.template)
    }
    /// Resolve the implementation for an imported node: `data.type`, then
    /// `metadata.component_class_name`, then the last segment of `metadata.module`, then the id prefix.
    pub fn resolve_for_node(&self, node_id: &str, data: &NodeData) -> Option<(String, Arc<dyn Component>)> {
        let fe = data.frontend();
        let candidates = [
            data.component.as_str().map(str::to_owned),
            fe.metadata_str("component_class_name").map(str::to_owned),
            fe.metadata_str("module").and_then(|m| m.rsplit('.').next()).map(str::to_owned),
            node_id.split('-').next().map(str::to_owned),
        ];
        for c in candidates.into_iter().flatten() {
            if let Some(n) = self.canonical_name(&c) {
                return self.by_name.get(n).map(|e| (n.to_owned(), e.component.clone()));
            }
        }
        self.fallback.as_ref().and_then(|f| f.resolve(node_id, data))
    }
    /// Install the resolver for nodes no registered component matches (see [`ComponentFallback`]).
    pub fn set_fallback(&mut self, fallback: Arc<dyn ComponentFallback>) -> &mut Self {
        self.fallback = Some(fallback);
        self
    }
    /// True when a [`ComponentFallback`] is installed.
    pub fn has_fallback(&self) -> bool {
        self.fallback.is_some()
    }
    /// Registered canonical names in registration order.
    pub fn names(&self) -> Vec<&str> {
        self.by_name.keys().map(String::as_str).collect()
    }
    /// Number of registered components.
    pub fn len(&self) -> usize {
        self.by_name.len()
    }
    /// True when nothing is registered.
    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }
    /// All aliases.
    pub fn aliases(&self) -> impl Iterator<Item = (&String, &String)> {
        self.aliases.iter()
    }
    /// The frontend node for a component (what the palette clones onto the canvas).
    pub fn frontend_node(&self, type_name: &str) -> Option<FrontendNode> {
        self.template(type_name).map(ComponentTemplate::to_frontend_node)
    }
    /// Real-time refresh of a node (`/custom_component/update`, spec 10 3.5): writes `value` into `field`,
    /// calls [`Component::update_build_config`] then [`Component::update_outputs`], then applies tool mode
    /// when `tool_mode` is given (`Some(true)` switches it on, `Some(false)` off, `None` leaves it).
    pub fn refresh_node(&self, type_name: &str, mut node: FrontendNode, field: &str, value: &Value, tool_mode: Option<bool>) -> Result<FrontendNode, crate::error::ComponentError> {
        let canonical = self.canonical_name(type_name).ok_or_else(|| crate::error::ComponentError::build(format!("component '{type_name}' is not registered")))?;
        let entry = self.by_name.get(canonical).ok_or_else(|| crate::error::ComponentError::build(format!("component '{type_name}' is not registered")))?;
        if !field.is_empty() {
            if let Some(f) = node.field_mut(field) {
                if f.type_name() == "file" {
                    f.file_path = Maybe::Value(value.clone());
                } else {
                    f.value = Maybe::Value(value.clone());
                }
            }
            entry.component.update_build_config(&mut node, field, value)?;
            entry.component.update_outputs(&mut node, field, value)?;
        }
        if let Some(tm) = tool_mode {
            // switching on twice would reset user-edited `tools_metadata` rows
            if tm != node.tool_mode.is_true() {
                set_tool_mode(&mut node, &entry.template, tm);
            }
        }
        Ok(node)
    }
    /// [`ComponentRegistry::refresh_node`] with the async build-config hook
    /// ([`Component::update_build_config_async`]), so dropdowns can be filled from host services. Servers
    /// should call this one from `/custom_component/update`.
    pub async fn refresh_node_async(&self, type_name: &str, node: FrontendNode, field: &str, value: &Value, tool_mode: Option<bool>) -> Result<FrontendNode, crate::error::ComponentError> {
        self.refresh_node_for(type_name, node, field, value, tool_mode, &crate::component::RefreshContext::default()).await
    }

    /// [`ComponentRegistry::refresh_node_async`] for a known user / flow, so per-user host-service dropdowns
    /// are filled with that user's entries ([`crate::component::Component::update_build_config_for`]).
    pub async fn refresh_node_for(
        &self,
        type_name: &str,
        mut node: FrontendNode,
        field: &str,
        value: &Value,
        tool_mode: Option<bool>,
        rctx: &crate::component::RefreshContext,
    ) -> Result<FrontendNode, crate::error::ComponentError> {
        let canonical = self.canonical_name(type_name).ok_or_else(|| crate::error::ComponentError::build(format!("component '{type_name}' is not registered")))?;
        let entry = self.by_name.get(canonical).ok_or_else(|| crate::error::ComponentError::build(format!("component '{type_name}' is not registered")))?;
        if !field.is_empty() {
            if let Some(f) = node.field_mut(field) {
                if f.type_name() == "file" {
                    f.file_path = Maybe::Value(value.clone());
                } else {
                    f.value = Maybe::Value(value.clone());
                }
            }
        }
        entry.component.update_build_config_for(&mut node, field, value, rctx).await?;
        if !field.is_empty() {
            entry.component.update_outputs(&mut node, field, value)?;
        }
        if let Some(tm) = tool_mode {
            if tm != node.tool_mode.is_true() {
                set_tool_mode(&mut node, &entry.template, tm);
            }
        }
        Ok(node)
    }
    /// The catalog served at `GET /api/v1/all`: `{category: {component_name: FrontendNode}}`.
    pub fn all_types(&self) -> Value {
        let mut cats: Map<String, Value> = Map::new();
        for (name, e) in &self.by_name {
            let node = serde_json::to_value(e.template.to_frontend_node()).unwrap_or(Value::Null);
            let cat = cats.entry(e.template.category.clone()).or_insert_with(|| json!({}));
            if let Value::Object(m) = cat {
                m.insert(name.clone(), node);
            }
        }
        Value::Object(cats)
    }
}

/// Toggle tool mode on a node (Langflow `/custom_component/update` with `tool_mode`): replaces
/// `outputs` with the synthetic `component_as_tool` output and adds the `tools_metadata` field with one
/// row per eligible output. Switching off restores the registry outputs.
pub fn set_tool_mode(node: &mut FrontendNode, template: &ComponentTemplate, enabled: bool) {
    node.tool_mode = enabled.into();
    if enabled {
        let mut out = OutputDef::new(TOOL_OUTPUT_NAME, "Toolset", &["Tool"]).method(TOOL_OUTPUT_METHOD).to_output_spec();
        out.selected = "Tool".to_owned().into();
        node.outputs = Maybe::Value(vec![out]);
        node.base_classes = Maybe::Value(vec!["Tool".to_owned()]);
        let rows: Vec<Value> = crate::tools::tool_metadata_rows(template);
        let field = TemplateField {
            name: TOOLS_METADATA_FIELD.to_owned().into(),
            display_name: "Actions".to_owned().into(),
            ty: "tools".to_owned().into(),
            value: Maybe::Value(Value::Array(rows)),
            input_type: "ToolsInput".to_owned().into(),
            info: "Modify tool names and descriptions to help agents understand when to use each tool.".to_owned().into(),
            required: false.into(),
            show: true.into(),
            advanced: false.into(),
            dynamic: false.into(),
            tool_mode: false.into(),
            real_time_refresh: true.into(),
            list: true.into(),
            ..TemplateField::default()
        };
        node.template_mut().insert(TOOLS_METADATA_FIELD.into(), TemplateEntry::Field(Box::new(field)));
    } else {
        let outs: Vec<OutputSpec> = template.outputs.iter().map(OutputDef::to_output_spec).collect();
        node.outputs = Maybe::Value(outs);
        node.base_classes = Maybe::Value(template.base_classes());
        node.template_mut().shift_remove(TOOLS_METADATA_FIELD);
    }
}
