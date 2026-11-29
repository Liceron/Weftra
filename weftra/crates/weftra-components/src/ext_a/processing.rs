//! Processing components of slice (a): `AlterMetadata`, `CreateData`, `CreateList`,
//! `DataFrameOperations`, `DataOperations`, `DynamicCreateData`, `ExtractaKey`, `FilterDataValues`,
//! `MergeDataComponent`, `Operations`, `OutputParser`, `ParseDataFrame`, `ParseJSONData`, `UpdateData`.

use async_trait::async_trait;
use indexmap::IndexMap;
use weftra_core::value::{Data, LfMessage, Table};
use weftra_core::wire::{FrontendNode, Maybe, OutputSpec, TemplateEntry};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use super::jq;
use super::ops::{self, operation_name, operation_name_of};
use crate::util::*;

const DATA: &[&str] = &["Data", "JSON"];
const TABLE: &[&str] = &["DataFrame", "Table"];

fn sortable(name: &str, display: &str, names: &[(&str, &str)]) -> InputSpec {
    let mut s = InputSpec::new(name, display, InputKind::SortableList { options: names.iter().map(|(n, i)| json!({"name": n, "icon": i})).collect() }).real_time_refresh().attr("limit", json!(1));
    s.placeholder = "Select Operation".into();
    s.value = Some(json!([]));
    s
}

fn data_list_value(items: Vec<Data>) -> FlowValue {
    FlowValue::List(items.into_iter().map(FlowValue::Data).collect())
}

fn table_of(items: &[Data]) -> FlowValue {
    FlowValue::Table(Table::from_rows(items.iter().map(|d| d.data.clone()).collect()))
}

/// Number of edges feeding `field` (unknown outside a graph: 0).
fn edge_count(ctx: &ComponentContext, field: &str) -> usize {
    match ctx.input(field) {
        Some(FlowValue::List(l)) => l.len(),
        Some(_) => 1,
        None => 0,
    }
}

fn set_show(node: &mut FrontendNode, field: &str, show: bool) {
    if let Some(f) = node.field_mut(field) {
        f.show = Maybe::Value(show);
    }
}

// ---------------------------------------------------------------------------------------------
// AlterMetadata
// ---------------------------------------------------------------------------------------------

/// `AlterMetadata` (legacy): add / remove keys on every input object.
pub struct AlterMetadata;

impl AlterMetadata {
    fn process(ctx: &ComponentContext) -> Result<Vec<Data>, ComponentError> {
        let metadata: Map<String, Value> = match ctx.input("metadata").map(FlowValue::to_json_value) {
            Some(Value::Object(o)) => o.into_iter().filter(|(k, _)| !k.trim().is_empty()).collect(),
            Some(Value::Null) | None => Map::new(),
            Some(other) => return Err(ComponentError::build(format!("Expected a Data object or a dictionary but got {other}."))),
        };
        let mut items = Vec::new();
        if let Some(t) = opt(ctx, "text_in")? {
            items.push(Data::from_text(t));
        }
        for v in ctx.list("input_value") {
            items.push(match v {
                FlowValue::Message(m) => {
                    let mut d = Data::from_text(m.text.clone());
                    if let Value::Object(o) = m.to_json() {
                        for (k, x) in o {
                            d.data.entry(k).or_insert(x);
                        }
                    }
                    d
                }
                other => other.to_data()?,
            });
        }
        let remove: Vec<String> = ops::string_list(ctx, "remove_fields").into_iter().map(|s| s.trim().to_owned()).collect();
        for d in &mut items {
            d.data.extend(metadata.clone());
            d.data.retain(|k, _| !remove.contains(k));
        }
        Ok(items)
    }
}

#[async_trait]
impl Component for AlterMetadata {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("AlterMetadata", "Alter Metadata", "processing")
            .description("Adds/Removes Metadata Dictionary on inputs")
            .icon("merge")
            .legacy()
            .input(InputSpec::handle("input_value", "Input", &["Message", "Data", "JSON"]).list().info("Object(s) to which Metadata should be added"))
            .input(InputSpec::str("text_in", "User Text").info("Text input; value will be in 'text' attribute of Data object. Empty text entries are ignored."))
            .input(InputSpec::new("metadata", "Metadata", InputKind::NestedDict).required().with_input_types(&["Data", "JSON"]).info("Metadata to add to each object"))
            .input(InputSpec::message_text("remove_fields", "Fields to Remove").list().info("Metadata Fields to Remove"))
            .output(OutputDef::new("data", "JSON", DATA).method("process_output").info("List of Input objects each with added Metadata"))
            .output(OutputDef::new("dataframe", "Table", TABLE).method("as_dataframe").info("Data objects as a DataFrame, with metadata as columns"))
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let items = Self::process(ctx)?;
        Ok(if output == "dataframe" { table_of(&items) } else { data_list_value(items) })
    }
}

// ---------------------------------------------------------------------------------------------
// CreateData / UpdateData (dynamic `field_<n>_key` inputs)
// ---------------------------------------------------------------------------------------------

const MAX_FIELDS: i64 = 15;

fn field_input(i: i64) -> InputSpec {
    InputSpec::dict(&format!("field_{i}_key"), &format!("Field {i}")).info(&format!("Key for field {i}.")).with_input_types(&["Message", "Data", "JSON"])
}

/// Rebuild the `field_<n>_key` inputs for `number_of_fields = n` (keeping existing ones).
fn update_dynamic_fields(node: &mut FrontendNode, value: &Value, defaults: &[&str]) -> Result<(), ComponentError> {
    let n = match value {
        Value::Number(n) => n.as_i64().unwrap_or(0),
        Value::String(s) => match s.trim().parse::<i64>() {
            Ok(n) => n,
            Err(_) => return Ok(()),
        },
        _ => return Ok(()),
    };
    if n > MAX_FIELDS {
        if let Some(f) = node.field_mut("number_of_fields") {
            f.value = Maybe::Value(json!(MAX_FIELDS));
        }
        return Err(ComponentError::build(format!("Number of fields cannot exceed {MAX_FIELDS}. Please adjust the number of fields to be within the allowed limit.")));
    }
    let tmpl = node.template_mut();
    let existing: Vec<(String, TemplateEntry)> = tmpl.iter().filter(|(k, _)| !defaults.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    for (k, _) in &existing {
        tmpl.shift_remove(k);
    }
    for i in 1..=n {
        let key = format!("field_{i}_key");
        let entry = existing.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()).unwrap_or_else(|| TemplateEntry::Field(Box::new(field_input(i).to_template_field())));
        tmpl.insert(key, entry);
    }
    if let Some(f) = node.field_mut("number_of_fields") {
        f.value = Maybe::Value(json!(n));
    }
    Ok(())
}

