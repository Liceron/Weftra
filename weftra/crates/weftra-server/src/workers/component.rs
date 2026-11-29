//! [`WorkerComponent`]: a core [`Component`] whose builds run in a worker process, the conversion of a
//! Langflow frontend node into a [`ComponentTemplate`], and the [`PythonFallback`] that resolves
//! code-carrying nodes the registry does not know.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use weftra_core::component::{InputKind, InputSpec, OutputDef};
use weftra_core::registry::{ComponentFallback, TOOL_OUTPUT_NAME};
use weftra_core::wire::NodeData;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue};
use serde_json::{Map, Value};

use super::pool::{WorkerError, WorkerPool};
use super::protocol::{decode_value, encode_inputs, scrub};

/// What a build asks the worker to run.
#[derive(Debug, Clone)]
pub enum Target {
    /// A component the worker listed (`build {type}`).
    Type(String),
    /// Component source code (`build {code, class_name}`), e.g. a Langflow custom component.
    Code {
        /// Source code.
        code: String,
        /// Class to build when the source defines several.
        class_name: Option<String>,
    },
}

/// A component built by a worker process. One worker `build` computes every output the vertex needs; the
/// other outputs are memoised for the rest of the vertex build.
pub struct WorkerComponent {
    pool: Arc<WorkerPool>,
    template: ComponentTemplate,
    target: Target,
    timeout: Duration,
    require_user: bool,
}

impl WorkerComponent {
    /// A component of `pool` described by `template`. `require_user` refuses builds without a signed-in
    /// user (code components).
    pub fn new(pool: Arc<WorkerPool>, template: ComponentTemplate, target: Target, timeout: Duration, require_user: bool) -> Self {
        Self { pool, template, target, timeout, require_user }
    }

    /// Outputs to compute in one build: the connected ones (all of them when nothing is connected) plus
    /// the requested one; loop and tool outputs never go to the worker.
    fn wanted(&self, output: &str, ctx: &ComponentContext) -> Vec<String> {
        let candidates: Vec<&OutputDef> = self.template.outputs.iter().filter(|o| !o.allows_loop && o.name != TOOL_OUTPUT_NAME).collect();
        let connected = ctx.connected_outputs().filter(|c| !c.is_empty());
        let mut names: Vec<String> = candidates.iter().filter(|o| connected.is_none_or(|c| c.iter().any(|n| n == &o.name))).map(|o| o.name.clone()).collect();
        if !names.iter().any(|n| n == output) {
            names.insert(0, output.to_owned());
        }
        names
    }
}

fn worker_error(e: WorkerError, secrets: &[String]) -> ComponentError {
    let msg = scrub(&e.to_string(), secrets);
    let tb = scrub(e.traceback().trim(), secrets);
    if tb.is_empty() {
        ComponentError::build(msg)
    } else {
        ComponentError::build(format!("{msg}\n\n{tb}"))
    }
}

#[async_trait]
impl Component for WorkerComponent {
    fn template(&self) -> ComponentTemplate {
        self.template.clone()
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        if let Some(v) = ctx.memo_take(output) {
            return Ok(v);
        }
        if self.require_user && ctx.user_id().is_none_or(str::is_empty) {
            return Err(ComponentError::build("custom component code only runs in flows of signed-in users"));
        }
        let wanted = self.wanted(output, ctx);
        let mut secrets = vec![];
        let inputs = encode_inputs(ctx.inputs(), &mut secrets)?;
        let mut body = Map::new();
        match &self.target {
            Target::Type(t) => {
                body.insert("type".into(), Value::from(t.as_str()));
            }
            Target::Code { code, class_name } => {
                body.insert("code".into(), Value::from(code.as_str()));
                body.insert("class_name".into(), class_name.as_deref().map(Value::from).unwrap_or(Value::Null));
            }
        }
        body.insert("inputs".into(), Value::Object(inputs));
        body.insert("output_names".into(), Value::from(wanted.clone()));
        body.insert("vertex_id".into(), Value::from(ctx.vertex_id.as_str()));
        body.insert("session_id".into(), Value::from(ctx.session_id()));
        body.insert("flow_id".into(), Value::from(ctx.flow_id()));
        body.insert("user_id".into(), ctx.user_id().map(Value::from).unwrap_or(Value::Null));
        let resp = self.pool.call("build", body, self.timeout).await.map_err(|e| worker_error(e, &secrets))?;
        if let Some(status) = resp.get("status").filter(|s| !s.is_null()) {
            ctx.set_status(Value::from(scrub(&match status {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            }, &secrets)));
        }
        let outs = resp.get("outputs").and_then(Value::as_object).ok_or_else(|| ComponentError::build("component worker response has no 'outputs' object"))?;
        let mut current = None;
        for name in &wanted {
            let Some(raw) = outs.get(name) else { continue };
            let v = decode_value(raw, &format!("output '{name}'"))?;
            if name == output {
                current = Some(v);
            } else {
                ctx.memo_put(name, v);
            }
        }
        current.ok_or_else(|| ComponentError::build(format!("the component worker returned no value for output '{output}'")))
    }
}

