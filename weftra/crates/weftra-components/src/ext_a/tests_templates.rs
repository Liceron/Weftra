//! Template parity of the slice (a) components with the Langflow classes (spec 10, 1.6.1): keys, field
//! names, `_input_type`, wire types, options, outputs and methods, legacy flags.

use weftra_core::wire::FrontendNode;
use weftra_core::ComponentRegistry;
use serde_json::{json, Value};

use super::KEYS;
use crate::*;

fn reg() -> ComponentRegistry {
    builtin_registry(BuiltinOptions::default())
}

fn node(r: &ComponentRegistry, ty: &str) -> FrontendNode {
    r.frontend_node(ty).unwrap_or_else(|| panic!("{ty} not registered"))
}

fn outputs(n: &FrontendNode) -> Vec<(String, String)> {
    n.outputs().iter().map(|o| (o.name_str().to_owned(), o.method_str().to_owned())).collect()
}

fn field(n: &FrontendNode, name: &str, ty: &str, input_type: &str) {
    let f = n.field(name).unwrap_or_else(|| panic!("missing field {name}"));
    assert_eq!(f.type_name(), ty, "{name} wire type");
    assert_eq!(f.input_type.as_str(), Some(input_type), "{name} _input_type");
}

fn fields(n: &FrontendNode) -> Vec<String> {
    n.field_order.as_slice().to_vec()
}

fn o(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned())).collect()
}

#[test]
fn every_slice_a_key_is_registered_and_round_trips() {
    let r = reg();
    assert_eq!(KEYS.len(), 32);
    for k in KEYS {
        let n = node(&r, k);
        let v = serde_json::to_value(&n).unwrap();
        let back: FrontendNode = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), v, "{k}");
        assert_eq!(r.canonical_name(k), Some(*k));
    }
}

#[test]
fn legacy_flags_match_langflow() {
    let r = reg();
    let legacy = ["FlowTool", "AlterMetadata", "CreateData", "CreateList", "DataFrameOperations", "DataOperations", "ExtractaKey", "FilterDataValues", "MergeDataComponent", "OutputParser", "ParseDataFrame", "ParseJSONData", "UpdateData", "GuardrailValidator"];
    for k in KEYS {
        assert_eq!(r.template(k).unwrap().legacy, legacy.contains(k), "{k} legacy flag");
    }
}

#[test]
fn outputs_and_methods() {
    let r = reg();
    let cases: &[(&str, &[(&str, &str)])] = &[
        ("MockDataGenerator", &[("dataframe_output", "generate_dataframe_output"), ("message_output", "generate_message_output"), ("data_output", "generate_data_output")]),
        ("MergeFlows", &[("done", "run")]),
        ("FlowTool", &[("api_build_tool", "build_tool")]),
        ("HumanInput", &[("branch_approve", "route_branch"), ("branch_reject", "route_branch")]),
        ("Listen", &[("data", "listen_for_data")]),
        ("Notify", &[("result", "notify_components")]),
        ("Webhook", &[("output_data", "build_data")]),
        ("OpenAIToolsAgent", &[("response", "message_response"), ("agent", "build_agent")]),
        ("OpenAPIAgent", &[("response", "message_response"), ("agent", "build_agent")]),
        ("SQLAgent", &[("response", "message_response"), ("agent", "build_agent")]),
        ("ToolCallingAgent", &[("response", "message_response"), ("agent", "build_agent")]),
        ("BatchRunComponent", &[("batch_results", "run_batch")]),
        ("GuardrailValidator", &[("pass_result", "pass_message"), ("failed_result", "fail_message"), ("data_result", "result_data")]),
        ("GuardrailValidatorV2", &[("pass_result", "pass_message"), ("failed_result", "fail_message"), ("data_result", "result_data")]),
        ("LLMSelectorComponent", &[("output", "route_to_model"), ("selected_model_info", "get_selected_model_info"), ("routing_decision", "get_routing_decision")]),
        ("SmartRouter", &[("category_1_result", "process_case"), ("category_2_result", "process_case")]),
        ("AlterMetadata", &[("data", "process_output"), ("dataframe", "as_dataframe")]),
        ("CreateData", &[("data", "build_data")]),
        ("CreateList", &[("list", "create_list"), ("dataframe", "as_dataframe")]),
        ("DataFrameOperations", &[("output", "perform_operation")]),
        ("DataOperations", &[("data_output", "as_data")]),
        ("DynamicCreateData", &[("form_data", "process_form"), ("message", "get_message")]),
        ("ExtractaKey", &[("extracted_data", "extract_key")]),
        ("FilterDataValues", &[("filtered_data", "filter_data")]),
        ("MergeDataComponent", &[("combined_data", "combine_data")]),
        ("Operations", &[("message_output", "as_message")]),
        ("OutputParser", &[("format_instructions", "format_instructions"), ("output_parser", "build_parser")]),
        ("ParseDataFrame", &[("text", "parse_data")]),
        ("ParseJSONData", &[("filtered_data", "filter_data")]),
        ("UpdateData", &[("data", "build_data")]),
        ("InboundWebhookTrigger", &[("trigger_event", "build_event")]),
        ("ScheduleTrigger", &[("trigger_event", "build_event")]),
    ];
    for (k, expected) in cases {
        assert_eq!(outputs(&node(&r, k)), o(expected), "{k} outputs");
    }
    assert_eq!(cases.len(), 32);
}

