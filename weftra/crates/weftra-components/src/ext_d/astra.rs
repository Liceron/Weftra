//! Astra DB Data API components: `AstraDBDataAPI` (find, insert, update, delete, count) and the legacy `AstraDBTool`
//! (a `find` exposed as an agent tool). Commands are POSTed to `{api_endpoint}/api/json/v1/{keyspace}/{collection}` with
//! the `Token` header.
//!
//! Confirmed against the DataStax documentation: `find`
//! <https://docs.datastax.com/en/astra-db-serverless/api-reference/document-methods/find-many.html>, `insertMany`, `updateOne`,
//! `deleteMany` (same site, `insert-many.html`, `update-one.html`, `delete-many.html`). Not confirmed (pages not found or
//! not showing the body): `insertOne`, `findOne`, `deleteOne`, `updateMany`, `countDocuments`, `estimatedDocumentCount`.
//!
//! The database is addressed by its API endpoint (`api_endpoint`, or a `database_name` that is an `https://` endpoint
//! URL): resolving a database name through the DevOps API is not implemented. `AstraDBCQLToolComponent` (REST v2 for CQL
//! tables) is not implemented: that API could not be verified in the vendor documentation.

use std::time::Duration;

use futures::future::BoxFuture;
use weftra_core::wire::FrontendNode;
use weftra_core::RefreshContext;
use chrono::{NaiveDate, NaiveDateTime, TimeZone, Utc};
use nexura_core::http::Method;
use weftra_core::value::Data;
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use super::kit::*;
use super::search::rows_of;
use crate::options::BuiltinOptions;
use crate::util::*;

fn base_inputs(t: ComponentTemplate) -> ComponentTemplate {
    t.input(secret_var("token", "Astra DB Application Token", "ASTRA_DB_APPLICATION_TOKEN").required().real_time_refresh().with_input_types(&[]).info("Authentication token for accessing Astra DB."))
        .input(dropdown("environment", "Environment", &["prod", "test", "dev"], "prod").advanced().real_time_refresh().info("The environment for the Astra DB API Endpoint."))
        .input(InputSpec::dropdown("database_name", "Database", &[]).required().real_time_refresh().attr("refresh_button", json!(true)).info("The Database name for the Astra DB instance."))
        .input(InputSpec::dropdown("api_endpoint", "Astra DB API Endpoint", &[]).advanced().info("The API Endpoint for the Astra DB instance. Supersedes database select."))
        .input(InputSpec::dropdown("keyspace", "Keyspace", &[]).advanced().real_time_refresh().info("Optional keyspace within Astra DB to use for the collection."))
        .input(InputSpec::dropdown("collection_name", "Collection", &[]).required().real_time_refresh().attr("refresh_button", json!(true)).info("The name of the collection within Astra DB where the vectors will be stored."))
        .input(InputSpec::bool("autodetect_collection", "Autodetect Collection").value(json!(true)).advanced().info("Boolean flag to determine whether to autodetect the collection."))
}

/// `(endpoint, keyspace, collection, token)` from the shared inputs.
fn target(o: &BuiltinOptions, c: &ComponentContext) -> Result<(String, String, String, String), ComponentError> {
    let token = need_secret(c, "token", "Astra DB Application Token")?;
    let endpoint = opt(c, "api_endpoint")?.or_else(|| opt(c, "database_name").ok().flatten().filter(|d| d.starts_with("https://"))).ok_or_else(|| ComponentError::build("Set the Astra DB API Endpoint (looking a database up by name is not supported)."))?;
    let u = check_user_url(o, &endpoint, "https").map_err(|e| ComponentError::build(format!("Invalid Astra DB API endpoint: {e}")))?;
    let keyspace = opt(c, "keyspace")?.unwrap_or_else(|| "default_keyspace".into());
    let collection = need(c, "collection_name", "Collection")?;
    for (v, l) in [(&keyspace, "keyspace"), (&collection, "collection")] {
        if !v.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
            return Err(ComponentError::build(format!("The {l} name may only contain letters, digits and underscores")));
        }
    }
    Ok((u.as_str().trim_end_matches('/').to_owned(), keyspace, collection, token))
}