/// A [`ComponentTemplate`] equivalent to a Langflow frontend node, so the registry renders the node back
/// (fields are kept verbatim through [`InputSpec::extra`]) and tool mode sees its inputs and outputs.
pub fn template_from_node(type_name: &str, node: &Value, category: &str) -> ComponentTemplate {
    let s = |k: &str| node.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let b = |k: &str| node.get(k).and_then(Value::as_bool).unwrap_or(false);
    let display = Some(s("display_name")).filter(|d| !d.is_empty()).unwrap_or_else(|| type_name.to_owned());
    let mut t = ComponentTemplate::new(type_name, &display, category);
    t.description = s("description");
    if !s("icon").is_empty() {
        t.icon = s("icon");
    }
    t.documentation = s("documentation");
    t.legacy = b("legacy");
    t.beta = b("beta");
    t.minimized = b("minimized");
    t.keywords = node.pointer("/metadata/keywords").and_then(Value::as_array).map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_owned)).collect()).unwrap_or_default();
    let fields = node.get("template").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut order: Vec<String> = node.get("field_order").and_then(Value::as_array).map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_owned)).collect()).unwrap_or_default();
    for k in fields.keys() {
        if !order.contains(k) {
            order.push(k.clone());
        }
    }
    for name in order {
        if name == "_type" || name == "code" {
            continue;
        }
        let Some(Value::Object(f)) = fields.get(&name) else { continue };
        let fs = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let fb = |k: &str| f.get(k).and_then(Value::as_bool).unwrap_or(false);
        let class = Some(fs("_input_type")).filter(|c| !c.is_empty()).unwrap_or_else(|| "StrInput".into());
        let wire = Some(fs("type")).filter(|c| !c.is_empty()).unwrap_or_else(|| "str".into());
        let display = Some(fs("display_name")).filter(|d| !d.is_empty()).unwrap_or_else(|| name.clone());
        let mut i = InputSpec::new(&name, &display, InputKind::Other { class, wire_type: wire });
        i.value = f.get("value").cloned();
        i.info = fs("info");
        i.required = fb("required");
        i.advanced = fb("advanced");
        i.list = fb("list") || fb("is_list");
        i.tool_mode = fb("tool_mode");
        i.load_from_db = fb("load_from_db");
        i.real_time_refresh = fb("real_time_refresh");
        i.placeholder = fs("placeholder");
        i.hidden = f.get("show").and_then(Value::as_bool) == Some(false);
        i.input_types = f.get("input_types").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect());
        i.extra = f.clone();
        t.inputs.push(i);
    }
    for o in node.get("outputs").and_then(Value::as_array).into_iter().flatten() {
        let Some(name) = o.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { continue };
        let types: Vec<&str> = o.get("types").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let display = o.get("display_name").and_then(Value::as_str).unwrap_or(name);
        let mut d = OutputDef::new(name, display, &types);
        if let Some(m) = o.get("method").and_then(Value::as_str).filter(|m| !m.is_empty()) {
            d.method = m.to_owned();
        }
        let ob = |k: &str, default: bool| o.get(k).and_then(Value::as_bool).unwrap_or(default);
        d.cache = ob("cache", true);
        d.allows_loop = ob("allows_loop", false);
        d.group_outputs = ob("group_outputs", false);
        d.tool_mode = ob("tool_mode", true);
        d.info = o.get("info").and_then(Value::as_str).unwrap_or("").to_owned();
        d.loop_types = o.get("loop_types").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect());
        d.required_inputs = o.get("required_inputs").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect());
        t.outputs.push(d);
    }
    t
}

