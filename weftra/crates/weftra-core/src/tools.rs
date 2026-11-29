//! Tool mode: expose a component's outputs as [`nexura_core::Tool`]s, and wrap a whole flow as a tool.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use nexura_core::{DynTool, NexuraError, Tool, ToolContext, ToolOutput, ToolSpec};
use serde_json::{json, Map, Value};

use crate::component::{Component, ComponentContext, ComponentTemplate, InputKind, InputSpec, OutputDef};
use crate::engine::{FlowEngine, RunRequest};
use crate::graph::INPUT_TYPES;
use crate::registry::TOOLS_METADATA_FIELD;
use crate::tweaks::Tweaks;
use crate::value::{Coercion, FlowValue};
use crate::wire::{FlowDoc, NodeData, NodeKind};

/// Lowercase snake_case of an arbitrary name, restricted to `[a-z0-9_]`, at most 64 chars.
pub fn snake_name(s: &str) -> String {
    let mut out = String::new();
    let mut prev_us = true;
    let chars: Vec<char> = s.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_alphanumeric() {
            if c.is_ascii_uppercase() && i > 0 && chars[i - 1].is_ascii_lowercase() && !prev_us {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev_us = false;
        } else if !prev_us {
            out.push('_');
            prev_us = true;
        }
    }
    let t = out.trim_matches('_').to_owned();
    let t = if t.is_empty() { "tool".to_owned() } else { t };
    t.chars().take(64).collect()
}

fn json_type(kind: &InputKind) -> &'static str {
    match kind {
        InputKind::Int { .. } => "integer",
        InputKind::Float { .. } | InputKind::Slider { .. } => "number",
        InputKind::Bool => "boolean",
        InputKind::Dict | InputKind::NestedDict => "object",
        InputKind::Table { .. } | InputKind::Multiselect { .. } | InputKind::Tools => "array",
        _ => "string",
    }
}

fn input_schema(inputs: &[&InputSpec]) -> Value {
    let mut props = Map::new();
    let mut required = Vec::new();
    for i in inputs {
        let mut p = Map::new();
        p.insert("type".into(), json!(json_type(&i.kind)));
        p.insert("title".into(), json!(i.display_name));
        if !i.info.is_empty() {
            p.insert("description".into(), json!(i.info));
        }
        if let InputKind::Dropdown { options, .. } = &i.kind {
            p.insert("enum".into(), json!(options));
        }
        if let Some(d) = &i.value {
            if !d.is_null() && d != &json!("") {
                p.insert("default".into(), d.clone());
            }
        }
        props.insert(i.name.clone(), Value::Object(p));
        if i.required {
            required.push(json!(i.name));
        }
    }
    json!({"type": "object", "properties": props, "required": required})
}

/// Tool-eligible outputs: `tool_mode` and not already a `Tool`.
fn eligible_outputs(t: &ComponentTemplate) -> Vec<&OutputDef> {
    t.outputs.iter().filter(|o| o.tool_mode && !o.types.iter().any(|x| x == "Tool")).collect()
}

/// Inputs forming the argument schema of an output: `tool_mode` inputs, else the output's declared
/// `required_inputs`, else every input.
fn arg_inputs<'a>(t: &'a ComponentTemplate, o: &OutputDef) -> Vec<&'a InputSpec> {
    let tm: Vec<&InputSpec> = t.inputs.iter().filter(|i| i.tool_mode).collect();
    if !tm.is_empty() {
        return tm;
    }
    if let Some(req) = &o.required_inputs {
        let v: Vec<&InputSpec> = t.inputs.iter().filter(|i| req.contains(&i.name)).collect();
        if !v.is_empty() {
            return v;
        }
    }
    t.inputs.iter().collect()
}

fn tool_name_for(t: &ComponentTemplate, o: &OutputDef, single: bool) -> String {
    if single { snake_name(&t.name) } else { snake_name(if o.method.is_empty() { &o.name } else { &o.method }) }
}

/// Rows of the `tools_metadata` field: one per eligible output
/// (`{name, description, tags, status, args, display_name, display_description, readonly}`).
pub fn tool_metadata_rows(t: &ComponentTemplate) -> Vec<Value> {
    let outs = eligible_outputs(t);
    let single = outs.len() == 1;
    outs.iter()
        .map(|o| {
            let name = tool_name_for(t, o, single);
            let desc = if o.info.is_empty() { t.description.clone() } else { o.info.clone() };
            let args: Vec<Value> = arg_inputs(t, o).iter().map(|i| json!(i.name)).collect();
            json!({
                "name": name, "description": desc, "tags": [name], "status": true, "args": args,
                "display_name": name, "display_description": desc, "readonly": false
            })
        })
        .collect()
}

struct RenamedTool {
    inner: DynTool,
    name: String,
}

#[async_trait]
impl Tool for RenamedTool {
    fn spec(&self) -> ToolSpec {
        let mut s = self.inner.spec();
        s.name = self.name.clone();
        s
    }
    fn tags(&self) -> Vec<String> {
        self.inner.tags()
    }
    fn effect(&self) -> nexura_core::ToolEffect {
        self.inner.effect()
    }
    async fn call(&self, arguments: Value, ctx: &ToolContext) -> nexura_core::Result<ToolOutput> {
        self.inner.call(arguments, ctx).await
    }
}