/// Run one Data API command and return its response; `errors` become a failure.
async fn command(o: &BuiltinOptions, c: &ComponentContext, t: &(String, String, String, String), name: &str, body: Value) -> Result<Value, ComponentError> {
    let (endpoint, keyspace, collection, token) = t;
    let req = json_req(Method::Post, format!("{endpoint}/api/json/v1/{keyspace}/{collection}"), &json!({ name: body })).header("Token", token.clone()).timeout(Some(Duration::from_secs(60)));
    let v = json_call(o, c, req, "Astra DB", &[token]).await.map_err(|e| ComponentError::build(format!("Astra DB Data API '{name}' failed: {e}")))?;
    if let Some(errs) = v.get("errors").and_then(Value::as_array).filter(|e| !e.is_empty()) {
        let msg = errs.iter().map(|e| field(e, "message")).collect::<Vec<_>>().join("; ");
        return Err(ComponentError::build(format!("Astra DB Data API '{name}' failed: {}", scrub(&msg, &[token]))));
    }
    Ok(v)
}

// ---------------------------------------------------------------------------------------------
// AstraDBDataAPI
// ---------------------------------------------------------------------------------------------

const OPS: &[&str] = &["Find", "Find One", "Insert One", "Insert Many", "Update One", "Update Many", "Delete One", "Delete Many", "Count Documents", "Estimated Count"];

fn data_api_template() -> ComponentTemplate {
    base_inputs(tpl("AstraDBDataAPI", "Astra DB Data API", "datastax", "AstraDB", "Run Data API operations (find, filter, insert, update, delete, count) against an Astra DB collection using astrapy directly."))
        .input(dropdown("operation", "Operation", OPS, "Find").tool_mode().real_time_refresh().info("Data API operation to run against the selected collection."))
        .input(nested_dict("filter_query", "Filter").tool_mode().info("MongoDB-style filter, e.g. {\"status\": \"active\", \"age\": {\"$gte\": 18}}."))
        .input(nested_dict("projection", "Projection").advanced().info("Fields to include (1/true) or exclude (0/false)."))
        .input(nested_dict("sort", "Sort").advanced().info("Sort specification -- 1 ascending, -1 descending. Use $vectorize for server-side semantic search."))
        .input(InputSpec::int("limit", "Limit").value(json!(100)).tool_mode().info("Maximum number of documents to return."))
        .input(InputSpec::int("skip", "Skip").value(json!(0)).advanced().info("Number of documents to skip."))
        .input(InputSpec::bool("include_similarity", "Include Similarity").value(json!(false)).advanced().info("Include the $similarity score on each returned document (vector search only)."))
        .input(nested_dict("document", "Document").hidden().tool_mode().info("Single document to insert, e.g. {\"name\": \"Ada\", \"age\": 36}."))
        .input(nested_dict("documents", "Documents").hidden().tool_mode().info("List of documents to insert. Provide a JSON list, e.g. [{...}, {...}]."))
        .input(InputSpec::bool("ordered", "Ordered Insert").value(json!(false)).hidden().advanced().info("If enabled, inserts stop at the first error; otherwise errors are collected."))
        .input(nested_dict("update", "Update").hidden().tool_mode().info("Update operator document, e.g. {\"$set\": {\"status\": \"archived\"}}."))
        .input(InputSpec::bool("upsert", "Upsert").value(json!(false)).hidden().advanced().info("Insert a new document if no match is found."))
        .input(InputSpec::int("upper_bound", "Count Upper Bound").value(json!(1000)).hidden().advanced().info("Maximum count to scan to for Count Documents."))
        .output(OutputDef::new("data", "Data", DATA).method("run_operation"))
        .output(OutputDef::new("dataframe", "Table", FRAME).method("as_dataframe"))
        .output(OutputDef::new("raw", "Raw Result", DATA).method("raw_result"))
}

fn mapping(c: &ComponentContext, name: &str, allow_empty: bool) -> Result<Map<String, Value>, ComponentError> {
    match json_input(c, name)? {
        None if allow_empty => Ok(Map::new()),
        None => Err(ComponentError::build(format!("Field '{name}' is required for this operation."))),
        Some(Value::Object(m)) if m.is_empty() && !allow_empty => Err(ComponentError::build(format!("Field '{name}' is required for this operation."))),
        Some(Value::Object(m)) => Ok(m),
        Some(_) => Err(ComponentError::build(format!("Field '{name}' must be a JSON object."))),
    }
}

