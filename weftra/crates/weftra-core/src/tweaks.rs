//! Tweaks: per-run overrides of template values, applied to the flow data before the graph is built.

use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::wire::{FlowData, Maybe, TemplateEntry, TemplateField};

/// `{ "<node id or display name>": {"<field>": value, ...} }`.
pub type Tweaks = IndexMap<String, Map<String, Value>>;

/// Fields tweaks may never modify.
pub const PROTECTED_FIELDS: &[&str] = &["code", "_type"];

/// What a tweak application did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TweakReport {
    /// `(node id, field)` pairs applied.
    pub applied: Vec<(String, String)>,
    /// Tweaks that matched no node, no field or a protected field, with the reason.
    pub ignored: Vec<String>,
}

/// Parse the JSON form `{node: {field: value}}` into [`Tweaks`].
pub fn tweaks_from_value(v: &Value) -> Tweaks {
    let mut out = Tweaks::new();
    if let Value::Object(m) = v {
        for (k, f) in m {
            if let Value::Object(fields) = f {
                out.insert(k.clone(), fields.clone());
            }
        }
    }
    out
}

/// Apply tweaks by node id or display name:
/// * `file` fields write `file_path`;
/// * dict/NestedDict fields merge object tweaks into the existing value;
/// * an object tweak on any other field patches field attributes (`{"value": .., "options": ..}`);
/// * setting a value clears `load_from_db` (the literal is no longer a variable name);
/// * protected fields (`code`) and `override_skip` fields are never touched.
pub fn apply_tweaks(data: &mut FlowData, tweaks: &Tweaks) -> TweakReport {
    let mut report = TweakReport::default();
    for (key, fields) in tweaks {
        let mut matched = false;
        for node in &mut data.nodes {
            let by_id = node.id == *key;
            let by_name = !by_id && node.display_name() == Some(key.as_str());
            if !by_id && !by_name {
                continue;
            }
            matched = true;
            let node_id = node.id.clone();
            let fe = node.data.frontend_mut();
            for (fname, fvalue) in fields {
                if PROTECTED_FIELDS.contains(&fname.as_str()) {
                    report.ignored.push(format!("{node_id}.{fname}: protected field"));
                    continue;
                }
                let tmpl = fe.template_mut();
                let Some(TemplateEntry::Field(field)) = tmpl.get_mut(fname) else {
                    report.ignored.push(format!("{node_id}.{fname}: no such field"));
                    continue;
                };
                if field.override_skip.is_true() {
                    report.ignored.push(format!("{node_id}.{fname}: override_skip"));
                    continue;
                }
                apply_one(field, fvalue);
                report.applied.push((node_id.clone(), fname.clone()));
            }
        }
        if !matched {
            report.ignored.push(format!("{key}: no node with this id or display name"));
        }
    }
    report
}

fn apply_one(field: &mut TemplateField, tweak: &Value) {
    let ty = field.type_name().to_owned();
    match (ty.as_str(), tweak) {
        ("file", v) => {
            field.file_path = Maybe::Value(v.clone());
            clear_load_from_db(field);
        }
        ("dict" | "NestedDict", Value::Object(patch)) => {
            let mut merged = match field.value.get() {
                Some(Value::Object(o)) => o.clone(),
                _ => Map::new(),
            };
            for (k, v) in patch {
                merged.insert(k.clone(), v.clone());
            }
            field.value = Maybe::Value(Value::Object(merged));
            clear_load_from_db(field);
        }
        (_, Value::Object(patch)) => {
            // attribute patch: known attributes are set on the typed field through JSON
            let mut as_json = serde_json::to_value(&*field).unwrap_or(Value::Null);
            if let Value::Object(m) = &mut as_json {
                for (k, v) in patch {
                    m.insert(k.clone(), v.clone());
                }
            }
            if let Ok(updated) = serde_json::from_value::<TemplateField>(as_json) {
                *field = updated;
            }
            if patch.contains_key("value") {
                clear_load_from_db(field);
            }
        }
        (_, v) => {
            field.value = Maybe::Value(v.clone());
            clear_load_from_db(field);
        }
    }
}