/// Values of every dynamic dict input (`field_<n>_key`), merged in field order.
fn dynamic_values(ctx: &ComponentContext, skip: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for (name, v) in ctx.inputs() {
        if skip.contains(&name.as_str()) {
            continue;
        }
        match v {
            FlowValue::Json(Value::Object(o)) => {
                for (k, x) in o {
                    out.insert(k.clone(), x.clone());
                }
            }
            FlowValue::Data(d) if name.starts_with("field_") => {
                out.insert(name.clone(), json!(d.get_text()));
            }
            _ => {}
        }
    }
    out
}

/// `CreateData` (legacy): a `Data` from `number_of_fields` dict inputs.
pub struct CreateData;

const CREATE_DEFAULTS: &[&str] = &["code", "_type", "number_of_fields", "text_key", "text_key_validator"];

#[async_trait]
impl Component for CreateData {
    fn template(&self) -> ComponentTemplate {
        let mut n = InputSpec::new("number_of_fields", "Number of Fields", InputKind::Int { range: Some(weftra_core::component::RangeSpec { min: 1.0, max: MAX_FIELDS as f64, step: 1.0 }) }).value(json!(1)).real_time_refresh().info("Number of fields to be added to the record.");
        n.advanced = false;
        ComponentTemplate::new("CreateData", "Create Data", "processing")
            .description("Dynamically create a Data with a specified number of fields.")
            .icon("ListFilter")
            .legacy()
            .input(n)
            .input(InputSpec::message_text("text_key", "Text Key").advanced().info("Key that identifies the field to be used as the text content."))
            .input(InputSpec::bool("text_key_validator", "Text Key Validator").advanced().info("If enabled, checks if the given 'Text Key' is present in the given 'Data'."))
            .output(OutputDef::new("data", "JSON", DATA).method("build_data"))
    }
    fn update_build_config(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        if field == "number_of_fields" {
            update_dynamic_fields(node, value, CREATE_DEFAULTS)?;
        }
        Ok(())
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let data = dynamic_values(ctx, CREATE_DEFAULTS);
        let text_key = text_or(ctx, "text_key", "")?;
        if bool_or(ctx, "text_key_validator", false)? && !text_key.is_empty() && !data.contains_key(&text_key) {
            return Err(ComponentError::build(format!("Text Key: '{text_key}' not found in the Data keys: '{}'", data.keys().cloned().collect::<Vec<_>>().join(", "))));
        }
        let d = Data { text_key: if text_key.is_empty() { "text".into() } else { text_key }, data, default_value: String::new() };
        ctx.set_status(Value::Object(d.data.clone()));
        Ok(FlowValue::Data(d))
    }
}

/// `UpdateData` (legacy): update or append fields on the incoming `Data` objects.
pub struct UpdateData;

const UPDATE_DEFAULTS: &[&str] = &["code", "_type", "number_of_fields", "text_key", "old_data", "text_key_validator"];

#[async_trait]
impl Component for UpdateData {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("UpdateData", "Update Data", "processing")
            .description("Dynamically update or append data with the specified fields.")
            .icon("FolderSync")
            .legacy()
            .input(InputSpec::data("old_data", "JSON").list().required().info("The record to update."))
            .input(InputSpec::new("number_of_fields", "Number of Fields", InputKind::Int { range: Some(weftra_core::component::RangeSpec { min: 1.0, max: MAX_FIELDS as f64, step: 1.0 }) }).value(json!(0)).real_time_refresh().info("Number of fields to be added to the record."))
            .input(InputSpec::message_text("text_key", "Text Key").advanced().info("Key that identifies the field to be used as the text content."))
            .input(InputSpec::bool("text_key_validator", "Text Key Validator").advanced().info("If enabled, checks if the given 'Text Key' is present in the given 'Data'."))
            .output(OutputDef::new("data", "JSON", DATA).method("build_data"))
    }
    fn update_build_config(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        if field == "number_of_fields" {
            update_dynamic_fields(node, value, UPDATE_DEFAULTS)?;
        }
        Ok(())
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let new = dynamic_values(ctx, UPDATE_DEFAULTS);
        let text_key = text_or(ctx, "text_key", "")?;
        let validate = bool_or(ctx, "text_key_validator", false)?;
        let single = !matches!(ctx.input("old_data"), Some(FlowValue::List(l)) if l.len() != 1);
        let mut items = input_data_items(ctx, "old_data")?;
        if items.is_empty() {
            return Err(ComponentError::build("old_data is not a Data object or list of Data objects."));
        }
        for d in &mut items {
            d.data.extend(new.clone());
            if !text_key.is_empty() {
                d.text_key = text_key.clone();
            }
            if (validate || !text_key.is_empty()) && !text_key.is_empty() && !d.data.contains_key(&text_key) {
                return Err(ComponentError::build(format!("Text Key: '{text_key}' not found in the Data keys: {}", d.data.keys().cloned().collect::<Vec<_>>().join(", "))));
            }
        }
        Ok(if single && items.len() == 1 { FlowValue::Data(items.remove(0)) } else { data_list_value(items) })
    }
}

// ---------------------------------------------------------------------------------------------
// CreateList
// ---------------------------------------------------------------------------------------------

/// `CreateList` (legacy): one `Data{text}` per entered text.
pub struct CreateList;

#[async_trait]
impl Component for CreateList {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("CreateList", "Create List", "processing")
            .description("Creates a list of texts.")
            .icon("list")
            .legacy()
            .input(InputSpec::str("texts", "Texts").list().info("Enter one or more texts."))
            .output(OutputDef::new("list", "JSON List", DATA).method("create_list"))
            .output(OutputDef::new("dataframe", "Table", TABLE).method("as_dataframe"))
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let items: Vec<Data> = ctx.list("texts").iter().map(|v| v.to_text().map(Data::from_text)).collect::<Result<_, _>>()?;
        Ok(if output == "dataframe" { table_of(&items) } else { data_list_value(items) })
    }
}

// ---------------------------------------------------------------------------------------------
// DataOperations (legacy JSON Operations)
// ---------------------------------------------------------------------------------------------

const JSON_OPS: &[(&str, &str)] = &[
    ("Select Keys", "lasso-select"),
    ("Literal Eval", "braces"),
    ("Combine", "merge"),
    ("Append or Update", "circle-plus"),
    ("Remove Keys", "eraser"),
    ("Rename Keys", "pencil-line"),
    ("Path Selection", "mouse-pointer"),
    ("JQ Expression", "terminal"),
];

const JSON_OP_FIELDS: &[&str] = &["select_keys_input", "append_update_data", "remove_keys_input", "rename_keys_input", "mapped_json_display", "selected_key", "query"];