fn find_body(c: &ComponentContext, one: bool) -> Result<Value, ComponentError> {
    let mut b = Map::new();
    let f = mapping(c, "filter_query", true)?;
    if !f.is_empty() {
        b.insert("filter".into(), Value::Object(f));
    }
    let p = mapping(c, "projection", true)?;
    if !p.is_empty() {
        b.insert("projection".into(), Value::Object(p));
    }
    let s = mapping(c, "sort", true)?;
    if !s.is_empty() {
        b.insert("sort".into(), Value::Object(s));
    }
    let mut options = Map::new();
    if bool_or(c, "include_similarity", false)? {
        options.insert("includeSimilarity".into(), json!(true));
    }
    if !one {
        if let Some(l) = int_opt(c, "limit")?.filter(|l| *l > 0) {
            options.insert("limit".into(), json!(l));
        }
        if let Some(sk) = int_opt(c, "skip")?.filter(|s| *s > 0) {
            options.insert("skip".into(), json!(sk));
        }
    }
    if !options.is_empty() {
        b.insert("options".into(), Value::Object(options));
    }
    Ok(Value::Object(b))
}

async fn find_all(o: &BuiltinOptions, c: &ComponentContext, t: &(String, String, String, String), mut body: Value, limit: Option<usize>) -> Result<Vec<Value>, ComponentError> {
    let mut docs: Vec<Value> = Vec::new();
    loop {
        let v = command(o, c, t, "find", body.clone()).await?;
        docs.extend(v.pointer("/data/documents").and_then(Value::as_array).cloned().unwrap_or_default());
        let next = v.pointer("/data/nextPageState").and_then(Value::as_str).map(str::to_owned);
        match next {
            Some(n) if limit.is_none_or(|l| docs.len() < l) && docs.len() < 10_000 => {
                body["options"]["pageState"] = json!(n);
            }
            _ => break,
        }
    }
    if let Some(l) = limit {
        docs.truncate(l);
    }
    Ok(docs)
}

/// `(rows, raw)` of one operation.
async fn dispatch(o: &BuiltinOptions, c: &ComponentContext) -> Result<(Vec<Value>, Value), ComponentError> {
    let t = target(o, c)?;
    let op = text_or(c, "operation", "Find")?;
    let status = |v: &Value| v.get("status").cloned().unwrap_or(json!({}));
    Ok(match op.as_str() {
        "Find" => {
            let limit = int_opt(c, "limit")?.filter(|l| *l > 0).map(|l| l as usize);
            let docs = find_all(o, c, &t, find_body(c, false)?, limit).await?;
            let raw = json!({"count": docs.len(), "documents": docs});
            (docs, raw)
        }
        "Find One" => {
            let v = command(o, c, &t, "findOne", find_body(c, true)?).await?;
            let doc = v.pointer("/data/document").cloned().filter(|d| !d.is_null());
            (doc.iter().cloned().collect(), json!({"document": doc}))
        }
        "Insert One" => {
            let d = mapping(c, "document", false)?;
            let v = command(o, c, &t, "insertOne", json!({"document": d})).await?;
            let id = status(&v).pointer("/insertedIds/0").map(jstr).unwrap_or_default();
            let p = json!({"inserted_id": id});
            (vec![p.clone()], p)
        }
        "Insert Many" => {
            let docs = match json_input(c, "documents")? {
                Some(Value::Array(a)) => a,
                Some(Value::Object(m)) if !m.is_empty() => vec![Value::Object(m)],
                _ => vec![],
            };
            if docs.is_empty() {
                return Err(ComponentError::build("Astra DB Data API 'Insert Many' failed: Insert Many requires a non-empty list of documents."));
            }
            let v = command(o, c, &t, "insertMany", json!({"documents": docs, "options": {"ordered": bool_or(c, "ordered", false)?}})).await?;
            let ids: Vec<String> = status(&v).get("insertedIds").and_then(Value::as_array).map(|a| a.iter().map(jstr).collect()).unwrap_or_default();
            let p = json!({"inserted_count": ids.len(), "inserted_ids": ids});
            (vec![p.clone()], p)
        }
        "Update One" | "Update Many" => {
            let (f, u) = (mapping(c, "filter_query", false)?, mapping(c, "update", false)?);
            let cmd = if op == "Update One" { "updateOne" } else { "updateMany" };
            let v = command(o, c, &t, cmd, json!({"filter": f, "update": u, "options": {"upsert": bool_or(c, "upsert", false)?}})).await?;
            let s = status(&v);
            let p = json!({"matched_count": s.get("matchedCount").cloned().unwrap_or(Value::Null), "modified_count": s.get("modifiedCount").cloned().unwrap_or(Value::Null), "upserted_id": s.get("upsertedId").map(jstr).map(Value::from).unwrap_or(Value::Null)});
            (vec![p.clone()], p)
        }
        "Delete One" => {
            let f = mapping(c, "filter_query", false)?;
            let v = command(o, c, &t, "deleteOne", json!({"filter": f})).await?;
            let p = json!({"deleted_count": status(&v).get("deletedCount").cloned().unwrap_or(json!(0))});
            (vec![p.clone()], p)
        }
        "Delete Many" => {
            let f = mapping(c, "filter_query", false)?;
            let (mut total, mut rounds) = (0i64, 0);
            loop {
                let v = command(o, c, &t, "deleteMany", json!({"filter": f})).await?;
                let s = status(&v);
                total += s.get("deletedCount").and_then(Value::as_i64).filter(|n| *n >= 0).unwrap_or(0);
                rounds += 1;
                if s.get("moreData").and_then(Value::as_bool) != Some(true) || rounds >= 1000 {
                    break;
                }
            }
            let p = json!({"deleted_count": total});
            (vec![p.clone()], p)
        }
        "Count Documents" => {
            let f = mapping(c, "filter_query", true)?;
            let v = command(o, c, &t, "countDocuments", json!({"filter": f})).await?;
            let p = json!({"count": status(&v).get("count").cloned().unwrap_or(Value::Null)});
            (vec![p.clone()], p)
        }
        "Estimated Count" => {
            let v = command(o, c, &t, "estimatedDocumentCount", json!({})).await?;
            let p = json!({"count": status(&v).get("count").cloned().unwrap_or(Value::Null)});
            (vec![p.clone()], p)
        }
        other => return Err(ComponentError::build(format!("Unsupported operation '{other}'."))),
    })
}