/// Make tool names unique: a repeated name gets `_2`, `_3`, ... (Langflow `disambiguate_tool_names`).
pub fn disambiguate_tool_names(tools: Vec<DynTool>) -> Vec<DynTool> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    tools
        .into_iter()
        .map(|t| {
            let name = t.name();
            let n = seen.entry(name.clone()).or_insert(0);
            *n += 1;
            if *n == 1 {
                t
            } else {
                let renamed = format!("{name}_{n}");
                Arc::new(RenamedTool { inner: t, name: renamed.chars().take(64).collect() }) as DynTool
            }
        })
        .collect()
}

struct ComponentTool {
    component: Arc<dyn Component>,
    template: ComponentTemplate,
    output: String,
    spec: ToolSpec,
    base: ComponentContext,
    component_name: String,
    /// Decisions a human may take before this tool runs (`tools_metadata` row `approval_actions`).
    approval_actions: Vec<String>,
}

/// Tag prefix carrying one allowed approval decision of a tool (`approval:approve`, ...).
pub const APPROVAL_TAG_PREFIX: &str = "approval:";

#[async_trait]
impl Tool for ComponentTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn tags(&self) -> Vec<String> {
        let mut t = vec![self.spec.name.clone(), format!("component:{}", self.component_name)];
        t.extend(self.approval_actions.iter().map(|a| format!("{APPROVAL_TAG_PREFIX}{a}")));
        t
    }
    fn requires_approval(&self) -> bool {
        !self.approval_actions.is_empty()
    }
    async fn call(&self, arguments: Value, ctx: &ToolContext) -> nexura_core::Result<ToolOutput> {
        let Value::Object(args) = arguments else {
            return Err(NexuraError::validation("tool arguments must be a JSON object"));
        };
        let mut inputs: IndexMap<String, FlowValue> = (*self.base.inputs).clone();
        for (k, v) in args {
            let Some(spec) = self.template.input_named(&k) else {
                return Err(NexuraError::validation(format!("unknown argument '{k}'")));
            };
            let fv = match v {
                Value::String(s) => FlowValue::Text(s),
                Value::Bool(b) => FlowValue::Bool(b),
                Value::Number(n) => FlowValue::Number(n),
                Value::Null => continue,
                other => FlowValue::Json(other),
            };
            let field = spec.to_template_field();
            let coerced = Coercion::for_field(&field).apply(fv).map_err(|e| NexuraError::validation(format!("argument '{k}': {e}")))?;
            inputs.insert(k, coerced);
        }
        let mut c = self.base.for_output(&self.output);
        c.inputs = Arc::new(inputs);
        c.noop_messages = true; // tools must not write chat messages
        c.cancel = ctx.exec.cancel.clone();
        match self.component.run_output(&self.output, &c).await {
            Ok(v) => Ok(value_to_tool_output(&v)),
            Err(e) => Ok(ToolOutput::error(e.to_string())),
        }
    }
}

fn value_to_tool_output(v: &FlowValue) -> ToolOutput {
    match v {
        FlowValue::Message(m) => ToolOutput::text(m.text.clone()),
        FlowValue::Text(s) => ToolOutput::text(s.clone()),
        FlowValue::Data(d) => ToolOutput { content: d.get_text(), value: Some(Value::Object(d.data.clone())), is_error: false },
        other => ToolOutput::json(other.to_json()),
    }
}