fn json_op_fields(op: &str) -> &'static [&'static str] {
    match op {
        "Select Keys" => &["select_keys_input"],
        "Append or Update" => &["append_update_data"],
        "Remove Keys" => &["remove_keys_input"],
        "Rename Keys" => &["rename_keys_input"],
        "Path Selection" => &["mapped_json_display", "selected_key"],
        "JQ Expression" => &["query"],
        _ => &[],
    }
}

fn json_field_default(field: &str) -> Value {
    match field {
        "select_keys_input" | "remove_keys_input" => json!([]),
        "append_update_data" => json!({"key": "value"}),
        "rename_keys_input" => json!({"old_key": "new_key"}),
        "selected_key" => Value::Null,
        _ => json!(""),
    }
}

fn json_op_inputs(query_info: &str) -> Vec<InputSpec> {
    vec![
        InputSpec::message_text("select_keys_input", "Select Keys").hidden().list().value(json!([])).info("List of keys to select from the data. Only top-level keys can be selected."),
        InputSpec::dict("append_update_data", "Append or Update").hidden().list().value(json!({"key": "value"})).info("Data to append or update the existing data with. Only top-level keys are checked."),
        InputSpec::message_text("remove_keys_input", "Remove Keys").hidden().list().value(json!([])).info("List of keys to remove from the data."),
        InputSpec::dict("rename_keys_input", "Rename Keys").hidden().list().value(json!({"old_key": "new_key"})).info("List of keys to rename in the data."),
        {
            let mut m = InputSpec::multiline("mapped_json_display", "JSON to Map").hidden().real_time_refresh().attr("refresh_button", json!(true)).info("Paste or preview your JSON here to explore its structure and select a path for extraction.");
            m.placeholder = "Add a JSON example.".into();
            m
        },
        InputSpec::dropdown("selected_key", "Select Path", &[]).hidden().value(Value::Null).attr("dynamic", json!(true)),
        {
            let mut q = InputSpec::message_text("query", "JQ Expression").hidden().info(query_info);
            q.placeholder = "e.g., .properties.id".into();
            q
        },
    ]
}

fn mapped_json_paths(node: &mut FrontendNode, value: &Value) {
    let parsed = match value {
        Value::String(s) => serde_json::from_str::<Value>(s).ok(),
        other => Some(other.clone()),
    };
    match parsed {
        Some(j) => {
            let mut paths = Vec::new();
            ops::extract_all_paths(&j, "", &mut paths);
            if let Some(f) = node.field_mut("selected_key") {
                f.options = Maybe::Value(json!(paths));
                f.show = Maybe::Value(true);
            }
        }
        None => set_show(node, "selected_key", false),
    }
}

/// `DataOperations` (legacy "JSON Operations").
pub struct DataOperations;

#[async_trait]
impl Component for DataOperations {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("DataOperations", "JSON Operations", "processing")
            .description("Perform various operations on a JSON object.")
            .icon("file-json")
            .legacy()
            .keywords(&["data", "json", "operations", "Append or Update", "remove keys", "rename keys", "select keys", "literal eval", "combine", "append", "update", "remove", "rename", "data operations", "json operations", "data manipulation", "data transformation", "data filtering", "data selection", "data combination", "Parse JSON", "JSON Query", "JQ Query"])
            .input(InputSpec::data("data", "JSON").list().required().info("Data object to filter."))
            .input(sortable("operations", "Operations", JSON_OPS).info("List of operations to perform on the data."));
        for i in json_op_inputs("JSON Query to filter the data. Used by Parse JSON operation.") {
            t = t.input(i);
        }
        t.output(OutputDef::new("data_output", "JSON", DATA).method("as_data"))
    }
    fn update_build_config(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        match field {
            "operations" => {
                for f in JSON_OP_FIELDS {
                    if let Some(x) = node.field_mut(f) {
                        x.show = Maybe::Value(false);
                        x.value = Maybe::Value(json_field_default(f));
                    }
                }
                let op = operation_name_of(value);
                if JSON_OPS.iter().any(|(n, _)| *n == op) {
                    if let Some(d) = node.field_mut("data") {
                        d.list = Maybe::Value(op == "Combine");
                        d.is_list = Maybe::Absent;
                    }
                    for f in json_op_fields(&op) {
                        set_show(node, f, true);
                    }
                }
            }
            "mapped_json_display" => mapped_json_paths(node, value),
            _ => {}
        }
        Ok(())
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let op = operation_name(ctx, "operations");
        if op.is_empty() {
            return Ok(FlowValue::Data(Data::from_map(Map::new())));
        }
        let items = input_data_items(ctx, "data")?;
        Ok(FlowValue::Data(ops::json_operation(&op, ctx, &items, edge_count(ctx, "data"))?))
    }
}

// ---------------------------------------------------------------------------------------------
// DataFrameOperations (legacy)
// ---------------------------------------------------------------------------------------------

const TABLE_OPS: &[(&str, &str)] = &[
    ("Add Column", "plus"),
    ("Concatenate", "combine"),
    ("Drop Column", "minus"),
    ("Filter", "filter"),
    ("Head", "arrow-up"),
    ("Merge", "merge"),
    ("Rename Column", "pencil"),
    ("Replace Value", "replace"),
    ("Select Columns", "columns"),
    ("Sort", "arrow-up-down"),
    ("Tail", "arrow-down"),
    ("Drop Duplicates", "copy-x"),
];

const TABLE_OP_FIELDS: &[&str] = &["column_name", "filter_value", "filter_operator", "ascending", "new_column_name", "new_column_value", "columns_to_select", "num_rows", "replace_value", "replacement_value", "left_dataframe", "right_dataframe", "merge_on_column", "merge_how"];

fn table_op_fields(op: &str) -> &'static [&'static str] {
    match op {
        "Add Column" => &["new_column_name", "new_column_value"],
        "Drop Column" | "Drop Duplicates" => &["column_name"],
        "Filter" => &["column_name", "filter_value", "filter_operator"],
        "Head" | "Tail" => &["num_rows"],
        "Merge" => &["left_dataframe", "right_dataframe", "merge_on_column", "merge_how"],
        "Rename Column" => &["column_name", "new_column_name"],
        "Replace Value" => &["column_name", "replace_value", "replacement_value"],
        "Select Columns" => &["columns_to_select"],
        "Sort" => &["column_name", "ascending"],
        _ => &[],
    }
}

fn dynamic(i: InputSpec) -> InputSpec {
    i.hidden().attr("dynamic", json!(true))
}