handler!(data_api_run, |o, c, out| {
    let (rows, raw) = dispatch(o, c).await?;
    Ok(match out {
        "raw" => data_val(if raw.is_object() { raw } else { json!({"result": raw}) }),
        "dataframe" => rows_of(rows.into_iter().filter_map(|r| r.as_object().cloned().map(Data::from_map)).collect()),
        _ => data_list(rows.into_iter().filter_map(|r| r.as_object().cloned().map(Data::from_map)).collect()),
    })
});

// ---------------------------------------------------------------------------------------------
// AstraDBTool (legacy)
// ---------------------------------------------------------------------------------------------

fn tool_template() -> ComponentTemplate {
    let params_schema = json!([
        {"name": "name", "display_name": "Name", "type": "str", "description": "Specify the name of the output field/parameter for the model.", "default": "field", "edit_mode": "inline"},
        {"name": "attribute_name", "display_name": "Attribute Name", "type": "str", "description": "Specify the attribute name to be filtered on the collection. Leave empty if the attribute name is the same as the name of the field.", "default": "", "edit_mode": "inline"},
        {"name": "description", "display_name": "Description", "type": "str", "description": "Describe the purpose of the output field.", "default": "description of field", "edit_mode": "popover"},
        {"name": "metadata", "display_name": "Is Metadata", "type": "boolean", "edit_mode": "inline", "description": "Indicate if the field is included in the metadata field.", "options": ["True", "False"], "default": "False"},
        {"name": "mandatory", "display_name": "Is Mandatory", "type": "boolean", "edit_mode": "inline", "description": "Indicate if the field is mandatory.", "options": ["True", "False"], "default": "False"},
        {"name": "is_timestamp", "display_name": "Is Timestamp", "type": "boolean", "edit_mode": "inline", "description": "Indicate if the field is a timestamp.", "options": ["True", "False"], "default": "False"},
        {"name": "operator", "display_name": "Operator", "type": "str", "description": "Set the operator for the field.", "options": ["$gt", "$gte", "$lt", "$lte", "$eq", "$ne", "$in", "$nin", "$exists", "$all", "$size"], "default": "$eq", "edit_mode": "inline"}
    ]);
    let mut params = InputSpec::new("tools_params_v2", "Tools Parameters", weftra_core::InputKind::Table { schema: params_schema.as_array().cloned().unwrap_or_default() });
    params.list = true;
    params.info = "Define the structure for the tool parameters. Describe the parameters you want to include in the search.".into();
    params.value = Some(json!([]));
    legacy_tool_outputs(
        base_inputs(tpl("AstraDBTool", "Astra DB Tool", "datastax", "AstraDB", "Tool to run hybrid vector and metadata search on DataStax Astra DB Collection").legacy())
            .input(InputSpec::str("tool_name", "Tool Name").required().info("The name of the tool to be passed to the LLM."))
            .input(InputSpec::str("tool_description", "Tool Description").required().info("Describe the tool to LLM. Add any information that can help the LLM to use the tool."))
            .input(InputSpec::str("projection_attributes", "Projection Attributes").value(json!("*")).required().advanced().info("Attributes to be returned by the tool separated by comma."))
            .input(params)
            .input(InputSpec::dict("tool_params", "Tool params").list().advanced().info("DEPRECATED: Attributes to filter and description to the model. Add ! for mandatory (e.g: !customerId)"))
            .input(InputSpec::dict("static_filters", "Static filters").list().advanced().info("Attributes to filter and corresponding value"))
            .input(InputSpec::int("number_of_results", "Number of Results").value(json!(5)).advanced().info("Number of results to return."))
            .input(InputSpec::bool("use_search_query", "Semantic Search").value(json!(false)).info("When this parameter is activated, the search query parameter will be used to search the collection."))
            .input(InputSpec::bool("use_vectorize", "Use Astra DB Vectorize").value(json!(false)).info("When this parameter is activated, Astra DB Vectorize method will be used to generate the embeddings."))
            .input(InputSpec::str("semantic_search_instruction", "Semantic Search Instruction").value(json!("Search query to find relevant documents.")).required().advanced().info("The instruction to use for the semantic search.")),
    )
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// A timestamp as a Data API `$date` (epoch milliseconds, UTC).
fn parse_timestamp(s: &str) -> Result<Value, ComponentError> {
    let s = s.trim();
    if let Ok(d) = chrono::DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%z") {
        return Ok(json!({"$date": d.timestamp_millis()}));
    }
    for f in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(d) = NaiveDateTime::parse_from_str(s, f) {
            return Ok(json!({"$date": Utc.from_utc_datetime(&d).timestamp_millis()}));
        }
    }
    for f in ["%Y-%m-%d", "%d/%m/%Y", "%Y/%m/%d"] {
        if let Ok(d) = NaiveDate::parse_from_str(s, f) {
            return Ok(json!({"$date": Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0).unwrap_or_default()).timestamp_millis()}));
        }
    }
    Err(ComponentError::build(format!("Error parsing timestamp: Could not parse date: {s} - Use the prompt to specify the date in the correct format")))
}

