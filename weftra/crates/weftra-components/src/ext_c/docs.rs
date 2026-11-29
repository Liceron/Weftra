//! Document conversion services: `Unstructured` (Unstructured Partition API) and `DoclingRemote` (docling-serve).
//!
//! Unstructured (<https://docs.unstructured.io/api-reference/partition/overview>, confirmed: URL
//! `https://api.unstructuredapp.io/general/v0/general`, header `unstructured-api-key`, multipart `files`; the element
//! array shape `{type, element_id, text, metadata}` is the documented partition output of the SDK Langflow uses).
//!
//! docling-serve (<https://github.com/docling-project/docling-serve/blob/main/docs/usage.md>, confirmed): `POST
//! /v1/convert/file/async` multipart `files` + option form fields -> `task_id`, `GET /v1/status/poll/{task_id}`
//! (`task_status` pending / started / success / failure), `GET /v1/result/{task_id}`; `X-Api-Key` header when the server
//! has authentication. The result is read as the synchronous answer (`document.json_content`, `document.md_content`),
//! which the usage page does not spell out for `/v1/result` (assumption).
//!
//! Output (`dataframe`): one row per element / document with `text`, `file_path` and the service metadata. Files come from
//! `path` and from `file_path` handle rows; unsupported extensions are skipped (`ignore_unsupported_extensions`) or
//! reported; failures are skipped with `silent_errors`.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use nexura_core::http::HttpRequest;
use weftra_core::value::Table;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use super::http::{multipart, read_input_file, send_json};
use crate::options::BuiltinOptions;
use crate::util::*;

const UNSTRUCTURED_URL: &str = "https://api.unstructuredapp.io/general/v0/general";

const UNSTRUCTURED_TYPES: &[&str] = &["bmp", "csv", "doc", "docx", "eml", "epub", "heic", "html", "jpeg", "png", "md", "msg", "odt", "org", "p7s", "pdf", "ppt", "pptx", "rst", "rtf", "tiff", "txt", "tsv", "xls", "xlsx", "xml"];
const DOCLING_TYPES: &[&str] = &["adoc", "asciidoc", "asc", "bmp", "csv", "dotx", "dotm", "docm", "docx", "htm", "html", "jpeg", "jpg", "json", "md", "pdf", "png", "potx", "ppsx", "pptm", "potm", "ppsm", "pptx", "tiff", "txt", "xls", "xlsx", "xhtml", "xml", "webp"];

fn base_inputs(types: &'static [&'static str]) -> Vec<InputSpec> {
    vec![
        InputSpec::file("path", "Files", types).list().tool_mode().info(&format!("Supported file extensions: {}", types.join(", "))),
        InputSpec::handle("file_path", "Server File Path", &["Data", "JSON", "Message"]).list().info("Data object with a 'file_path' property pointing to server file or a Message object with a path to the file. Supercedes 'Path' but supports same file types."),
        InputSpec::str("separator", "Separator").value(json!("\n\n")).advanced().info("Specify the separator to use between multiple outputs in Message format."),
        InputSpec::bool("silent_errors", "Silent Errors").value(json!(false)).advanced().info("If true, errors will not raise an exception."),
        InputSpec::bool("delete_server_file_after_processing", "Delete Server File After Processing").value(json!(true)).advanced().info("If true, the Server File Path will be deleted after processing."),
        InputSpec::bool("ignore_unsupported_extensions", "Ignore Unsupported Extensions").value(json!(true)).advanced().info("If true, files with unsupported extensions will not be processed."),
        InputSpec::bool("ignore_unspecified_files", "Ignore Unspecified Files").value(json!(false)).advanced().info("If true, Data with no 'file_path' property will be ignored."),
    ]
}

fn table_output() -> OutputDef {
    OutputDef::new("dataframe", "Files", &["DataFrame", "Table"]).method("load_files_dataframe")
}

fn ext_of(p: &str) -> String {
    p.rsplit('.').next().map(str::to_ascii_lowercase).unwrap_or_default()
}