fn table_op_inputs(table: &str, merge_info: (&str, &str, &str)) -> Vec<InputSpec> {
    vec![
        dynamic(InputSpec::str("column_name", "Column Name").info("The column name to use for the operation.")),
        dynamic(InputSpec::message_text("filter_value", "Filter Value").info("The value to filter rows by.")),
        dynamic(InputSpec::dropdown("filter_operator", "Filter Operator", &["equals", "not equals", "contains", "not contains", "starts with", "ends with", "greater than", "less than"]).value(json!("equals")).info("The operator to apply for filtering rows.")),
        dynamic(InputSpec::bool("ascending", "Sort Ascending").value(json!(true)).info("Whether to sort in ascending order.")),
        dynamic(InputSpec::str("new_column_name", "New Column Name").info("The new column name when renaming or adding a column.")),
        dynamic(InputSpec::message_text("new_column_value", "New Column Value").info("The value to populate the new column with.")),
        dynamic(InputSpec::str("columns_to_select", "Columns to Select").list()),
        dynamic(InputSpec::int("num_rows", "Number of Rows").value(json!(5)).info("Number of rows to return (for head/tail).")),
        dynamic(InputSpec::message_text("replace_value", "Value to Replace").info("The value to replace in the column.")),
        dynamic(InputSpec::message_text("replacement_value", "Replacement Value").info("The value to replace with.")),
        dynamic(InputSpec::new("left_dataframe", &format!("Left {table}"), InputKind::DataFrameInput).info(merge_info.0)),
        dynamic(InputSpec::new("right_dataframe", &format!("Right {table}"), InputKind::DataFrameInput).info(merge_info.1)),
        dynamic(InputSpec::str("merge_on_column", "Merge On Column").info(merge_info.2)),
        dynamic(InputSpec::dropdown("merge_how", "Merge Type", &["inner", "outer", "left", "right"]).value(json!("inner")).info("Type of merge: inner (intersection), outer (union), left, or right.")),
    ]
}

fn tables_of(ctx: &ComponentContext, field: &str) -> Result<Vec<Table>, ComponentError> {
    match ctx.input(field) {
        Some(FlowValue::List(l)) if l.iter().all(|x| matches!(x, FlowValue::Table(_))) && !l.is_empty() => l.iter().map(FlowValue::to_table).collect(),
        Some(v) => Ok(vec![v.to_table()?]),
        None => Ok(vec![]),
    }
}

/// `DataFrameOperations` (legacy).
pub struct DataFrameOperations;

#[async_trait]
impl Component for DataFrameOperations {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("DataFrameOperations", "Table Operations", "processing")
            .description("Perform various operations on a DataFrame.")
            .icon("table")
            .legacy()
            .input(InputSpec::new("df", "Table", InputKind::DataFrameInput).list().required().info("The input DataFrame to operate on. Connect multiple DataFrames for merge or concatenate operations."))
            .input(sortable("operation", "Operation", TABLE_OPS).info("Select the DataFrame operation to perform."));
        for i in table_op_inputs(
            "Table",
            (
                "The left (primary) DataFrame for merge operations. In a left merge, all rows from this table are preserved.",
                "The right (secondary) DataFrame for merge operations. In a right merge, all rows from this table are preserved.",
                "The column name to merge DataFrames on. Must exist in both DataFrames.",
            ),
        ) {
            t = t.input(i);
        }
        t.output(OutputDef::new("output", "Table", TABLE).method("perform_operation").info("The resulting DataFrame after the operation."))
    }
    fn update_build_config(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        for f in TABLE_OP_FIELDS {
            set_show(node, f, false);
        }
        if field == "operation" {
            for f in table_op_fields(&operation_name_of(value)) {
                set_show(node, f, true);
            }
        }
        Ok(())
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let op = operation_name(ctx, "operation");
        Ok(FlowValue::Table(ops::table_operation(&op, ctx, &tables_of(ctx, "df")?)?))
    }
}

// ---------------------------------------------------------------------------------------------
// Operations (unified)
// ---------------------------------------------------------------------------------------------

const TEXT_OPS: &[(&str, &str)] = &[
    ("Word Count", "hash"),
    ("Case Conversion", "type"),
    ("Text Replace", "replace"),
    ("Text Extract", "search"),
    ("Text Head", "chevron-left"),
    ("Text Tail", "chevron-right"),
    ("Text Strip", "minus"),
    ("Text Join", "link"),
    ("Text Clean", "sparkles"),
    ("Text to DataFrame", "table"),
];

const TEXT_OP_FIELDS: &[&str] = &["table_separator", "has_header", "count_words", "count_characters", "count_lines", "case_type", "use_regex", "search_pattern", "replacement_text", "extract_pattern", "max_matches", "head_characters", "tail_characters", "strip_mode", "strip_characters", "text_input_2", "remove_extra_spaces", "remove_special_chars", "remove_empty_lines"];

fn text_op_fields(op: &str) -> &'static [&'static str] {
    match op {
        "Word Count" => &["count_words", "count_characters", "count_lines"],
        "Case Conversion" => &["case_type"],
        "Text Replace" => &["search_pattern", "replacement_text", "use_regex"],
        "Text Extract" => &["extract_pattern", "max_matches"],
        "Text Head" => &["head_characters"],
        "Text Tail" => &["tail_characters"],
        "Text Strip" => &["strip_mode", "strip_characters"],
        "Text Join" => &["text_input_2"],
        "Text Clean" => &["remove_extra_spaces", "remove_special_chars", "remove_empty_lines"],
        "Text to DataFrame" => &["table_separator", "has_header"],
        _ => &[],
    }
}

fn ops_for(input_type: &str) -> &'static [(&'static str, &'static str)] {
    match input_type {
        "JSON" => JSON_OPS,
        "Table" => TABLE_OPS,
        _ => TEXT_OPS,
    }
}

fn op_options(input_type: &str) -> Value {
    json!(ops_for(input_type).iter().map(|(n, i)| json!({"name": n, "icon": i})).collect::<Vec<_>>())
}

fn is_json_op(op: &str) -> bool {
    JSON_OPS.iter().any(|(n, _)| *n == op)
}
fn is_table_op(op: &str) -> bool {
    TABLE_OPS.iter().any(|(n, _)| *n == op)
}

fn default_output(input_type: &str) -> OutputDef {
    match input_type {
        "JSON" => OutputDef::new("data_output", "JSON", DATA).method("as_data"),
        "Table" => OutputDef::new("dataframe_output", "Table", TABLE).method("as_dataframe"),
        _ => OutputDef::new("message_output", "Message", &["Message"]).method("as_message"),
    }
}

