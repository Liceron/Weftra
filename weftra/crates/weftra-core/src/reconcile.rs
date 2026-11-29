//! Template reconciliation on import (spec 10, 3.2): bring a stored node in line with the registry's
//! current template without losing stored values (the Langflow frontend's outdated-node update).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::component::ComponentTemplate;
use crate::registry::{ComponentRegistry, TOOLS_METADATA_FIELD};
use crate::wire::{FlowData, Maybe, NodeDoc, NodeKind, OutputSpec, TemplateEntry};

/// `added_field`: a registry field missing in the node was added with its default.
pub const NOTE_ADDED_FIELD: &str = "added_field";
/// `unknown_field`: the node has a field the registry does not know (kept, ignored by the component).
pub const NOTE_UNKNOWN_FIELD: &str = "unknown_field";
/// `selected_output`: the node's `selected_output` does not exist; it fell back to the first output.
pub const NOTE_SELECTED_OUTPUT: &str = "selected_output";
/// `outputs_updated`: the node's outputs differed from the registry's and were replaced.
pub const NOTE_OUTPUTS_UPDATED: &str = "outputs_updated";

/// One finding of [`reconcile_node`] (surfaced as `warning` build events and in the upload response
/// under `"reconciled"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileNote {
    /// Node id.
    pub node_id: String,
    /// One of the `NOTE_*` codes.
    pub kind: String,
    /// The field or output concerned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// Human readable message.
    pub message: String,
}

impl ReconcileNote {
    fn new(node_id: &str, kind: &str, field: Option<&str>, message: String) -> Self {
        Self { node_id: node_id.to_owned(), kind: kind.to_owned(), field: field.map(str::to_owned), message }
    }
}

/// Fields kept from the stored node when both sides have the field.
fn merge_stored(stored: &crate::wire::TemplateField, registry: &crate::wire::TemplateField) -> crate::wire::TemplateField {
    let mut f = registry.clone();
    if stored.value.is_value() {
        f.value = stored.value.clone();
    }
    if stored.load_from_db.is_value() {
        f.load_from_db = stored.load_from_db.clone();
    }
    if stored.file_path.is_value() {
        f.file_path = stored.file_path.clone();
    }
    if stored.proxy.is_value() {
        f.proxy = stored.proxy.clone();
    }
    // dynamic option lists filled by `update_build_config` (flows, KBs, models) survive the merge
    if registry.options.get().is_none_or(|o| o.as_array().is_some_and(Vec::is_empty)) && stored.options.is_value() {
        f.options = stored.options.clone();
    }
    f
}

fn custom_field_names(node: &NodeDoc) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(Value::Object(m)) = node.data.frontend().custom_fields.get() {
        for v in m.values() {
            if let Value::Array(a) = v {
                out.extend(a.iter().filter_map(Value::as_str).map(str::to_owned));
            }
        }
    }
    out
}

/// Reconcile one node with its registry template:
/// * registry fields missing in the node are added with registry defaults (`added_field`);
/// * fields present in both take type, options and display metadata from the registry and `value`,
///   `load_from_db`, `file_path` (and a group `proxy`) from the node;
/// * fields unknown to the registry are kept (`unknown_field`; dynamic prompt variables listed in
///   `custom_fields` and `tools_metadata` are not reported);
/// * outputs come from the registry (keeping each stored output's `selected` / `hidden`), except for
///   components with dynamic outputs ([`ComponentTemplate::dynamic_outputs`]) or nodes in tool mode,
///   whose stored outputs are kept;
/// * `selected_output` must name an output, else it falls back to the first one (`selected_output`).
pub fn reconcile_node(node: &mut NodeDoc, template: &ComponentTemplate) -> Vec<ReconcileNote> {
    reconcile_node_with(node, template, &[])
}