/// Stamp the registry puts into the `code` field of compiled components (never Python).
pub const NATIVE_CODE_PREFIX: &str = "# native component";

/// The Python source a node carries, unless it is empty or the stub of a compiled component.
pub fn node_python_code(data: &NodeData) -> Option<String> {
    let code = data.frontend().field("code")?.value.get()?.as_str()?;
    let t = code.trim_start();
    (!t.is_empty() && !t.starts_with(NATIVE_CODE_PREFIX)).then(|| code.to_owned())
}

/// The class a code node refers to: `metadata.component_class_name`, else its type (Langflow's rule;
/// `CustomComponent` means "the class defined in the code").
pub fn node_class_name(data: &NodeData, type_name: &str) -> Option<String> {
    data.frontend().metadata_str("component_class_name").filter(|s| !s.is_empty()).map(str::to_owned).or_else(|| (type_name != "CustomComponent" && !type_name.is_empty()).then(|| type_name.to_owned()))
}

/// Resolves nodes the registry has no component for but that carry Python code: they build through the
/// Python worker.
pub struct PythonFallback {
    pool: Arc<WorkerPool>,
    timeout: Duration,
}

impl PythonFallback {
    /// A fallback building through `pool`.
    pub fn new(pool: Arc<WorkerPool>, timeout: Duration) -> Self {
        Self { pool, timeout }
    }
}

impl ComponentFallback for PythonFallback {
    fn resolve(&self, node_id: &str, data: &NodeData) -> Option<(String, Arc<dyn Component>)> {
        let code = node_python_code(data)?;
        let ty = data.component.as_str().filter(|s| !s.is_empty()).map(str::to_owned).unwrap_or_else(|| node_id.split('-').next().unwrap_or("CustomComponent").to_owned());
        let node = serde_json::to_value(data.frontend()).ok()?;
        let template = template_from_node(&ty, &node, "custom_components");
        let class_name = node_class_name(data, &ty);
        let c = WorkerComponent::new(self.pool.clone(), template, Target::Code { code, class_name }, self.timeout, true);
        Some((ty, Arc::new(c)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn frontend_nodes_convert_to_templates_that_render_back() {
        let node = json!({
            "display_name": "Calc", "description": "d", "icon": "wrench",
            "field_order": ["expression", "mode"],
            "template": {
                "_type": "Component",
                "code": {"type": "code", "value": "class Calc: ..."},
                "mode": {"type": "str", "_input_type": "DropdownInput", "options": ["a", "b"], "value": "a", "show": true, "real_time_refresh": true},
                "expression": {"type": "str", "_input_type": "MessageTextInput", "input_types": ["Message"], "value": "", "tool_mode": true, "required": true, "display_name": "Expression"}
            },
            "outputs": [{"name": "calculate", "display_name": "Result", "method": "calculate", "types": ["Message"], "cache": true}]
        });
        let t = template_from_node("CalculateTool", &node, "custom_components");
        assert_eq!(t.display_name, "Calc");
        assert_eq!(t.inputs.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["expression", "mode"]);
        assert!(t.has_tool_mode());
        assert_eq!(t.outputs[0].types, ["Message"]);
        let fe = t.to_frontend_node();
        let mode = fe.field("mode").unwrap();
        assert_eq!(mode.input_type.as_str(), Some("DropdownInput"));
        assert_eq!(mode.options.get().unwrap(), &json!(["a", "b"]));
        assert_eq!(fe.field("expression").unwrap().input_types_slice(), ["Message"]);
        assert_eq!(fe.outputs()[0].method_str(), "calculate");
    }

    #[test]
    fn native_stubs_are_not_python_code() {
        let mut data = NodeData::default();
        let fe = ComponentTemplate::new("X", "X", "c").to_frontend_node();
        data.node = weftra_core::wire::Maybe::Value(fe);
        assert!(node_python_code(&data).is_none());
        data.frontend_mut().field_mut("code").unwrap().value = weftra_core::wire::Maybe::Value(json!("class X(Component): ..."));
        assert_eq!(node_python_code(&data).as_deref(), Some("class X(Component): ..."));
        assert_eq!(node_class_name(&data, "CustomComponent").as_deref(), Some("X"), "metadata.component_class_name wins");
    }
}