fn outputs_for(input_type: &str, op: &str) -> Vec<OutputDef> {
    if op.is_empty() {
        return vec![default_output(input_type)];
    }
    if is_json_op(op) || op == "Word Count" {
        vec![OutputDef::new("data_output", "JSON", DATA).method("as_data")]
    } else if is_table_op(op) || op == "Text to DataFrame" {
        vec![OutputDef::new("dataframe_output", "Table", TABLE).method("as_dataframe")]
    } else if op == "Text Join" {
        vec![OutputDef::new("text_output", "Text", &["Message"]).method("as_text"), OutputDef::new("message_output", "Message", &["Message"]).method("as_message")]
    } else {
        vec![OutputDef::new("message_output", "Message", &["Message"]).method("as_message")]
    }
}

fn op_fields(op: &str) -> Vec<&'static str> {
    let mut v: Vec<&'static str> = json_op_fields(op).to_vec();
    v.extend(table_op_fields(op));
    v.extend(text_op_fields(op));
    v
}

fn show_main_input(node: &mut FrontendNode, input_type: &str, op: &str) {
    for inp in ["text_input", "data", "df"] {
        if let Some(f) = node.field_mut(inp) {
            f.show = Maybe::Value(false);
            f.required = Maybe::Value(false);
        }
    }
    let main = match input_type {
        "JSON" => "data",
        "Table" => "df",
        _ => "text_input",
    };
    if let Some(f) = node.field_mut(main) {
        f.show = Maybe::Value(true);
        f.required = Maybe::Value(true);
        if main == "data" {
            f.list = Maybe::Value(op == "Combine");
            f.is_list = Maybe::Absent;
        }
    }
}

/// `Operations` ("Data Operations"): Text, JSON and Table operations from one component with dynamic
/// outputs (`message_output` / `data_output` / `dataframe_output` / `text_output`).
pub struct Operations;