/// The file references of `path` and `file_path`.
fn file_refs(ctx: &ComponentContext) -> Result<Vec<String>, ComponentError> {
    let mut out: Vec<String> = Vec::new();
    for name in ["file_path", "path"] {
        let items: Vec<FlowValue> = match ctx.input(name) {
            Some(FlowValue::List(l)) => l.clone(),
            Some(FlowValue::Null) | None => vec![],
            Some(v) => vec![v.clone()],
        };
        for v in items {
            let found = match &v {
                FlowValue::Data(d) => d.data.get("file_path").or_else(|| d.data.get("path")).and_then(Value::as_str).map(str::to_owned),
                FlowValue::Json(j) => j.get("file_path").and_then(Value::as_str).map(str::to_owned).or_else(|| j.as_str().map(str::to_owned)),
                other => other.to_text().ok().filter(|s| !s.trim().is_empty()),
            };
            match found {
                Some(p) => out.push(p.trim().to_owned()),
                None if !bool_or(ctx, "ignore_unspecified_files", false)? && name == "file_path" => return Err(ComponentError::build("A server file path row has no 'file_path' property")),
                None => {}
            }
        }
        // `file_path` supersedes `path`
        if !out.is_empty() {
            break;
        }
    }
    Ok(out)
}

/// Files to process: the references with a supported extension.
fn supported(ctx: &ComponentContext, types: &[&str]) -> Result<Vec<String>, ComponentError> {
    let mut out = Vec::new();
    for r in file_refs(ctx)? {
        if types.contains(&ext_of(&r).as_str()) {
            out.push(r);
        } else if !bool_or(ctx, "ignore_unsupported_extensions", true)? {
            return Err(ComponentError::build(format!("Unsupported file type: .{}", ext_of(&r))));
        }
    }
    Ok(out)
}

/// Which service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    /// `Unstructured`.
    Unstructured,
    /// `DoclingRemote`.
    Docling,
}

/// `Unstructured` and `DoclingRemote`.
pub struct DocService {
    opts: BuiltinOptions,
    kind: DocKind,
}

impl DocService {
    /// Create the component of `kind`.
    pub fn new(opts: BuiltinOptions, kind: DocKind) -> Self {
        Self { opts, kind }
    }

    fn check_url(&self, raw: &str) -> Result<(), ComponentError> {
        let u = url::Url::parse(raw).map_err(|e| ComponentError::build(format!("Invalid URL '{raw}': {e}")))?;
        if !matches!(u.scheme(), "http" | "https") {
            return Err(ComponentError::build("The server address must be an http(s) URL"));
        }
        if self.opts.network.block_private_hosts && u.host_str().is_some_and(crate::data::host_is_private) {
            return Err(ComponentError::build(format!("Requests to private or local host '{}' are blocked", u.host_str().unwrap_or(""))));
        }
        Ok(())
    }

