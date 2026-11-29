//! Notion components (legacy `LCToolComponent` shape: `api_run_model` + `api_build_tool`) over the Notion REST API.
//!
//! Sources: request shapes, field names and response mapping follow the Langflow component (MIT) named by each row of spec 10
//! 1.6.4; where the vendor documentation was opened to confirm an endpoint, its URL is cited below. Anything not listed
//! as confirmed was NOT checked against the vendor's own documentation.
//!
//! The Langflow components call the REST API directly (`requests`), which is what is ported: `Authorization: Bearer`,
//! `Notion-Version: 2022-06-28`. No Notion documentation page was opened.

use nexura_core::http::{HttpRequest, Method};
use weftra_core::value::Data;
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, ComponentTemplate, FlowValue, InputSpec};
use serde_json::{json, Value};

use super::kit::*;
use super::search::dat;
use crate::options::BuiltinOptions;
use crate::util::*;

const VERSION: &str = "2022-06-28";
const API: &str = "https://api.notion.com/v1";

fn secret_input() -> InputSpec {
    InputSpec::secret("notion_secret", "Notion Secret").required().info("The Notion integration token.")
}

fn base(name: &str, display: &str, desc: &str) -> ComponentTemplate {
    tpl(name, display, "notion", "NotionDirectoryLoader", desc).description(desc)
}

fn tool(o: &BuiltinOptions, c: &ComponentContext, run: Handler, name: &str, desc: &str, props: &[(&str, &str)]) -> FlowValue {
    FlowValue::Tools(vec![legacy_tool(o, c, run, "api_run_model", name, desc, str_schema(props), &[])])
}

/// One Notion request; `Err` carries the vendor message (token scrubbed).
async fn call(o: &BuiltinOptions, c: &ComponentContext, method: Method, path: &str, body: Option<Value>) -> Result<Value, ComponentError> {
    let key = need_secret(c, "notion_secret", "Notion Secret")?;
    let url = format!("{API}{path}");
    let mut req = HttpRequest::new(method, url).bearer(&key).header("Notion-Version", VERSION).timeout(Some(std::time::Duration::from_secs(10)));
    if let Some(b) = body {
        req = req.json(&b);
    }
    json_call(o, c, req, "Notion", &[&key]).await
}

/// Id inside a URL path must be a plain Notion id (hex and dashes) so it cannot alter the request path.
fn id(c: &ComponentContext, name: &str, label: &str) -> Result<String, ComponentError> {
    let v = need(c, name, label)?;
    if v.is_empty() || !v.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-') {
        return Err(ComponentError::build(format!("{label} is not a valid Notion id")));
    }
    Ok(v)
}

fn text_err(msg: impl Into<String>) -> FlowValue {
    FlowValue::Data(Data::from_text(msg))
}

// ---- Search ----------------------------------------------------------------------------------

fn search_template() -> ComponentTemplate {
    legacy_tool_outputs(
        base("NotionSearch", "Search ", "Searches all pages and databases that have been shared with an integration.")
            .input(secret_input())
            .input(InputSpec::str("query", "Search Query").info("The text that the API compares page and database titles against."))
            .input(dropdown("filter_value", "Filter Type", &["page", "database"], "page").info("Limits the results to either only pages or only databases."))
            .input(dropdown("sort_direction", "Sort Direction", &["ascending", "descending"], "descending").info("The direction to sort the results.")),
    )
}

handler!(search_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(tool(o, c, search_run, "notion_search", "Search Notion pages and databases. Input should include the search query and optionally filter type and sort direction.", &[("query", "The search query text."), ("filter_value", "page or database"), ("sort_direction", "ascending or descending")]));
    }
    let body = json!({"query": text_or(c, "query", "")?, "filter": {"value": text_or(c, "filter_value", "page")?, "property": "object"}, "sort": {"direction": text_or(c, "sort_direction", "descending")?, "timestamp": "last_edited_time"}});
    let v = call(o, c, Method::Post, "/search", Some(body)).await?;
    let mut records = Vec::new();
    for r in v.get("results").and_then(Value::as_array).cloned().unwrap_or_default() {
        let kind = field(&r, "object");
        let title = if kind == "page" {
            field(&r, "url")
        } else {
            r.pointer("/title/0/plain_text").map(jstr).unwrap_or_else(|| "N/A".into())
        };
        let text = format!("id: {}\ntitle_or_url: {title}\ntype: {kind}\nlast_edited_time: {}\n\n", field(&r, "id"), field(&r, "last_edited_time"));
        records.push(dat(&text, json!({"id": field(&r, "id"), "type": kind, "last_edited_time": field(&r, "last_edited_time"), "title_or_url": title})));
    }
    Ok(data_list(records))
});