#[async_trait]
impl Component for Operations {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("Operations", "Data Operations", "processing")
            .description("Perform operations on Text, JSON, and Tables from a single component.")
            .icon("wand-sparkles")
            .with_dynamic_outputs()
            .keywords(&["operations", "data operations", "json", "json operations", "table", "table operations", "dataframe", "dataframe operations", "text", "text operations", "select keys", "literal eval", "combine", "append or update", "remove keys", "rename keys", "path selection", "jq expression", "parse json", "add column", "concatenate", "drop column", "filter", "head", "merge", "rename column", "replace value", "select columns", "sort", "tail", "drop duplicates", "word count", "case conversion", "text replace", "text extract", "text join", "text clean", "text to dataframe", "data manipulation", "data transformation"])
            .input(InputSpec::new("input_type", "Input Type", InputKind::Tab { options: vec!["Text".into(), "JSON".into(), "Table".into()] }).value(json!("Text")).real_time_refresh().info("Select the type of input to operate on."))
            .input(InputSpec::multiline("text_input", "Text").info("The input text to process."))
            .input(InputSpec::data("data", "JSON").list().hidden().info("The JSON / Data object to operate on."))
            .input(InputSpec::new("df", "Table", InputKind::DataFrameInput).list().hidden().info("The input Table to operate on. Connect multiple Tables for merge or concatenate operations."))
            .input(sortable("operation", "Operation", TEXT_OPS).info("Select the operation to perform. The matching fields and output appear once you choose one."));
        for i in json_op_inputs("JSON Query to filter the data. Used by Path Selection and JQ Expression operations.") {
            t = t.input(i);
        }
        for i in table_op_inputs(
            "Table",
            (
                "The left (primary) Table for merge operations. In a left merge, all rows from this table are preserved.",
                "The right (secondary) Table for merge operations. In a right merge, all rows from this table are preserved.",
                "The column name to merge Tables on. Must exist in both Tables.",
            ),
        ) {
            t = t.input(i);
        }
        let range = |n: &str, d: &str, info: &str| dynamic(InputSpec::new(n, d, InputKind::Int { range: Some(weftra_core::component::RangeSpec { min: 0.0, max: 1_000_000.0, step: 1.0 }) }).value(json!(100)).info(info));
        let text_inputs = vec![
            dynamic(InputSpec::str("table_separator", "Table Separator").value(json!("|")).info("Separator used in the table (default: '|').")),
            dynamic(InputSpec::bool("has_header", "Has Header").value(json!(true)).advanced().info("Whether the table has a header row.")),
            dynamic(InputSpec::bool("count_words", "Count Words").value(json!(true)).advanced().info("Include word count in analysis.")),
            dynamic(InputSpec::bool("count_characters", "Count Characters").value(json!(true)).advanced().info("Include character count in analysis.")),
            dynamic(InputSpec::bool("count_lines", "Count Lines").value(json!(true)).advanced().info("Include line count in analysis.")),
            dynamic(InputSpec::dropdown("case_type", "Case Type", &["uppercase", "lowercase", "title", "capitalize", "swapcase"]).value(json!("lowercase")).info("Type of case conversion to apply.")),
            dynamic(InputSpec::bool("use_regex", "Use Regex").value(json!(false)).info("Whether to treat search pattern as regex.")),
            dynamic(InputSpec::str("search_pattern", "Search Pattern").info("Text pattern to search for (supports regex).")),
            dynamic(InputSpec::str("replacement_text", "Replacement Text").info("Text to replace the search pattern with.")),
            dynamic(InputSpec::str("extract_pattern", "Extract Pattern").info("Regex pattern to extract from text.")),
            dynamic(InputSpec::int("max_matches", "Max Matches").value(json!(10)).info("Maximum number of matches to extract.")),
            range("head_characters", "Characters from Start", "Number of characters to extract from the beginning of text. Must be non-negative."),
            range("tail_characters", "Characters from End", "Number of characters to extract from the end of text. Must be non-negative."),
            dynamic(InputSpec::dropdown("strip_mode", "Strip Mode", &["both", "left", "right"]).value(json!("both")).info("Which sides to strip whitespace from.")),
            dynamic(InputSpec::str("strip_characters", "Characters to Strip").value(json!("")).info("Specific characters to remove (leave empty for whitespace).")),
            dynamic(InputSpec::multiline("text_input_2", "Second Text Input").info("Second text to join with the first text.")),
            dynamic(InputSpec::bool("remove_extra_spaces", "Remove Extra Spaces").value(json!(true)).info("Remove multiple consecutive spaces.")),
            dynamic(InputSpec::bool("remove_special_chars", "Remove Special Characters").value(json!(false)).info("Remove special characters except alphanumeric and spaces.")),
            dynamic(InputSpec::bool("remove_empty_lines", "Remove Empty Lines").value(json!(false)).info("Remove empty lines from text.")),
        ];
        for i in text_inputs {
            t = t.input(i);
        }
        t.output(OutputDef::new("message_output", "Message", &["Message"]).method("as_message"))
    }

    fn update_build_config(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        let reset = |node: &mut FrontendNode| {
            for f in JSON_OP_FIELDS.iter().chain(TABLE_OP_FIELDS).chain(TEXT_OP_FIELDS) {
                if let Some(x) = node.field_mut(f) {
                    x.show = Maybe::Value(false);
                    if JSON_OP_FIELDS.contains(f) {
                        x.value = Maybe::Value(json_field_default(f));
                    }
                }
            }
        };
        match field {
            "mapped_json_display" => mapped_json_paths(node, value),
            "input_type" => {
                let it = value.as_str().filter(|s| ["Text", "JSON", "Table"].contains(s)).unwrap_or("Text").to_owned();
                if let Some(f) = node.field_mut("operation") {
                    f.options = Maybe::Value(op_options(&it));
                    f.value = Maybe::Value(json!([]));
                }
                reset(node);
                show_main_input(node, &it, "");
            }
            "operation" => {
                let op = operation_name_of(value);
                reset(node);
                let it = node.field("input_type").and_then(|f| f.value_or_null().as_str().map(str::to_owned)).unwrap_or_else(|| "Text".into());
                show_main_input(node, &it, &op);
                for f in op_fields(&op) {
                    set_show(node, f, true);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn update_outputs(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        let it = node.field("input_type").and_then(|f| f.value_or_null().as_str().map(str::to_owned)).unwrap_or_else(|| "Text".into());
        let outs = match field {
            "input_type" => vec![default_output(value.as_str().filter(|s| ["Text", "JSON", "Table"].contains(s)).unwrap_or("Text"))],
            "operation" => outputs_for(&it, &operation_name_of(value)),
            _ => outputs_for(&it, &node.field("operation").map(|f| operation_name_of(&f.value_or_null())).unwrap_or_default()),
        };
        node.outputs = Maybe::Value(outs.iter().map(OutputDef::to_output_spec).collect::<Vec<OutputSpec>>());
        Ok(())
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let op = operation_name(ctx, "operation");
        let text = ctx.text("text_input")?;
        match output {
            "data_output" => {
                if is_json_op(&op) {
                    let items = input_data_items(ctx, "data")?;
                    return Ok(FlowValue::Data(ops::json_operation(&op, ctx, &items, edge_count(ctx, "data"))?));
                }
                if op == "Word Count" {
                    return Ok(FlowValue::Data(Data::from_map(ops::word_count(ctx, &text)?)));
                }
                Ok(FlowValue::Data(Data::from_map(Map::new())))
            }
            "dataframe_output" => {
                if is_table_op(&op) {
                    return Ok(FlowValue::Table(ops::table_operation(&op, ctx, &tables_of(ctx, "df")?)?));
                }
                if op == "Text to DataFrame" {
                    return Ok(FlowValue::Table(ops::text_to_table(ctx, &text)?));
                }
                Ok(FlowValue::Table(Table::default()))
            }
            _ => Ok(FlowValue::Message(LfMessage::new(ops::text_operation(&op, ctx, &text)?))),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// DynamicCreateData
// ---------------------------------------------------------------------------------------------

fn form_rows(v: &Value) -> Vec<Map<String, Value>> {
    match v {
        Value::Array(a) => a.iter().filter_map(|x| x.as_object().cloned()).collect(),
        Value::String(s) => serde_json::from_str::<Value>(s).map(|v| form_rows(&v)).unwrap_or_default(),
        _ => vec![],
    }
}

fn simple_value(v: &FlowValue) -> Value {
    match v {
        FlowValue::Message(m) => json!(m.text),
        FlowValue::Data(d) => Value::Object(d.data.clone()),
        FlowValue::List(l) => Value::Array(l.iter().map(simple_value).collect()),
        FlowValue::Secret(_) => json!(weftra_core::value::REDACTED),
        other => other.to_json_value(),
    }
}

/// `DynamicCreateData`: a `Data` built from a table of form fields, each a dynamic input.
pub struct DynamicCreateData;

impl DynamicCreateData {
    fn values(ctx: &ComponentContext) -> IndexMap<String, Value> {
        let rows = ctx.input("form_fields").map(|v| match v {
            FlowValue::Json(j) => form_rows(j),
            FlowValue::Text(s) => form_rows(&Value::String(s.clone())),
            other => other.to_table().map(|t| t.rows).unwrap_or_default(),
        });
        let mut out = IndexMap::new();
        for r in rows.unwrap_or_default() {
            let Some(name) = r.get("field_name").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
            let v = ctx.input(&format!("dynamic_{name}")).map(simple_value).unwrap_or_else(|| json!(""));
            out.insert(name.to_owned(), v);
        }
        out
    }
}

#[async_trait]
impl Component for DynamicCreateData {
    fn template(&self) -> ComponentTemplate {
        let mut form = InputSpec::new(
            "form_fields",
            "Input Configuration",
            InputKind::Table {
                schema: vec![
                    json!({"name": "field_name", "display_name": "Field Name", "type": "str", "description": "Name for the field (used as both internal name and display label)"}),
                    json!({"name": "field_type", "display_name": "Field Type", "type": "str", "description": "Type of input field to create", "options": ["Text", "Data", "Number", "Handle", "Boolean"], "value": "Text"}),
                ],
            },
        )
        .list()
        .value(json!([]))
        .real_time_refresh()
        .info("Define the dynamic form fields. Each row creates a new input field that can connect to other components.");
        form.advanced = false;
        ComponentTemplate::new("DynamicCreateData", "Dynamic Create Data", "processing")
            .description("Dynamically create a Data with a specified number of fields.")
            .icon("ListFilter")
            .input(form)
            .input(InputSpec::bool("include_metadata", "Include Metadata").value(json!(false)).advanced().info("Include form configuration metadata in the output."))
            .output(OutputDef::new("form_data", "JSON", DATA).method("process_form"))
            .output(OutputDef::new("message", "Message", &["Message"]).method("get_message"))
    }
    fn update_build_config(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        if field != "form_fields" {
            return Ok(());
        }
        let tmpl = node.template_mut();
        let old: Vec<String> = tmpl.keys().filter(|k| k.starts_with("dynamic_")).cloned().collect();
        for k in old {
            tmpl.shift_remove(&k);
        }
        for (i, r) in form_rows(value).iter().enumerate() {
            let name = r.get("field_name").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| format!("field_{i}"));
            let key = format!("dynamic_{name}");
            let spec = match r.get("field_type").and_then(Value::as_str).unwrap_or("Text") {
                "Data" => InputSpec::data(&key, &name).info(" (Can connect to: Data)").with_input_types(&["Data"]),
                "Number" => InputSpec::int(&key, &name).value(json!(0)).info(" (Can connect to: Text, Message)").with_input_types(&["Text", "Message"]),
                "Handle" => InputSpec::handle(&key, &name, &["Text", "Data", "Message"]).info(" (Can connect to: Text, Data, Message)"),
                "Boolean" => InputSpec::bool(&key, &name).value(json!(false)).with_input_types(&[]),
                _ => InputSpec::multiline(&key, &name).value(json!("")).info(" (Can connect to: Text, Message)").with_input_types(&["Text", "Message"]),
            };
            tmpl.insert(key, TemplateEntry::Field(Box::new(spec.to_template_field())));
        }
        Ok(())
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let values = Self::values(ctx);
        if output == "message" {
            if values.is_empty() {
                return Ok(message_value("No form data available"));
            }
            let mut lines = vec!["📋 Form Data:".to_owned(), "=".repeat(40)];
            for (k, v) in &values {
                lines.push(format!("• {k}: {}", json_to_string(v)));
            }
            lines.push("=".repeat(40));
            lines.push(format!("Total fields: {}", values.len()));
            return Ok(message_value(lines.join("\n")));
        }
        Ok(FlowValue::Data(Data::from_map(values.into_iter().collect())))
    }
}

// ---------------------------------------------------------------------------------------------
// ExtractaKey / FilterDataValues / MergeDataComponent
// ---------------------------------------------------------------------------------------------

/// `ExtractaKey` (legacy): one key out of a `Data` or each `Data` of a list.
pub struct ExtractaKey;

#[async_trait]
impl Component for ExtractaKey {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("ExtractaKey", "Extract Key", "processing")
            .description("Extract a specific key from a Data object or a list of Data objects and return the extracted value(s) as Data object(s).")
            .icon("key")
            .legacy()
            .input(InputSpec::data("data_input", "Data Input").info("The Data object or list of Data objects to extract the key from."))
            .input(InputSpec::str("key", "Key to Extract").info("The key in the Data object(s) to extract."))
            .output(OutputDef::new("extracted_data", "Extracted Data", DATA).method("extract_key"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = ctx.text("key")?;
        let one = |d: &Data| d.data.get(&key).map(|v| Data::from_map([(key.clone(), v.clone())].into_iter().collect()));
        match ctx.input("data_input") {
            Some(FlowValue::List(l)) => {
                let items: Vec<Data> = l.iter().filter_map(|x| x.to_data().ok()).filter_map(|d| one(&d)).collect();
                Ok(data_list_value(items))
            }
            Some(v) => {
                let d = v.to_data()?;
                Ok(FlowValue::Data(one(&d).unwrap_or_else(|| {
                    ctx.set_status(json!(format!("Key '{key}' not found in Data object.")));
                    Data::from_map([("error".to_owned(), json!(format!("Key '{key}' not found in Data object.")))].into_iter().collect())
                })))
            }
            None => Ok(FlowValue::Data(Data::from_map([("error".to_owned(), json!("Invalid input. Expected Data object or list of Data objects."))].into_iter().collect()))),
        }
    }
}

/// `FilterDataValues` (legacy "Filter Values").
pub struct FilterDataValues;

#[async_trait]
impl Component for FilterDataValues {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("FilterDataValues", "Filter Values", "processing")
            .description("Filter a list of data items based on a specified key, filter value, and comparison operator. Check advanced options to select match comparison.")
            .icon("filter")
            .legacy()
            .input(InputSpec::data("input_data", "Input Data").list().info("The list of data items to filter."))
            .input(InputSpec::message_text("filter_key", "Filter Key").value(json!("route")).with_input_types(&["Data", "JSON"]).info("The key to filter on (e.g., 'route')."))
            .input(InputSpec::message_text("filter_value", "Filter Value").value(json!("CMIP")).with_input_types(&["Data", "JSON"]).info("The value to filter by (e.g., 'CMIP')."))
            .input(InputSpec::dropdown("operator", "Comparison Operator", &["equals", "not equals", "contains", "starts with", "ends with"]).value(json!("equals")).advanced().info("The operator to apply for comparing the values."))
            .output(OutputDef::new("filtered_data", "Filtered Data", DATA).method("filter_data"));
        t.beta = true;
        t
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let items = input_data_items(ctx, "input_data")?;
        let key = ctx.text("filter_key")?;
        let value = ctx.text("filter_value")?;
        let op = text_or(ctx, "operator", "equals")?;
        if items.is_empty() {
            ctx.set_status(json!("Input data is empty."));
            return Ok(FlowValue::List(vec![]));
        }
        if key.is_empty() || value.is_empty() {
            ctx.set_status(json!("Filter key or value is missing."));
            return Ok(data_list_value(items));
        }
        let kept: Vec<Data> = items
            .into_iter()
            .filter(|d| {
                d.data.get(&key).is_some_and(|v| {
                    let s = json_to_string(v);
                    match op.as_str() {
                        "not equals" => s != value,
                        "contains" => s.contains(&value),
                        "starts with" => s.starts_with(&value),
                        "ends with" => s.ends_with(&value),
                        _ => s == value,
                    }
                })
            })
            .collect();
        Ok(data_list_value(kept))
    }
}

/// `MergeDataComponent` (legacy "Combine Data").
pub struct MergeDataComponent;

#[async_trait]
impl Component for MergeDataComponent {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("MergeDataComponent", "Combine Data", "processing")
            .description("Combines data using different operations")
            .icon("merge")
            .legacy()
            .input(InputSpec::data("data_inputs", "Data Inputs").list().required().info("Data to combine"))
            .input(InputSpec::dropdown("operation", "Operation Type", &["Concatenate", "Append", "Merge", "Join"]).value(json!("Concatenate")))
            .output(OutputDef::new("combined_data", "Table", TABLE).method("combine_data"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let items = input_data_items(ctx, "data_inputs")?;
        if items.len() < 2 {
            return Ok(FlowValue::Table(Table::default()));
        }
        let rows: Vec<Map<String, Value>> = match text_or(ctx, "operation", "Concatenate")?.as_str() {
            "Append" => items.iter().map(|d| d.data.clone()).collect(),
            "Merge" => {
                let mut m: Map<String, Value> = Map::new();
                for d in &items {
                    for (k, v) in &d.data {
                        match (m.get_mut(k), v) {
                            (Some(Value::Array(a)), Value::String(_)) => a.push(v.clone()),
                            (Some(prev), Value::String(_)) => *prev = json!([prev.take(), v]),
                            _ => {
                                m.insert(k.clone(), v.clone());
                            }
                        }
                    }
                }
                vec![m]
            }
            "Join" => {
                let mut m = Map::new();
                for (i, d) in items.iter().enumerate() {
                    for (k, v) in &d.data {
                        m.insert(if i == 0 { k.clone() } else { format!("{k}_doc{}", i + 1) }, v.clone());
                    }
                }
                vec![m]
            }
            _ => {
                let mut m: Map<String, Value> = Map::new();
                for d in &items {
                    for (k, v) in &d.data {
                        match (m.get(k), v) {
                            (Some(Value::String(a)), Value::String(b)) => {
                                let joined = format!("{a}\n{b}");
                                m.insert(k.clone(), json!(joined));
                            }
                            _ => {
                                m.insert(k.clone(), v.clone());
                            }
                        }
                    }
                }
                vec![m]
            }
        };
        Ok(FlowValue::Table(Table::from_rows(rows)))
    }
}

// ---------------------------------------------------------------------------------------------
// OutputParser / ParseDataFrame / ParseJSONData
// ---------------------------------------------------------------------------------------------

/// LangChain `CommaSeparatedListOutputParser` format instructions.
pub const CSV_FORMAT_INSTRUCTIONS: &str = "Your response should be a list of comma separated values, eg: `foo, bar, baz` or `foo,bar,baz`";

/// `OutputParser` (legacy): CSV format instructions; the parser output is the same instructions as a
/// Message (spec 10 [design]: no LangChain parser object).
pub struct OutputParser;

#[async_trait]
impl Component for OutputParser {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("OutputParser", "Output Parser", "processing")
            .description("Transforms the output of an LLM into a specified format.")
            .icon("type")
            .legacy()
            .input(InputSpec::dropdown("parser_type", "Parser", &["CSV"]).value(json!("CSV")))
            .output(OutputDef::new("format_instructions", "Format Instructions", &["Message"]).method("format_instructions").info("Pass to a prompt template to include formatting instructions for LLM responses."))
            .output(OutputDef::new("output_parser", "Output Parser", &["OutputParser"]).method("build_parser"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        if text_or(ctx, "parser_type", "CSV")? != "CSV" {
            return Err(ComponentError::build("Unsupported or missing parser"));
        }
        Ok(message_value(CSV_FORMAT_INSTRUCTIONS))
    }
}

/// `ParseDataFrame` (legacy): rows to text through a `{column}` template.
pub struct ParseDataFrame;

#[async_trait]
impl Component for ParseDataFrame {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("ParseDataFrame", "Parse DataFrame", "processing")
            .description("Convert a DataFrame into plain text following a specified template. Each column in the DataFrame is treated as a possible template key, e.g. {col_name}.")
            .icon("braces")
            .legacy()
            .input(InputSpec::new("df", "Table", InputKind::DataFrameInput).info("The DataFrame to convert to text rows."))
            .input(InputSpec::multiline("template", "Template").value(json!("{text}")).info("The template for formatting each row. Use placeholders matching column names in the DataFrame, for example '{col1}', '{col2}'."))
            .input(InputSpec::str("sep", "Separator").value(json!("\n")).advanced().info("String that joins all row texts when building the single Text output."))
            .output(OutputDef::new("text", "Text", &["Message"]).method("parse_data").info("All rows combined into a single text, each row formatted by the template and separated by `sep`."))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let table = ctx.input("df").map(FlowValue::to_table).transpose()?.unwrap_or_default();
        let template = opt(ctx, "template")?.unwrap_or_else(|| "{text}".into());
        let sep = ctx.text_opt("sep")?.filter(|s| !s.is_empty()).unwrap_or_else(|| "\n".into());
        let mut lines = Vec::new();
        for r in &table.rows {
            // Python str.format raises on a missing key
            let missing: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
            let line = fill_placeholders(&template, &|k| match r.get(k) {
                Some(v) => Some(json_to_string(v)),
                None => {
                    missing.borrow_mut().get_or_insert_with(|| k.to_owned());
                    None
                }
            });
            if let Some(k) = missing.into_inner() {
                return Err(ComponentError::build(format!("'{k}' is not a column of the table")));
            }
            lines.push(line);
        }
        let s = lines.join(&sep);
        ctx.set_status(json!(s));
        Ok(message_value(s))
    }
}

/// Lenient JSON parsing (`json_repair` stand-in): strict JSON, then Python literals, then trailing-comma
/// and single-quote repairs.
pub(crate) fn repair_json(s: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(s.trim()) {
        return Some(v);
    }
    if let Some(v) = ops::parse_python_literal(s.trim()) {
        return Some(v);
    }
    let cleaned = regex::Regex::new(r",\s*([}\]])").ok()?.replace_all(s.trim(), "$1").into_owned();
    serde_json::from_str(&cleaned).ok()
}

/// `ParseJSONData` (legacy "Parse JSON"): a jq query over the input JSON (spec 10 [design]: jq subset).
pub struct ParseJSONData;

#[async_trait]
impl Component for ParseJSONData {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("ParseJSONData", "Parse JSON", "processing")
            .description("Convert and extract JSON fields.")
            .icon("braces")
            .legacy()
            .input(InputSpec::handle("input_value", "Input", &["Message", "Data", "JSON"]).required().info("Data object to filter."))
            .input(InputSpec::message_text("query", "JQ Query").required().info("JQ Query to filter the data. The input is always a JSON list."))
            .output(OutputDef::new("filtered_data", "Filtered Data", DATA).method("filter_data"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let parse_one = |v: &FlowValue| -> Result<Value, ComponentError> {
            let s = match v {
                FlowValue::Message(m) => m.text.clone(),
                FlowValue::Data(d) => Value::Object(d.data.clone()).to_string(),
                FlowValue::Json(j) => return Ok(j.clone()),
                other => other.to_text()?,
            };
            repair_json(&s).ok_or_else(|| ComponentError::build("Invalid JSON: the input could not be parsed"))
        };
        let input = match ctx.input("input_value") {
            None => return Ok(FlowValue::List(vec![])),
            Some(FlowValue::List(l)) => Value::Array(l.iter().map(parse_one).collect::<Result<_, _>>()?),
            Some(v) => parse_one(v)?,
        };
        let query = ctx.text("query")?;
        let results = jq::run(&query, &input).map_err(|e| ComponentError::build(format!("Invalid jq query: {e}")))?;
        Ok(data_list_value(
            results
                .into_iter()
                .map(|v| match v {
                    Value::Object(m) => Data::from_map(m),
                    other => Data::from_text(match other {
                        Value::String(s) => s,
                        Value::Null => "None".to_owned(),
                        Value::Bool(b) => if b { "True".to_owned() } else { "False".to_owned() },
                        o => o.to_string(),
                    }),
                })
                .collect(),
        ))
    }
}