    async fn unstructured(&self, ctx: &ComponentContext, files: Vec<String>) -> Result<Vec<Map<String, Value>>, ComponentError> {
        let key = secret_opt(ctx, "api_key").ok_or_else(|| ComponentError::build("Unstructured API key is required"))?;
        let args = match ctx.input("unstructured_args").map(FlowValue::to_json_value) {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        let endpoint = opt(ctx, "api_url")?.or_else(|| args.get("url").and_then(Value::as_str).map(str::to_owned)).unwrap_or_else(|| UNSTRUCTURED_URL.to_owned());
        // a custom endpoint is user supplied: apply the SSRF guard; the default vendor host is fixed
        if endpoint != UNSTRUCTURED_URL {
            self.check_url(&endpoint)?;
        }
        let silent = bool_or(ctx, "silent_errors", false)?;
        let mut rows = Vec::new();
        for f in files {
            let res: Result<(), ComponentError> = async {
                let (name, bytes) = read_input_file(&self.opts, ctx, &f).await?;
                let mut fields: Vec<(String, String)> = Vec::new();
                if let Some(c) = opt(ctx, "chunking_strategy")? {
                    fields.push(("chunking_strategy".into(), c));
                }
                for (k, v) in &args {
                    if matches!(k.as_str(), "url" | "api_key" | "client" | "partition_via_api") {
                        continue;
                    }
                    match v {
                        Value::Array(a) => a.iter().for_each(|x| fields.push((k.clone(), json_to_string(x)))),
                        other => fields.push((k.clone(), json_to_string(other))),
                    }
                }
                let fref: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                let (ct, body) = multipart(&fref, &[("files", &name, bytes)]);
                let req = HttpRequest::post(endpoint.clone()).header("unstructured-api-key", key.clone()).header("accept", "application/json").header("content-type", ct).body(body);
                let v = send_json(&self.opts, "Unstructured partition", req, &[&key]).await?;
                for el in v.as_array().ok_or_else(|| ComponentError::build("Unstructured: the answer is not an element list"))? {
                    let mut row = Map::new();
                    row.insert("text".into(), json!(el["text"].as_str().unwrap_or("")));
                    row.insert("file_path".into(), json!(f));
                    row.insert("type".into(), el["type"].clone());
                    row.insert("element_id".into(), el["element_id"].clone());
                    if let Some(m) = el["metadata"].as_object() {
                        for (k, v) in m {
                            if k != "filename" {
                                row.entry(k.clone()).or_insert_with(|| v.clone());
                            }
                        }
                    }
                    rows.push(row);
                }
                Ok(())
            }
            .await;
            if let Err(e) = res {
                if !silent {
                    return Err(e);
                }
            }
        }
        Ok(rows)
    }

    async fn docling(&self, ctx: &ComponentContext, files: Vec<String>) -> Result<Vec<Map<String, Value>>, ComponentError> {
        let base = opt(ctx, "api_url")?.ok_or_else(|| ComponentError::build("The Docling Serve address is required"))?;
        self.check_url(&base)?;
        let base = base.trim_end_matches('/').to_owned();
        let mut headers: Vec<(String, String)> = Vec::new();
        for h in match ctx.input("api_headers").map(FlowValue::to_json_value) {
            Some(Value::Array(a)) => a,
            _ => vec![],
        } {
            if let (Some(k), Some(v)) = (h["key"].as_str(), h["value"].as_str()) {
                if !k.trim().is_empty() {
                    headers.push((k.trim().to_owned(), v.to_owned()));
                }
            }
        }
        let secrets: Vec<String> = headers.iter().map(|(_, v)| v.clone()).collect();
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let with_headers = |mut req: HttpRequest| {
            for (k, v) in &headers {
                req = req.header(k.clone(), v.clone());
            }
            req
        };
        let budget = Duration::from_secs_f64(float_opt(ctx, "max_poll_timeout")?.unwrap_or(3600.0).max(1.0));
        let silent = bool_or(ctx, "silent_errors", false)?;
        let extra = match ctx.input("docling_serve_opts").map(FlowValue::to_json_value) {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        // a previous task id skips the upload
        let mut jobs: Vec<(String, Option<String>)> = Vec::new();
        if let Some(t) = opt(ctx, "task_id")? {
            jobs.push((String::new(), Some(t)));
        } else {
            jobs.extend(files.into_iter().map(|f| (f, None)));
        }
        let mut rows = Vec::new();
        for (file, task) in jobs {
            let res: Result<Map<String, Value>, ComponentError> = async {
                let task_id = match task {
                    Some(t) => t,
                    None => {
                        let (name, bytes) = read_input_file(&self.opts, ctx, &file).await?;
                        let mut fields: Vec<(String, String)> = vec![("to_formats".into(), "json".into()), ("to_formats".into(), "md".into())];
                        for (k, v) in &extra {
                            if k == "to_formats" {
                                fields.clear();
                            }
                            match v {
                                Value::Array(a) => a.iter().for_each(|x| fields.push((k.clone(), json_to_string(x)))),
                                other => fields.push((k.clone(), json_to_string(other))),
                            }
                        }
                        let fref: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                        let (ct, body) = multipart(&fref, &[("files", &name, bytes)]);
                        let req = with_headers(HttpRequest::post(format!("{base}/v1/convert/file/async")).header("content-type", ct).body(body));
                        let v = send_json(&self.opts, "Docling Serve convert", req, &secret_refs).await?;
                        v["task_id"].as_str().ok_or_else(|| ComponentError::build("Docling Serve: task_id missing in the answer"))?.to_owned()
                    }
                };
                let started = Instant::now();
                loop {
                    let st = send_json(&self.opts, "Docling Serve status", with_headers(HttpRequest::get(format!("{base}/v1/status/poll/{task_id}"))), &secret_refs).await?;
                    match st["task_status"].as_str() {
                        Some("success") => break,
                        Some("failure") => return Err(ComponentError::build("Docling Serve: the conversion task failed")),
                        _ => {}
                    }
                    if started.elapsed() >= budget {
                        return Err(ComponentError::build("Docling Serve: the maximum poll time was exceeded"));
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                let res = send_json(&self.opts, "Docling Serve result", with_headers(HttpRequest::get(format!("{base}/v1/result/{task_id}"))), &secret_refs).await?;
                let doc = &res["document"];
                let mut row = Map::new();
                row.insert("text".into(), json!(doc["md_content"].as_str().unwrap_or("")));
                row.insert("file_path".into(), json!(file));
                row.insert("doc".into(), doc["json_content"].clone());
                row.insert("status".into(), res["status"].clone());
                row.insert("task_id".into(), json!(task_id));
                Ok(row)
            }
            .await;
            match res {
                Ok(r) => rows.push(r),
                Err(e) if silent => {
                    let _ = e;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(rows)
    }
}

#[async_trait]
impl Component for DocService {
    fn template(&self) -> ComponentTemplate {
        match self.kind {
            DocKind::Unstructured => {
                let mut t = ComponentTemplate::new("Unstructured", "Unstructured API", "unstructured")
                    .icon("Unstructured")
                    .description("Uses Unstructured.io API to extract clean text from raw source documents. Supports a wide range of file types.");
                for i in base_inputs(UNSTRUCTURED_TYPES) {
                    t = t.input(i);
                }
                t.input(InputSpec::secret("api_key", "Unstructured.io Serverless API Key").required().info("Unstructured API Key. Create at: https://app.unstructured.io/"))
                    .input(InputSpec::message_text("api_url", "Unstructured.io API URL").info("Unstructured API URL."))
                    .input(InputSpec::dropdown("chunking_strategy", "Chunking Strategy", &["", "basic", "by_title", "by_page", "by_similarity"]).value(json!("")).info("Chunking strategy to use, see https://docs.unstructured.io/api-reference/api-services/chunking"))
                    .input(InputSpec::new("unstructured_args", "Additional Arguments", InputKind::NestedDict).info("Optional dictionary of additional arguments to the Loader. See https://docs.unstructured.io/api-reference/api-services/api-parameters for more information."))
                    .output(table_output())
            }
            DocKind::Docling => {
                let mut t = ComponentTemplate::new("DoclingRemote", "Docling Serve", "docling")
                    .icon("Docling")
                    .description("Uses Docling to process input documents connecting to your instance of Docling Serve.");
                for i in base_inputs(DOCLING_TYPES) {
                    t = t.input(i);
                }
                t.input(InputSpec::str("api_url", "Server address").required().info("URL of the Docling Serve instance."))
                    .input(InputSpec::str("task_id", "Task ID").info("Optional task ID from a previous Docling Serve upload. If provided, file input is ignored and the component polls for this task's results."))
                    .input(InputSpec::int("max_concurrency", "Concurrency").value(json!(2)).advanced().with_input_types(&["Message"]).info("Maximum number of concurrent requests for the server (requests are sent one after the other here)."))
                    .input(InputSpec::float("max_poll_timeout", "Maximum poll time").value(json!(3600)).advanced().with_input_types(&["Message"]).info("Maximum waiting time for the document conversion to complete."))
                    .input(InputSpec::table("api_headers", "HTTP headers").advanced().real_time_refresh().with_input_types(&["Data", "JSON"]).attr("table_schema", json!([{"name": "key", "display_name": "Key", "type": "string", "description": "Key name"}, {"name": "value", "display_name": "Value", "load_from_db": true, "type": "string", "description": "Value of the header"}])).value(json!([])).info("Optional headers required for connecting to Docling Serve."))
                    .input(InputSpec::new("docling_serve_opts", "Docling options", InputKind::NestedDict).advanced().with_input_types(&["Message"]).info("Optional dictionary of additional options. See https://github.com/docling-project/docling-serve/blob/main/docs/usage.md for more information."))
                    .output(table_output())
            }
        }
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let types = if self.kind == DocKind::Unstructured { UNSTRUCTURED_TYPES } else { DOCLING_TYPES };
        let files = supported(ctx, types)?;
        let task_only = self.kind == DocKind::Docling && opt(ctx, "task_id")?.is_some();
        if files.is_empty() && !task_only {
            return Ok(FlowValue::Table(Table::from_rows(vec![])));
        }
        let rows = match self.kind {
            DocKind::Unstructured => self.unstructured(ctx, files).await?,
            DocKind::Docling => self.docling(ctx, files).await?,
        };
        ctx.set_status(json!(format!("{} rows", rows.len())));
        Ok(FlowValue::Table(Table::from_rows(rows)))
    }
}

/// Register the conversion components.
pub(crate) fn register(r: &mut weftra_core::ComponentRegistry, opts: &BuiltinOptions) {
    r.register(DocService::new(opts.clone(), DocKind::Unstructured)).register(DocService::new(opts.clone(), DocKind::Docling));
}