/// Global-variable default fields (spec 10 2.6, Langflow `global_variable_defaults`): `defaults` maps a
/// field *display name* to a variable name (build it from the owner's variables in order; a later
/// variable wins). Every visible (`show != false`) field of wire type `str` that is not already
/// `load_from_db` and is empty (`null` / `""`) and whose display name is in `defaults` gets
/// `value = <variable name>` and `load_from_db = true`. Request-local: apply it to a copy of the stored
/// flow. Returns the `(node id, field)` pairs set.
pub fn apply_default_fields(data: &mut FlowData, defaults: &IndexMap<String, String>) -> Vec<(String, String)> {
    let mut applied = Vec::new();
    if defaults.is_empty() {
        return applied;
    }
    for node in &mut data.nodes {
        let node_id = node.id.clone();
        let Some(fe) = node.data.node.get_mut() else { continue };
        let Some(tmpl) = fe.template.get_mut() else { continue };
        for (fname, entry) in tmpl.iter_mut() {
            let TemplateEntry::Field(field) = entry else { continue };
            if matches!(field.show, Maybe::Value(false)) || field.type_name() != "str" || field.is_load_from_db() {
                continue;
            }
            let empty = match field.value.get() {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.is_empty(),
                _ => false,
            };
            if !empty {
                continue;
            }
            let Some(display) = field.display_name.as_str() else { continue };
            let Some(var) = defaults.get(display) else { continue };
            field.value = Maybe::Value(Value::String(var.clone()));
            field.load_from_db = Maybe::Value(true);
            applied.push((node_id.clone(), fname.clone()));
        }
    }
    applied
}