// ---- List pages --------------------------------------------------------------------------------

fn list_pages_template() -> ComponentTemplate {
    legacy_tool_outputs(
        base("NotionListPages", "List Pages ", "Query a Notion database with filtering and sorting. The input should be a JSON string containing the 'filter' and 'sorts' objects.")
            .input(secret_input())
            .input(InputSpec::str("database_id", "Database ID").info("The ID of the Notion database to query."))
            .input(InputSpec::multiline("query_json", "Database query (JSON)").info("A JSON string containing the filters and sorts that will be used for querying the database.")),
    )
}

handler!(list_pages_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(tool(o, c, list_pages_run, "notion_list_pages", "Query a Notion database with filtering and sorting. The input should be a JSON string containing the 'filter' and 'sorts' objects.", &[("database_id", "The ID of the Notion database to query."), ("query_json", "A JSON string containing the filters and sorts.")]));
    }
    let db = id(c, "database_id", "Database ID")?;
    let payload = match opt(c, "query_json")? {
        None => json!({}),
        Some(q) => match serde_json::from_str::<Value>(&q) {
            Ok(v) => v,
            Err(e) => return Ok(data_list(vec![Data::from_text(format!("Invalid JSON format for query: {e}"))])),
        },
    };
    let v = match call(o, c, Method::Post, &format!("/databases/{db}/query"), Some(payload)).await {
        Ok(v) => v,
        Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
        Err(e) => return Ok(data_list(vec![Data::from_text(format!("Error querying Notion database: {e}"))])),
    };
    let Some(results) = v.get("results").and_then(Value::as_array) else { return Ok(data_list(vec![Data::from_text("Unexpected response format from Notion API")])) };
    let records = results
        .iter()
        .map(|p| {
            let props = p.get("properties").cloned().unwrap_or(Value::Null);
            let text = format!("id: {}\nurl: {}\ncreated_time: {}\nlast_edited_time: {}\nproperties: {}\n\n", field(p, "id"), field(p, "url"), field(p, "created_time"), field(p, "last_edited_time"), serde_json::to_string_pretty(&props).unwrap_or_default());
            dat(&text, json!({"id": field(p, "id"), "url": field(p, "url"), "created_time": field(p, "created_time"), "last_edited_time": field(p, "last_edited_time"), "properties": props}))
        })
        .collect();
    Ok(data_list(records))
});

// ---- Create / update page --------------------------------------------------------------------

fn create_template() -> ComponentTemplate {
    legacy_tool_outputs(
        base("NotionPageCreator", "Create Page ", "A component for creating Notion pages.")
            .input(InputSpec::str("database_id", "Database ID").info("The ID of the Notion database."))
            .input(secret_input())
            .input(InputSpec::multiline("properties_json", "Properties (JSON)").info("The properties of the new page as a JSON string.")),
    )
}

fn page_result(prefix: &str, v: Value) -> FlowValue {
    let mut text = format!("{prefix}\n");
    if let Some(m) = v.get("properties").and_then(Value::as_object) {
        for (k, val) in m {
            text.push_str(&format!("{k}: {val}\n"));
        }
    }
    FlowValue::Data(dat(&text, v))
}