#[test]
fn field_names_kinds_and_options() {
    let r = reg();
    let n = node(&r, "HumanInput");
    assert_eq!(fields(&n), ["prompt", "decisions", "timeout", "enable_fallback"]);
    field(&n, "decisions", "actionPicker", "ActionPickerInput");
    field(&n, "timeout", "duration", "DurationInput");
    assert_eq!(n.field("timeout").unwrap().options.get(), Some(&json!(["Minutes", "Hours", "Days"])));
    assert_eq!(n.field("decisions").unwrap().value.get(), Some(&json!(["Approve", "Reject"])));
    assert!(!n.field("timeout").unwrap().show.is_true());

    let n = node(&r, "Notify");
    assert_eq!(fields(&n), ["context_key", "input_value", "append"]);
    field(&n, "input_value", "other", "HandleInput");
    assert_eq!(n.field("input_value").unwrap().input_types_slice(), ["Data", "JSON", "Message", "DataFrame", "Table"]);
    assert_eq!(node(&r, "Listen").field("context_key").unwrap().input_types_slice(), ["Message"]);

    let n = node(&r, "Webhook");
    assert_eq!(fields(&n), ["data", "curl", "endpoint"]);
    assert_eq!(n.field("endpoint").unwrap().value.get(), Some(&json!("BACKEND_URL")));
    assert_eq!(n.field("curl").unwrap().value.get(), Some(&json!("CURL_WEBHOOK")));

    let n = node(&r, "BatchRunComponent");
    assert_eq!(fields(&n), ["model", "api_key", "base_url_ibm_watsonx", "project_id", "system_message", "df", "column_name", "output_column_name", "enable_metadata"]);
    field(&n, "model", "model", "ModelInput");
    field(&n, "df", "other", "DataFrameInput");
    assert_eq!(n.field("output_column_name").unwrap().value.get(), Some(&json!("model_response")));
    assert_eq!(n.field("base_url_ibm_watsonx").unwrap().options.get().and_then(Value::as_array).map(Vec::len), Some(6));

    let n = node(&r, "SmartRouter");
    assert_eq!(fields(&n), ["model", "api_key", "input_text", "routes", "message", "enable_else_output", "custom_prompt"]);
    field(&n, "routes", "table", "TableInput");

    let n = node(&r, "GuardrailValidatorV2");
    assert_eq!(n.field("checking_method").unwrap().options.get(), Some(&json!(["AI checks", "Rules + AI", "Rules only"])));
    assert_eq!(n.field("medium_risk_action").unwrap().value.get(), Some(&json!("block")));
    field(&n, "block_threshold", "slider", "SliderInput");

    let n = node(&r, "Operations");
    field(&n, "input_type", "tab", "TabInput");
    field(&n, "operation", "sortableList", "SortableListInput");
    assert_eq!(n.field("operation").unwrap().options.get().and_then(Value::as_array).map(Vec::len), Some(10));
    assert!(!n.field("data").unwrap().show.is_true());
    assert_eq!(fields(&n).len(), 45);

    let n = node(&r, "DataOperations");
    assert_eq!(fields(&n), ["data", "operations", "select_keys_input", "append_update_data", "remove_keys_input", "rename_keys_input", "mapped_json_display", "selected_key", "query"]);
    let n = node(&r, "DataFrameOperations");
    assert_eq!(n.field("operation").unwrap().options.get().and_then(Value::as_array).map(Vec::len), Some(12));
    assert_eq!(n.field("merge_how").unwrap().options.get(), Some(&json!(["inner", "outer", "left", "right"])));

    let n = node(&r, "ScheduleTrigger");
    assert_eq!(fields(&n), ["event_payload", "cron_expression", "timezone", "catchup_policy", "share_session"]);
    assert_eq!(n.field("cron_expression").unwrap().value.get(), Some(&json!("0 8 * * 1-5")));
    let n = node(&r, "InboundWebhookTrigger");
    assert_eq!(fields(&n), ["event_payload", "payload_schema", "share_session"]);
    trigger_field_attributes(&r);

    let n = node(&r, "ToolCallingAgent");
    assert_eq!(fields(&n), ["tools", "input_value", "handle_parsing_errors", "verbose", "max_iterations", "model", "api_key", "base_url_ibm_watsonx", "project_id", "system_prompt", "chat_history"]);
    let n = node(&r, "SQLAgent");
    assert_eq!(fields(&n), ["input_value", "handle_parsing_errors", "verbose", "max_iterations", "model", "api_key", "base_url_ibm_watsonx", "project_id", "database_uri", "extra_tools"]);
    let n = node(&r, "OpenAPIAgent");
    field(&n, "path", "file", "FileInput");
    let n = node(&r, "LLMSelectorComponent");
    assert_eq!(fields(&n), ["models", "input_value", "judge_llm", "optimization", "use_openrouter_specs", "timeout", "fallback_to_first"]);
    let n = node(&r, "CreateData");
    assert_eq!(n.field("number_of_fields").unwrap().range_spec.get().unwrap()["max"], json!(15.0));
    let n = node(&r, "DynamicCreateData");
    field(&n, "form_fields", "table", "TableInput");
    let n = node(&r, "AlterMetadata");
    field(&n, "metadata", "NestedDict", "NestedDictInput");
    let n = node(&r, "MergeDataComponent");
    assert_eq!(n.field("operation").unwrap().options.get(), Some(&json!(["Concatenate", "Append", "Merge", "Join"])));
    let n = node(&r, "FilterDataValues");
    assert_eq!(n.field("operator").unwrap().options.get(), Some(&json!(["equals", "not equals", "contains", "starts with", "ends with"])));
}