/// Build the tools of a component vertex (`ComponentToolkit.get_tools`): one tool per eligible output,
/// honouring the `tools_metadata` rows of the node (rename, re-describe, disable). `base` carries the
/// vertex's resolved inputs; call arguments override them.
pub fn component_toolkit(component: Arc<dyn Component>, node: &NodeData, base: &ComponentContext) -> Vec<DynTool> {
    let template = component.template();
    let outs = eligible_outputs(&template);
    let single = outs.len() == 1;
    let meta_rows: Vec<Value> = node
        .frontend()
        .field(TOOLS_METADATA_FIELD)
        .and_then(|f| f.value.get())
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut tools: Vec<DynTool> = Vec::new();
    for o in outs {
        let default_name = tool_name_for(&template, o, single);
        let row = meta_rows.iter().find(|r| r.get("name").and_then(Value::as_str) == Some(&default_name) || r.get("tags").and_then(Value::as_array).is_some_and(|t| t.iter().any(|x| x.as_str() == Some(&default_name))));
        if row.and_then(|r| r.get("status")).and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let name = row.and_then(|r| r.get("name")).and_then(Value::as_str).map(snake_name).unwrap_or(default_name);
        let description = row
            .and_then(|r| r.get("description"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| if o.info.is_empty() { template.description.clone() } else { o.info.clone() });
        let schema = input_schema(&arg_inputs(&template, o));
        tools.push(Arc::new(ComponentTool {
            component: component.clone(),
            template: template.clone(),
            output: o.name.clone(),
            spec: ToolSpec::new(name, description, schema),
            base: base.clone(),
            component_name: template.name.clone(),
            approval_actions: row.and_then(|r| r.get("approval_actions")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default(),
        }));
    }
    disambiguate_tool_names(tools)
}

// ---------------------------------------------------------------------------------------------
// Flow as tool
// ---------------------------------------------------------------------------------------------

struct ArgMap {
    property: String,
    node_id: String,
    field: String,
}

/// A whole flow exposed as a [`Tool`]: the schema comes from the flow's input nodes, call arguments
/// become `input_value`, `session_id` and tweaks on those nodes (spec 8.2 / 8.4).
pub struct FlowTool {
    engine: Arc<FlowEngine>,
    flow: Arc<FlowDoc>,
    spec: ToolSpec,
    args: Vec<ArgMap>,
    user_id: Option<String>,
}

fn field_json_type(ty: &str) -> &'static str {
    match ty {
        "int" => "integer",
        "float" | "slider" => "number",
        "bool" => "boolean",
        "dict" | "NestedDict" => "object",
        "table" | "tools" => "array",
        _ => "string",
    }
}

impl FlowTool {
    /// Wrap `flow`. `name` and `description` default to the flow's name and description.
    pub fn new(engine: Arc<FlowEngine>, flow: Arc<FlowDoc>, name: Option<&str>, description: Option<&str>) -> Self {
        let mut props = Map::new();
        props.insert("input_value".into(), json!({"type": "string", "title": "Input Value", "description": "Input text for the flow"}));
        props.insert("session_id".into(), json!({"type": "string", "title": "Session Id", "description": "Chat session id (optional)"}));
        let mut args: Vec<ArgMap> = Vec::new();
        for n in &flow.data.nodes {
            if n.kind() != NodeKind::Generic {
                continue;
            }
            let ty = n.component_type();
            let prefix = n.id.split('-').next().unwrap_or("");
            if !(INPUT_TYPES.contains(&ty.as_str()) || INPUT_TYPES.contains(&prefix)) {
                continue;
            }
            for (fname, f) in n.data.frontend().fields() {
                if fname == "code" || fname == "input_value" || fname == "session_id" || !f.show.is_true() || f.advanced.is_true() {
                    continue;
                }
                let prop = if props.contains_key(fname) { format!("{}__{}", n.id, fname) } else { fname.clone() };
                let mut p = Map::new();
                p.insert("type".into(), json!(field_json_type(f.type_name())));
                if let Some(d) = f.display_name.as_str() {
                    p.insert("title".into(), json!(d));
                }
                if let Some(i) = f.info.as_str().filter(|s| !s.is_empty()) {
                    p.insert("description".into(), json!(i));
                }
                props.insert(prop.clone(), Value::Object(p));
                args.push(ArgMap { property: prop, node_id: n.id.clone(), field: fname.clone() });
            }
        }
        let schema = json!({"type": "object", "properties": props, "required": []});
        let flow_name = flow.name.as_str().unwrap_or("flow");
        let spec = ToolSpec::new(
            name.map(snake_name).unwrap_or_else(|| snake_name(flow_name)),
            description.map(str::to_owned).or_else(|| flow.description.as_str().map(str::to_owned)).unwrap_or_else(|| format!("Run the flow '{flow_name}'")),
            schema,
        );
        Self { engine, flow, spec, args, user_id: None }
    }

    /// Run the flow on behalf of `user` (`RunRequest.user_id`: variables and host services of that user).
    pub fn with_user(mut self, user: Option<String>) -> Self {
        self.user_id = user;
        self
    }
}

#[async_trait]
impl Tool for FlowTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn tags(&self) -> Vec<String> {
        vec!["flow".to_owned()]
    }
    async fn call(&self, arguments: Value, ctx: &ToolContext) -> nexura_core::Result<ToolOutput> {
        let Value::Object(mut args) = arguments else {
            return Err(NexuraError::validation("tool arguments must be a JSON object"));
        };
        let input_value = match args.remove("input_value") {
            Some(Value::String(s)) => s,
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let session_id = args.remove("session_id").and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.is_empty()).unwrap_or_else(crate::util::new_id);
        let mut tweaks = Tweaks::new();
        for a in &self.args {
            if let Some(v) = args.remove(&a.property) {
                tweaks.entry(a.node_id.clone()).or_default().insert(a.field.clone(), v);
            }
        }
        if let Some((k, _)) = args.iter().next() {
            return Err(NexuraError::validation(format!("unknown argument '{k}'")));
        }
        let req = RunRequest {
            flow_id: self.flow.id.as_str().map(str::to_owned),
            input_value: Some(input_value),
            input_type: "any".into(),
            output_type: "any".into(),
            session_id: Some(session_id),
            tweaks,
            cancel: ctx.exec.cancel.clone(),
            user_id: self.user_id.clone(),
            ..RunRequest::default()
        };
        match self.engine.run(&self.flow.data, req).await {
            Ok(resp) => Ok(ToolOutput::text(resp.text())),
            Err(e) => Ok(ToolOutput::error(e.to_string())),
        }
    }
}