handler!(create_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(tool(o, c, create_run, "create_notion_page", "Create a new page in a Notion database. IMPORTANT: Use the tool to check the Database properties for more details before using this tool.", &[("database_id", "The ID of the Notion database."), ("properties_json", "The properties of the new page as a JSON string.")]));
    }
    let (Some(db), Some(props)) = (opt(c, "database_id")?, opt(c, "properties_json")?) else { return Ok(text_err("Invalid input. Please provide 'database_id' and 'properties_json'.")) };
    let properties: Value = match serde_json::from_str(&props) {
        Ok(v) => v,
        Err(e) => return Ok(text_err(format!("Invalid properties format. Please provide a valid JSON string. Error: {e}"))),
    };
    match call(o, c, Method::Post, "/pages", Some(json!({"parent": {"database_id": db}, "properties": properties}))).await {
        Ok(v) => Ok(page_result("Created page properties:", v)),
        Err(ComponentError::Cancelled) => Err(ComponentError::Cancelled),
        Err(e) => Ok(text_err(format!("Failed to create Notion page. Error: {e}"))),
    }
});

fn update_template() -> ComponentTemplate {
    legacy_tool_outputs(
        base("NotionPageUpdate", "Update Page Property ", "Update the properties of a Notion page.")
            .input(InputSpec::str("page_id", "Page ID").info("The ID of the Notion page to update."))
            .input(InputSpec::multiline("properties", "Properties").info("The properties to update on the page (as a JSON string or a dictionary)."))
            .input(secret_input()),
    )
}

handler!(update_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(tool(o, c, update_run, "update_notion_page", "Update the properties of a Notion page. IMPORTANT: Use the tool to check the Database properties for more details before using this tool.", &[("page_id", "The ID of the Notion page to update."), ("properties", "The properties to update, as a JSON string.")]));
    }
    let page = id(c, "page_id", "Page ID")?;
    let props = match json_input(c, "properties") {
        Ok(Some(v)) => v,
        Ok(None) => json!({}),
        Err(e) => return Ok(text_err(format!("Invalid JSON format for properties: {e}"))),
    };
    match call(o, c, Method::Patch, &format!("/pages/{page}"), Some(json!({"properties": props}))).await {
        Ok(v) => Ok(page_result("Updated page properties:", v)),
        Err(ComponentError::Cancelled) => Err(ComponentError::Cancelled),
        Err(e) => Ok(text_err(format!("HTTP Error occurred: {e}"))),
    }
});

// ---- Users / database properties / page content ---------------------------------------------

fn users_template() -> ComponentTemplate {
    legacy_tool_outputs(base("NotionUserList", "List Users ", "Retrieve users from Notion.").input(secret_input()))
}

handler!(users_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(tool(o, c, users_run, "notion_list_users", "Retrieve users from Notion.", &[]));
    }
    let v = call(o, c, Method::Get, "/users", None).await?;
    let users = v.get("results").and_then(Value::as_array).cloned().unwrap_or_default();
    Ok(data_list(
        users
            .iter()
            .map(|u| {
                let user = json!({"id": field(u, "id"), "type": field(u, "type"), "name": field(u, "name"), "avatar_url": field(u, "avatar_url")});
                let mut text = String::from("User:\n");
                for (k, val) in user.as_object().into_iter().flatten() {
                    let title: String = k.replace('_', " ").split(' ').map(|w| w.chars().next().map(|f| f.to_uppercase().collect::<String>() + &w[f.len_utf8()..]).unwrap_or_default()).collect::<Vec<_>>().join(" ");
                    text.push_str(&format!("{title}: {}\n", jstr(val)));
                }
                text.push_str("________________________\n");
                dat(&text, user)
            })
            .collect(),
    ))
});

fn dbprops_template() -> ComponentTemplate {
    legacy_tool_outputs(base("NotionDatabaseProperties", "List Database Properties ", "Retrieve properties of a Notion database.").input(InputSpec::str("database_id", "Database ID").info("The ID of the Notion database.")).input(secret_input()))
}