#[test]
fn dynamic_output_components_are_marked() {
    let r = reg();
    for k in ["HumanInput", "SmartRouter", "Operations"] {
        assert!(r.template(k).unwrap().dynamic_outputs, "{k}");
    }
}

/// Per-field attributes of the trigger components against `lfx/components/triggers` (Langflow 1.13.4).
fn trigger_field_attributes(r: &ComponentRegistry) {
    // (field, wire type, _input_type, advanced, required, default value, input_types)
    type Row<'a> = (&'a str, &'a str, &'a str, bool, bool, Value, &'a [&'a str]);
    let check = |ty: &str, rows: &[Row]| {
        let n = node(r, ty);
        for (name, wire, input_type, advanced, required, value, input_types) in rows {
            field(&n, name, wire, input_type);
            let f = n.field(name).unwrap();
            assert_eq!(f.advanced.is_true(), *advanced, "{ty}.{name} advanced");
            assert_eq!(f.required.is_true(), *required, "{ty}.{name} required");
            if !value.is_null() {
                assert_eq!(f.value.get(), Some(value), "{ty}.{name} value");
            }
            assert_eq!(f.input_types_slice(), *input_types, "{ty}.{name} input_types");
            assert!(f.info.get().is_some_and(|i| !i.is_empty()), "{ty}.{name} info");
        }
        let t = r.template(ty).unwrap();
        assert_eq!(t.documentation, "https://docs.langflow.org/triggers");
        assert_eq!(outputs(&n), o(&[("trigger_event", "build_event")]));
        // Langflow's `Data` (this crate also advertises its `JSON` alias)
        assert_eq!(n.outputs()[0].types_slice()[0], "Data");
    };
    check(
        "ScheduleTrigger",
        &[
            ("event_payload", "str", "MultilineInput", true, false, Value::Null, &[]),
            ("cron_expression", "str", "MessageTextInput", false, true, json!("0 8 * * 1-5"), &[]),
            ("timezone", "str", "MessageTextInput", false, true, json!("UTC"), &[]),
            ("catchup_policy", "str", "DropdownInput", true, false, json!("coalesce"), &[]),
            ("share_session", "bool", "BoolInput", true, false, json!(false), &[]),
        ],
    );
    assert_eq!(node(r, "ScheduleTrigger").field("catchup_policy").unwrap().options.get(), Some(&json!(["coalesce", "skip"])));
    check(
        "InboundWebhookTrigger",
        &[
            ("event_payload", "str", "MultilineInput", true, false, Value::Null, &[]),
            ("payload_schema", "str", "MultilineInput", true, false, json!(""), &[]),
            ("share_session", "bool", "BoolInput", true, false, json!(false), &[]),
        ],
    );
    for (ty, display, icon) in [("ScheduleTrigger", "Schedule", "Clock"), ("InboundWebhookTrigger", "Inbound Webhook", "Webhook")] {
        let t = r.template(ty).unwrap();
        assert_eq!((t.display_name.as_str(), t.icon.as_str()), (display, icon), "{ty}");
    }
}