fn param_rows(c: &ComponentContext) -> Vec<Value> {
    match c.input("tools_params_v2").map(FlowValue::to_json_value) {
        Some(Value::Array(a)) => a,
        Some(Value::String(s)) => serde_json::from_str(&s).unwrap_or_default(),
        _ => vec![],
    }
}

fn build_filter(c: &ComponentContext, args: &Map<String, Value>) -> Result<Value, ComponentError> {
    let mut filters = Map::new();
    for (k, v) in pairs_input(c, "static_filters") {
        filters.insert(k, v);
    }
    let rows = param_rows(c);
    for (key, value) in args {
        if key == "search_query" || value.is_null() {
            continue;
        }
        let Some(s) = rows.iter().find(|r| field(r, "name") == *key) else { continue };
        let attr = field(s, "attribute_name");
        let name = if attr.is_empty() { key.clone() } else { attr };
        let fkey = if s.get("metadata").is_some_and(truthy) { format!("metadata.{name}") } else { name };
        let op = field(s, "operator");
        let entry = filters.entry(fkey).or_insert_with(|| json!({}));
        let Some(map) = entry.as_object_mut() else { continue };
        let val = if op == "$exists" {
            json!(true)
        } else if matches!(op.as_str(), "$in" | "$nin" | "$all") {
            match value {
                Value::String(x) => json!(x.split(',').collect::<Vec<_>>()),
                other => other.clone(),
            }
        } else if s.get("is_timestamp").is_some_and(truthy) {
            parse_timestamp(&jstr(value))?
        } else {
            value.clone()
        };
        map.insert(op, val);
    }
    Ok(Value::Object(filters))
}