/// [`reconcile_node`] that keeps the stored outputs when an output in `connected` (names with outgoing
/// edges) does not exist in the registry, so a flow's wiring is never cut by reconciliation.
pub fn reconcile_node_with(node: &mut NodeDoc, template: &ComponentTemplate, connected: &[String]) -> Vec<ReconcileNote> {
    let mut notes = Vec::new();
    let id = node.id.clone();
    let registry = template.to_frontend_node();
    let custom = custom_field_names(node);
    let fe = node.data.frontend_mut();
    let stored_tmpl: IndexMap<String, TemplateEntry> = fe.template.get().cloned().unwrap_or_default();
    let mut merged: IndexMap<String, TemplateEntry> = IndexMap::new();
    for (name, rentry) in registry.template() {
        let entry = match (rentry, stored_tmpl.get(name)) {
            (TemplateEntry::Field(rf), Some(TemplateEntry::Field(sf))) => {
                if name == "code" {
                    TemplateEntry::Field(sf.clone())
                } else {
                    TemplateEntry::Field(Box::new(merge_stored(sf, rf)))
                }
            }
            (TemplateEntry::Field(rf), None) => {
                if name != "code" {
                    notes.push(ReconcileNote::new(&id, NOTE_ADDED_FIELD, Some(name), format!("field '{name}' was added with its default value")));
                }
                TemplateEntry::Field(rf.clone())
            }
            (other, _) => other.clone(),
        };
        merged.insert(name.clone(), entry);
    }
    let mut extra_order: Vec<String> = Vec::new();
    for (name, sentry) in &stored_tmpl {
        if merged.contains_key(name) {
            continue;
        }
        if matches!(sentry, TemplateEntry::Field(_)) && name != TOOLS_METADATA_FIELD && !custom.contains(name) {
            notes.push(ReconcileNote::new(&id, NOTE_UNKNOWN_FIELD, Some(name), format!("field '{name}' is not known to component '{}' and is ignored", template.name)));
        }
        merged.insert(name.clone(), sentry.clone());
        extra_order.push(name.clone());
    }
    fe.template = Maybe::Value(merged);
    let mut order: Vec<String> = registry.field_order.as_slice().to_vec();
    for n in fe.field_order.as_slice().iter().chain(extra_order.iter()) {
        if !order.contains(n) && fe.template().contains_key(n) {
            order.push(n.clone());
        }
    }
    fe.field_order = Maybe::Value(order);

    let stored_outputs: Vec<OutputSpec> = fe.outputs().to_vec();
    let orphaned = connected.iter().any(|c| registry.outputs().iter().all(|o| o.name_str() != c));
    let keep_outputs = (template.dynamic_outputs || fe.tool_mode.is_true() || orphaned) && !stored_outputs.is_empty();
    if !keep_outputs {
        let mut outs: Vec<OutputSpec> = registry.outputs().to_vec();
        for o in &mut outs {
            if let Some(s) = stored_outputs.iter().find(|s| s.name_str() == o.name_str()) {
                if s.selected.is_value() && o.types_slice().iter().any(|t| Some(t.as_str()) == s.selected.as_str()) {
                    o.selected = s.selected.clone();
                }
                if s.hidden.is_value() {
                    o.hidden = s.hidden.clone();
                }
            }
        }
        let stored_names: Vec<&str> = stored_outputs.iter().map(OutputSpec::name_str).collect();
        let new_names: Vec<&str> = outs.iter().map(OutputSpec::name_str).collect();
        if !stored_outputs.is_empty() && stored_names != new_names {
            notes.push(ReconcileNote::new(&id, NOTE_OUTPUTS_UPDATED, None, format!("outputs {stored_names:?} were replaced by {new_names:?}")));
        }
        fe.base_classes = registry.base_classes.clone();
        fe.outputs = Maybe::Value(outs);
    }
    let first = fe.outputs().first().map(|o| o.name_str().to_owned());
    if let Some(sel) = node.data.selected_output.as_str().map(str::to_owned) {
        let exists = node.data.frontend().outputs().iter().any(|o| o.name_str() == sel);
        if !exists {
            notes.push(ReconcileNote::new(&id, NOTE_SELECTED_OUTPUT, Some(&sel), format!("selected output '{sel}' does not exist; using '{}'", first.clone().unwrap_or_default())));
            node.data.selected_output = first.into();
        }
    }
    notes
}

/// Reconcile every registered component node of a flow (unknown types and notes are left alone).
pub fn reconcile_flow(data: &mut FlowData, registry: &ComponentRegistry) -> Vec<ReconcileNote> {
    let mut notes = Vec::new();
    let data_edges: Vec<(String, String)> = data.edges.iter().filter_map(|e| e.resolve().ok().map(|r| (e.source.clone(), r.source.name_str().to_owned()))).collect();
    for node in &mut data.nodes {
        if node.kind() != NodeKind::Generic || crate::graph::is_group_node(node) {
            continue;
        }
        let Some((canonical, _)) = registry.resolve_for_node(&node.id, &node.data) else { continue };
        let Some(t) = registry.template(&canonical) else { continue };
        let t = t.clone();
        let connected: Vec<String> = data_edges.iter().filter(|(src, _)| *src == node.id).map(|(_, o)| o.clone()).collect();
        notes.extend(reconcile_node_with(node, &t, &connected));
    }
    notes
}