handler!(dbprops_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(tool(o, c, dbprops_run, "notion_database_properties", "Retrieve properties of a Notion database. Input should include the database ID.", &[("database_id", "The ID of the Notion database.")]));
    }
    let db = id(c, "database_id", "Database ID")?;
    match call(o, c, Method::Get, &format!("/databases/{db}"), None).await {
        Ok(v) => {
            let props = v.get("properties").cloned().unwrap_or_else(|| json!({}));
            Ok(FlowValue::Data(dat(&props.to_string(), props)))
        }
        Err(ComponentError::Cancelled) => Err(ComponentError::Cancelled),
        Err(e) => Ok(text_err(format!("Error fetching Notion database properties: {e}"))),
    }
});

fn rich(v: &Value) -> String {
    v.get("rich_text").and_then(Value::as_array).map(|a| a.iter().map(|s| field(s, "plain_text")).collect()).unwrap_or_default()
}

/// Plain text of block children (Langflow `parse_blocks`).
fn parse_blocks(blocks: &[Value]) -> String {
    let mut out = String::new();
    for b in blocks {
        let t = field(b, "type");
        let inner = b.get(&t).cloned().unwrap_or(Value::Null);
        match t.as_str() {
            "paragraph" | "heading_1" | "heading_2" | "heading_3" | "quote" | "code" => {
                out.push_str(&rich(&inner));
                out.push_str("\n\n");
            }
            "bulleted_list_item" | "numbered_list_item" | "to_do" => {
                out.push_str(&rich(&inner));
                out.push('\n');
            }
            "image" => out.push_str(&format!("[Image: {}]\n\n", inner.pointer("/external/url").map(jstr).unwrap_or_else(|| "No URL".into()))),
            "divider" => out.push_str("---\n\n"),
            _ => {}
        }
    }
    out.trim().to_owned()
}

fn content_template() -> ComponentTemplate {
    legacy_tool_outputs(base("NotionPageContent", "Page Content Viewer ", "Retrieve the content of a Notion page as plain text.").input(InputSpec::str("page_id", "Page ID").info("The ID of the Notion page to retrieve.")).input(secret_input()))
}

handler!(content_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(tool(o, c, content_run, "notion_page_content", "Retrieve the content of a Notion page as plain text.", &[("page_id", "The ID of the Notion page to retrieve.")]));
    }
    let page = id(c, "page_id", "Page ID")?;
    match call(o, c, Method::Get, &format!("/blocks/{page}/children?page_size=100"), None).await {
        Ok(v) => {
            let text = parse_blocks(v.get("results").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]));
            Ok(FlowValue::Data(dat(&text, json!({"content": text}))))
        }
        Err(ComponentError::Cancelled) => Err(ComponentError::Cancelled),
        Err(e) => Ok(text_err(format!("Error: Failed to retrieve Notion page content. {e}"))),
    }
});

// ---- Add content (markdown -> blocks) ----------------------------------------------------------

fn text_block(kind: &str, content: &str) -> Value {
    json!({"object": "block", "type": kind, kind: {"rich_text": [{"type": "text", "text": {"content": content}}]}})
}

fn cells_of(line: &str) -> Vec<String> {
    line.trim().trim_matches('|').split('|').map(|c| c.trim().to_owned()).collect()
}

fn is_separator(line: &str) -> bool {
    let cells = cells_of(line);
    !cells.is_empty() && cells.iter().all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':')))
}