handler!(tool_run, |o, c, out| {
    if out == "api_build_tool" {
        let rows = param_rows(c);
        let mut props = Map::new();
        let mut required = Vec::new();
        for r in &rows {
            let name = field(r, "name");
            props.insert(name.clone(), json!({"type": "string", "description": field(r, "description")}));
            if r.get("mandatory").is_some_and(truthy) {
                required.push(json!(name));
            }
        }
        if bool_or(c, "use_search_query", false)? {
            props.insert("search_query".into(), json!({"type": "string", "description": text_or(c, "semantic_search_instruction", "Search query to find relevant documents.")?}));
            required.push(json!("search_query"));
        }
        let schema = json!({"type": "object", "properties": props, "required": required});
        return Ok(FlowValue::Tools(vec![legacy_tool(o, c, tool_run, "api_run_model", &need(c, "tool_name", "Tool Name")?, &need(c, "tool_description", "Tool Description")?, schema, &[])]));
    }
    let t = target(o, c)?;
    let mut args = Map::new();
    for r in param_rows(c) {
        let n = field(&r, "name");
        if let Some(v) = c.input(&n).filter(|v| !matches!(v, FlowValue::Null)) {
            args.insert(n, match v {
                FlowValue::Text(s) => Value::String(s.clone()),
                other => other.to_json_value(),
            });
        }
    }
    let mut body = Map::new();
    let filter = build_filter(c, &args)?;
    body.insert("filter".into(), filter);
    let mut sort = Map::new();
    if bool_or(c, "use_search_query", false)? {
        if let Some(q) = opt(c, "search_query")? {
            if bool_or(c, "use_vectorize", false)? {
                sort.insert("$vectorize".into(), json!(q));
            } else {
                return Err(ComponentError::build("Embedding model is not set. Please set the embedding model or use Astra DB Vectorize."));
            }
        }
    }
    if !sort.is_empty() {
        body.insert("sort".into(), Value::Object(sort));
    }
    let limit = int_or(c, "number_of_results", 5)?.max(1);
    body.insert("options".into(), json!({"limit": limit}));
    let proj = text_or(c, "projection_attributes", "*")?;
    if proj.split(',').collect::<Vec<_>>() != ["*"] {
        let mut p = Map::new();
        p.insert("$vector".into(), json!(false));
        for e in proj.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            match e.strip_prefix('!') {
                Some(x) => p.insert(x.to_owned(), json!(false)),
                None => p.insert(e.to_owned(), json!(true)),
            };
        }
        body.insert("projection".into(), Value::Object(p));
    }
    let name = text_or(c, "tool_name", "")?;
    let docs = find_all(o, c, &t, Value::Object(body), Some(limit as usize)).await.map_err(|e| ComponentError::build(format!("Error on Astra DB Tool {name} request: {e}")))?;
    Ok(data_list(docs.into_iter().filter_map(|d| d.as_object().cloned().map(Data::from_map)).collect()))
});

const OP_FIELDS: &[&str] = &["filter_query", "projection", "sort", "limit", "skip", "include_similarity", "document", "documents", "ordered", "update", "upsert", "upper_bound"];

/// Fields each operation uses (Langflow `OPERATION_FIELDS`).
fn fields_of(op: &str) -> &'static [&'static str] {
    match op {
        "Find" => &["filter_query", "projection", "sort", "limit", "skip", "include_similarity"],
        "Find One" => &["filter_query", "projection", "sort", "include_similarity"],
        "Insert One" => &["document"],
        "Insert Many" => &["documents", "ordered"],
        "Update One" | "Update Many" => &["filter_query", "update", "upsert"],
        "Delete One" | "Delete Many" => &["filter_query"],
        "Count Documents" => &["filter_query", "upper_bound"],
        _ => &[],
    }
}

/// Show the fields of the selected operation.
fn refresh<'a>(_o: &'a BuiltinOptions, node: &'a mut FrontendNode, field: &'a str, value: &'a Value, _r: &'a RefreshContext) -> BoxFuture<'a, Result<(), ComponentError>> {
    Box::pin(async move {
        if field == "operation" || field.is_empty() {
            let op = if field == "operation" { value.as_str().map(str::to_owned) } else { node.field("operation").and_then(|f| f.value.get()).and_then(Value::as_str).map(str::to_owned) }.unwrap_or_else(|| "Find".into());
            let active = fields_of(&op);
            for f in OP_FIELDS {
                set_show(node, &[f], active.contains(f));
            }
        }
        Ok(())
    })
}

/// Register the Astra DB Data API components.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, data_api_template(), data_api_run).with_refresh(refresh)).register(Def::new(o, tool_template(), tool_run));
}
