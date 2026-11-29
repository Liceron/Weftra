//! `Prompt Template`: a prompt with dynamic `{variable}` fields.

use async_trait::async_trait;
use weftra_core::wire::{FrontendNode, Maybe, TemplateEntry, TemplateField};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use nexura_text::PromptTemplate;
use serde_json::{json, Value};

use crate::util::*;

/// Variables of a template: `{name}` (f-string) or `{{name}}` (mustache), in order of first appearance.
pub fn template_variables(template: &str, mustache: bool) -> Result<Vec<String>, ComponentError> {
    if !mustache {
        return Ok(PromptTemplate::new(template).map_err(err)?.input_variables().to_vec());
    }
    let mut out: Vec<String> = Vec::new();
    let mut rest = template;
    while let Some(s) = rest.find("{{") {
        let after = &rest[s + 2..];
        let Some(e) = after.find("}}") else { break };
        let name = after[..e].trim();
        if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') && !out.iter().any(|x| x == name) {
            out.push(name.to_owned());
        }
        rest = &after[e + 2..];
    }
    Ok(out)
}

fn render_mustache(template: &str, lookup: &dyn Fn(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(s) = rest.find("{{") {
        out.push_str(&rest[..s]);
        let after = &rest[s + 2..];
        match after.find("}}") {
            Some(e) => {
                out.push_str(&lookup(after[..e].trim()));
                rest = &after[e + 2..];
            }
            None => {
                out.push_str(&rest[s..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Template field of one prompt variable (Langflow's `DefaultPromptField`).
fn variable_field(name: &str) -> TemplateField {
    let spec = InputSpec::new(name, name, InputKind::Other { class: "DefaultPromptField".into(), wire_type: "str".into() }).with_input_types(&["Message", "Text"]);
    let mut f = spec.to_template_field();
    f.multiline = true.into();
    f.show = true.into();
    f.advanced = false.into();
    f.dynamic = false.into();
    f.value = Maybe::Value(json!(""));
    f
}

/// `Prompt Template` component.
pub struct PromptTemplateComponent;

#[async_trait]
impl Component for PromptTemplateComponent {
    fn template(&self) -> ComponentTemplate {
        let mut tool = InputSpec::message_text("tool_placeholder", "Tool Placeholder").tool_mode().advanced().info("A placeholder input for tool mode.");
        tool.hidden = true;
        let mut t = ComponentTemplate::new("Prompt Template", "Prompt Template", "models_and_agents")
            .description("Create a prompt template with dynamic variables.")
            .icon("prompts")
            .input(InputSpec::new("template", "Template", InputKind::Prompt { mustache: false }))
            .input(InputSpec::bool("use_double_brackets", "Use Double Brackets").value(json!(false)).advanced().real_time_refresh().info("Use {{variable}} syntax instead of {variable}."))
            .input(tool)
            .output(OutputDef::new("prompt", "Prompt", &["Message"]).method("build_prompt"));
        t.documentation = "https://docs.langflow.org/components-prompts".into();
        t
    }

    /// Keeps the variable fields in sync with the template text (Langflow's `process_prompt_template`).
    fn update_build_config(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        if field != "template" && field != "use_double_brackets" {
            return Ok(());
        }
        let mustache = if field == "use_double_brackets" {
            value.as_bool().unwrap_or(false)
        } else {
            node.field("use_double_brackets").and_then(|f| f.value.get()).and_then(Value::as_bool).unwrap_or(false)
        };
        let template = if field == "template" {
            value.as_str().unwrap_or_default().to_owned()
        } else {
            node.field("template").and_then(|f| f.value.get()).and_then(Value::as_str).unwrap_or_default().to_owned()
        };
        if field == "use_double_brackets" {
            if let Some(t) = node.field_mut("template") {
                t.ty = Maybe::Value(if mustache { "mustache" } else { "prompt" }.to_owned());
                t.input_type = Maybe::Value(if mustache { "MustachePromptInput" } else { "PromptInput" }.to_owned());
            }
        }
        let vars = template_variables(&template, mustache)?;
        let old: Vec<String> = node
            .custom_fields
            .get()
            .and_then(|c| c.get("template"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        let tpl = node.template_mut();
        for o in old.iter().filter(|o| !vars.contains(o)) {
            tpl.shift_remove(o);
        }
        for v in &vars {
            if !tpl.contains_key(v) {
                tpl.insert(v.clone(), TemplateEntry::Field(Box::new(variable_field(v))));
            }
        }
        node.custom_fields = Maybe::Value(json!({ "template": vars }));
        Ok(())
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let template = ctx.text("template")?;
        let mustache = bool_or(ctx, "use_double_brackets", false)?;
        let vars = template_variables(&template, mustache)?;
        let value_of = |name: &str| -> String { ctx.input(name).and_then(|v| v.to_text().ok()).unwrap_or_default() };
        let text = if mustache {
            render_mustache(&template, &|n| value_of(n))
        } else {
            let values = vars.iter().map(|v| (v.clone(), value_of(v))).collect();
            PromptTemplate::new(template.as_str()).map_err(err)?.format(&values).map_err(err)?
        };
        ctx.set_status(json!(text));
        Ok(message_value(text))
    }
}