/// Convert markdown to Notion blocks: headings (1-3), paragraphs, bulleted / numbered / check lists, quotes, fenced
/// code, dividers, images, bare links (bookmarks) and tables.
pub(crate) fn markdown_blocks(md: &str) -> Vec<Value> {
    let lines: Vec<&str> = md.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let t = line.trim();
        if t.is_empty() {
            i += 1;
        } else if let Some(lang) = t.strip_prefix("```") {
            let mut code = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                code.push(lines[i]);
                i += 1;
            }
            i += 1;
            let mut b = text_block("code", &code.join("\n"));
            b["code"]["language"] = json!(if lang.trim().is_empty() { "plain text" } else { lang.trim() });
            blocks.push(b);
        } else if t.contains('|') && i + 1 < lines.len() && is_separator(lines[i + 1]) {
            let header = cells_of(t);
            let mut rows = Vec::new();
            i += 2;
            while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                rows.push(cells_of(lines[i]));
                i += 1;
            }
            let width = rows.iter().map(Vec::len).chain([header.len()]).max().unwrap_or(0);
            blocks.push(json!({"object": "block", "type": "table", "table": {"table_width": width, "has_column_header": true, "has_row_header": false}}));
            for r in std::iter::once(header).chain(rows) {
                blocks.push(json!({"object": "block", "type": "table_row", "table_row": {"cells": [r.iter().map(|c| json!({"type": "text", "text": {"content": c}})).collect::<Vec<_>>()]}}));
            }
        } else if let Some(h) = ["### ", "## ", "# "].iter().find(|p| t.starts_with(*p)) {
            let level = h.trim().len();
            blocks.push(text_block(&format!("heading_{level}"), t[h.len()..].trim()));
            i += 1;
        } else if t == "---" || t == "***" || t == "___" {
            blocks.push(json!({"object": "block", "type": "divider", "divider": {}}));
            i += 1;
        } else if let Some(q) = t.strip_prefix('>') {
            blocks.push(text_block("quote", q.trim()));
            i += 1;
        } else if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).or_else(|| t.strip_prefix("+ ")) {
            let (checked, todo, text) = if let Some(r) = item.strip_prefix("[x] ").or_else(|| item.strip_prefix("[X] ")) {
                (true, true, r)
            } else if let Some(r) = item.strip_prefix("[ ] ") {
                (false, true, r)
            } else {
                (false, false, item)
            };
            if todo {
                let mut b = text_block("to_do", text.trim());
                b["to_do"]["checked"] = json!(checked);
                blocks.push(b);
            } else {
                blocks.push(text_block("bulleted_list_item", text.trim()));
            }
            i += 1;
        } else if t.split_once(". ").is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())) {
            blocks.push(text_block("numbered_list_item", t.split_once(". ").map(|x| x.1).unwrap_or("").trim()));
            i += 1;
        } else if let Some(img) = t.strip_prefix("![").and_then(|r| r.split_once("](")).and_then(|(_, u)| u.strip_suffix(')')) {
            blocks.push(json!({"object": "block", "type": "image", "image": {"type": "external", "external": {"url": img}}}));
            i += 1;
        } else {
            blocks.push(text_block("paragraph", t));
            i += 1;
        }
    }
    blocks
}

fn add_template() -> ComponentTemplate {
    legacy_tool_outputs(
        base("AddContentToPage", "Add Content to Page ", "Convert markdown text to Notion blocks and append them to a Notion page.")
            .input(InputSpec::multiline("markdown_text", "Markdown Text").info("The markdown text to convert to Notion blocks."))
            .input(InputSpec::str("block_id", "Page/Block ID").info("The ID of the page/block to add the content."))
            .input(secret_input()),
    )
}

handler!(add_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(tool(o, c, add_run, "add_content_to_notion_page", "Convert markdown text to Notion blocks and append them to a Notion page.", &[("markdown_text", "The markdown text to convert to Notion blocks."), ("block_id", "The ID of the page/block to add the content.")]));
    }
    let block = id(c, "block_id", "Page/Block ID")?;
    let blocks = markdown_blocks(&text_or(c, "markdown_text", "")?);
    match call(o, c, Method::Patch, &format!("/blocks/{block}/children"), Some(json!({"children": blocks}))).await {
        Ok(v) => Ok(FlowValue::Data(dat(&v.to_string(), v))),
        Err(ComponentError::Cancelled) => Err(ComponentError::Cancelled),
        Err(e) => Ok(text_err(format!("Error: Failed to add content to Notion page. {e}"))),
    }
});

/// Register the Notion components.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, search_template(), search_run))
        .register(Def::new(o, list_pages_template(), list_pages_run))
        .register(Def::new(o, create_template(), create_run))
        .register(Def::new(o, update_template(), update_run))
        .register(Def::new(o, users_template(), users_run))
        .register(Def::new(o, dbprops_template(), dbprops_run))
        .register(Def::new(o, content_template(), content_run))
        .register(Def::new(o, add_template(), add_run));
}