fn clear_load_from_db(field: &mut TemplateField) {
    if field.load_from_db.is_value() {
        field.load_from_db = Maybe::Value(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{ComponentTemplate, InputSpec, OutputDef};
    use crate::wire::{NodeData, NodeDoc};
    use serde_json::json;

    fn node() -> NodeDoc {
        let t = ComponentTemplate::new("Echo", "My Echo", "t")
            .input(InputSpec::message_text("text", "Text").value(json!("orig")))
            .input(InputSpec::secret("api_key", "Key").value(json!("OPENAI_API_KEY")))
            .input(InputSpec::dict("headers", "Headers").value(json!({"a": "1"})))
            .input(InputSpec::file("path", "File", &["txt"]))
            .output(OutputDef::new("out", "Out", &["Message"]));
        NodeDoc {
            id: "Echo-1".into(),
            node_type: "genericNode".to_owned().into(),
            position: Maybe::Absent,
            data: NodeData { id: "Echo-1".to_owned().into(), component: "Echo".to_owned().into(), node: Maybe::Value(t.to_frontend_node()), ..NodeData::default() },
            extra: Map::new(),
        }
    }

    fn data() -> FlowData {
        FlowData { nodes: vec![node()], edges: vec![], viewport: Maybe::Absent, extra: Map::new() }
    }

    #[test]
    fn tweaks_by_id_and_display_name_clear_load_from_db() {
        let mut d = data();
        let tw = tweaks_from_value(&json!({"Echo-1": {"text": "new", "api_key": "sk-test"}}));
        let r = apply_tweaks(&mut d, &tw);
        assert_eq!(r.applied.len(), 2);
        let fe = d.nodes[0].data.frontend();
        assert_eq!(fe.field("text").unwrap().value, Maybe::Value(json!("new")));
        let k = fe.field("api_key").unwrap();
        assert_eq!(k.value, Maybe::Value(json!("sk-test")));
        assert!(!k.is_load_from_db());
        let mut d = data();
        let r = apply_tweaks(&mut d, &tweaks_from_value(&json!({"My Echo": {"text": "byname"}})));
        assert_eq!(r.applied, vec![("Echo-1".to_owned(), "text".to_owned())]);
        assert_eq!(d.nodes[0].data.frontend().field("text").unwrap().value, Maybe::Value(json!("byname")));
    }

    #[test]
    fn dict_merge_file_path_attribute_patch_and_protected() {
        let mut d = data();
        let tw = tweaks_from_value(&json!({"Echo-1": {
            "headers": {"b": "2"}, "path": "/tmp/x.txt", "text": {"value": "patched", "advanced": true}, "code": "evil", "nope": 1}}));
        let r = apply_tweaks(&mut d, &tw);
        let fe = d.nodes[0].data.frontend();
        assert_eq!(fe.field("headers").unwrap().value, Maybe::Value(json!({"a": "1", "b": "2"})));
        assert_eq!(fe.field("path").unwrap().file_path, Maybe::Value(json!("/tmp/x.txt")));
        let t = fe.field("text").unwrap();
        assert_eq!(t.value, Maybe::Value(json!("patched")));
        assert!(t.advanced.is_true());
        assert!(fe.field("code").unwrap().value.get().unwrap().as_str().unwrap().starts_with("# native"));
        assert_eq!(r.ignored.len(), 2);
        let r = apply_tweaks(&mut d, &tweaks_from_value(&json!({"Ghost": {"x": 1}})));
        assert_eq!(r.ignored.len(), 1);
    }

    #[test]
    fn default_fields_fill_only_empty_visible_str_fields() {
        let t = ComponentTemplate::new("Echo", "My Echo", "t")
            .input(InputSpec::secret("api_key", "API Key"))
            .input(InputSpec::str("base_url", "Base URL").value(json!("http://set")))
            .input(InputSpec::str("org", "Organization"))
            .input(InputSpec::int("n", "Organization Count"))
            .output(OutputDef::new("out", "Out", &["Message"]));
        let mut n = node();
        n.data.node = Maybe::Value(t.to_frontend_node());
        // a hidden str field is never touched
        let mut hidden = InputSpec::str("hidden", "Organization");
        hidden.hidden = true;
        n.data.frontend_mut().template_mut().insert("hidden".into(), TemplateEntry::Field(Box::new(hidden.to_template_field())));
        let stored = FlowData { nodes: vec![n], edges: vec![], viewport: Maybe::Absent, extra: Map::new() };
        let mut d = stored.clone();
        let mut defaults = IndexMap::new();
        defaults.insert("API Key".to_owned(), "OLD_KEY".to_owned());
        defaults.insert("Base URL".to_owned(), "URL_VAR".to_owned());
        defaults.insert("Organization".to_owned(), "ORG".to_owned());
        // a later variable for the same display name wins
        defaults.insert("API Key".to_owned(), "NEW_KEY".to_owned());
        let applied = apply_default_fields(&mut d, &defaults);
        // api_key is load_from_db already (secret default) with an empty value: skipped
        assert_eq!(applied, vec![("Echo-1".to_owned(), "org".to_owned())]);
        let fe = d.nodes[0].data.frontend();
        assert_eq!(fe.field("org").unwrap().value, Maybe::Value(json!("ORG")));
        assert!(fe.field("org").unwrap().is_load_from_db());
        assert_eq!(fe.field("base_url").unwrap().value, Maybe::Value(json!("http://set")));
        assert_eq!(fe.field("hidden").unwrap().value, Maybe::Value(json!("")));
        // a secret that is not load_from_db and empty is filled with the later variable
        let mut d2 = stored.clone();
        d2.nodes[0].data.frontend_mut().field_mut("api_key").unwrap().load_from_db = Maybe::Value(false);
        apply_default_fields(&mut d2, &defaults);
        assert_eq!(d2.nodes[0].data.frontend().field("api_key").unwrap().value, Maybe::Value(json!("NEW_KEY")));
        // the stored flow is untouched (the function works on the copy it is given)
        assert_eq!(stored.nodes[0].data.frontend().field("org").unwrap().value, Maybe::Value(json!("")));
    }
}
