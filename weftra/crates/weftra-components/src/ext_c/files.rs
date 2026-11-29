//! File components: `SaveToFile` (local / host `FileStore` / S3), `FileContentRetriever`, `CSVtoData`, `JSONtoData`,
//! `VideoFile`, `FileSystemTool`.
//!
//! `SaveToFile` formats: DataFrame / Data `csv`, `json`, `markdown`; Message `txt`, `html`, `json`, `markdown`
//! (`excel` needs a spreadsheet writer and is refused with a clear error; AWS formats beyond the text ones are refused).
//! Local storage writes below `file_root` (a bare file name only); with a host `FileStore` the file is saved through it
//! and append mode is not available. Google Drive is not implemented (service-account token exchange + multipart upload).

use async_trait::async_trait;
use weftra_core::value::{Data, Table};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use super::http::read_input_file;
use crate::options::BuiltinOptions;
use crate::util::*;

// ---------------------------------------------------------------------------------------------
// formatting
// ---------------------------------------------------------------------------------------------

fn cell(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

fn columns_of(rows: &[Map<String, Value>]) -> Vec<String> {
    let mut cols: Vec<String> = Vec::new();
    for r in rows {
        for k in r.keys() {
            if !cols.contains(k) {
                cols.push(k.clone());
            }
        }
    }
    cols
}

fn to_csv(rows: &[Map<String, Value>], header: bool) -> String {
    let cols = columns_of(rows);
    let mut out = String::new();
    if header {
        out.push_str(&cols.iter().map(|c| csv_escape(c)).collect::<Vec<_>>().join(","));
        out.push('\n');
    }
    for r in rows {
        out.push_str(&cols.iter().map(|c| csv_escape(&r.get(c).map(cell).unwrap_or_default())).collect::<Vec<_>>().join(","));
        out.push('\n');
    }
    out
}

fn to_markdown(rows: &[Map<String, Value>]) -> String {
    let cols = columns_of(rows);
    let esc = |s: String| s.replace('|', "\\|").replace('\n', " ");
    let mut out = format!("| {} |\n| {} |\n", cols.iter().cloned().map(esc).collect::<Vec<_>>().join(" | "), cols.iter().map(|_| "---").collect::<Vec<_>>().join(" | "));
    for r in rows {
        out.push_str(&format!("| {} |\n", cols.iter().map(|c| esc(r.get(c).map(cell).unwrap_or_default())).collect::<Vec<_>>().join(" | ")));
    }
    out
}

/// What `SaveToFile` is saving.
enum Content {
    Table(Vec<Map<String, Value>>),
    Data(Data),
    Message(String),
}

impl Content {
    fn kind(&self) -> &'static str {
        match self {
            Content::Table(_) => "DataFrame",
            Content::Data(_) => "Data",
            Content::Message(_) => "Message",
        }
    }

    fn from_value(v: &FlowValue) -> Result<Content, ComponentError> {
        Ok(match v {
            FlowValue::Table(t) => Content::Table(t.rows.clone()),
            FlowValue::Data(d) => Content::Data(d.clone()),
            FlowValue::Message(m) => Content::Message(m.text.clone()),
            FlowValue::List(l) if l.iter().all(|x| matches!(x, FlowValue::Data(_))) && !l.is_empty() => Content::Table(l.iter().filter_map(|x| if let FlowValue::Data(d) = x { Some(d.data.clone()) } else { None }).collect()),
            FlowValue::Json(Value::Array(a)) if a.iter().all(Value::is_object) && !a.is_empty() => Content::Table(a.iter().filter_map(|x| x.as_object().cloned()).collect()),
            FlowValue::Json(Value::Object(o)) => Content::Table(vec![o.clone()]),
            FlowValue::Text(s) => match serde_json::from_str::<Value>(s) {
                Ok(Value::Array(a)) if !a.is_empty() && a.iter().all(Value::is_object) => Content::Table(a.iter().filter_map(|x| x.as_object().cloned()).collect()),
                Ok(Value::Object(o)) => Content::Table(vec![o]),
                _ => Content::Message(s.clone()),
            },
            FlowValue::Null => return Err(ComponentError::build("Input type is not set.")),
            other => return Err(ComponentError::build(format!("Unsupported input type: {other:?}"))),
        })
    }

    fn default_format(&self) -> &'static str {
        match self {
            Content::Table(_) => "csv",
            _ => "json",
        }
    }

    fn allowed(&self) -> &'static [&'static str] {
        match self {
            Content::Message(_) => &["txt", "html", "json", "markdown"],
            _ => &["csv", "excel", "json", "markdown"],
        }
    }

    /// Serialise for `fmt`; `append` serialises only what is added to an existing file.
    fn render(&self, fmt: &str, existing: Option<&str>) -> Result<String, ComponentError> {
        let append = existing.is_some();
        Ok(match (self, fmt) {
            (_, "excel") => return Err(ComponentError::build("The excel format needs a spreadsheet writer, which this build does not include; use csv or json")),
            (Content::Table(rows), "csv") => to_csv(rows, !append),
            (Content::Table(rows), "json") => {
                let mut all: Vec<Value> = match existing.map(str::trim).filter(|e| !e.is_empty()).and_then(|e| serde_json::from_str::<Value>(e).ok()) {
                    Some(Value::Array(a)) => a,
                    Some(o @ Value::Object(_)) => vec![o],
                    _ => vec![],
                };
                all.extend(rows.iter().cloned().map(Value::Object));
                serde_json::to_string_pretty(&all).map_err(err)?
            }
            (Content::Table(rows), "markdown") => to_markdown(rows),
            (Content::Data(d), "csv") => to_csv(std::slice::from_ref(&d.data), !append),
            (Content::Data(d), "json") => {
                let mut all: Vec<Value> = match existing.map(str::trim).filter(|e| !e.is_empty()).and_then(|e| serde_json::from_str::<Value>(e).ok()) {
                    Some(Value::Array(a)) => a,
                    Some(o @ Value::Object(_)) => vec![o],
                    _ => vec![],
                };
                if append {
                    all.push(Value::Object(d.data.clone()));
                    serde_json::to_string_pretty(&all).map_err(err)?
                } else {
                    serde_json::to_string_pretty(&d.data).map_err(err)?
                }
            }
            (Content::Data(d), "markdown") => to_markdown(std::slice::from_ref(&d.data)),
            (Content::Message(t), "txt" | "markdown") => t.clone(),
            (Content::Message(t), "html") => format!("<html><body><pre>{}</pre></body></html>", t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")),
            (Content::Message(t), "json") => serde_json::to_string_pretty(&json!({"message": t})).map_err(err)?,
            (c, f) => return Err(ComponentError::build(format!("Unsupported {} format: {f}", c.kind()))),
        })
    }
}

fn plain_text_format(fmt: &str) -> bool {
    matches!(fmt, "txt" | "json" | "markdown" | "md" | "csv" | "xml" | "html" | "yaml" | "log" | "tsv" | "jsonl")
}

fn bare_file_name(raw: &str) -> Result<String, ComponentError> {
    let n = raw.trim();
    let bad = n.is_empty() || n.contains('\0') || n.contains('/') || n.contains('\\') || n == "." || n == ".." || n.contains("..") || (n.len() > 1 && n.as_bytes()[1] == b':');
    if bad {
        return Err(ComponentError::build("Local file name must be a file name only, without paths or parent directory references."));
    }
    Ok(n.to_owned())
}

fn with_extension(name: &str, fmt: &str) -> String {
    let ext = if fmt == "markdown" { "markdown" } else { fmt };
    if name.to_ascii_lowercase().ends_with(&format!(".{ext}")) {
        name.to_owned()
    } else {
        format!("{name}.{ext}")
    }
}

/// `SaveToFile`.
pub struct SaveToFile {
    opts: BuiltinOptions,
}

impl SaveToFile {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }

    fn location(ctx: &ComponentContext) -> String {
        match ctx.input("storage_location").map(FlowValue::to_json_value) {
            Some(Value::Array(a)) => a.first().and_then(|x| x.get("name").or(Some(x)).and_then(Value::as_str)).unwrap_or("Local").to_owned(),
            Some(Value::String(s)) if !s.is_empty() => s,
            _ => "Local".to_owned(),
        }
    }

    async fn save_local(&self, ctx: &ComponentContext, content: &Content, name: &str, fmt: &str) -> Result<String, ComponentError> {
        if !content.allowed().contains(&fmt) {
            return Err(ComponentError::build(format!("Invalid file format '{fmt}' for {}. Allowed: {:?}", content.kind(), content.allowed())));
        }
        let file = with_extension(&bare_file_name(name)?, fmt);
        if let Some(fs) = &self.opts.file_store {
            let text = content.render(fmt, None)?;
            let rec = fs.save(ctx.user_id(), &file, text.into_bytes(), None).await?;
            return Ok(format!("{} saved successfully as '{}' at {}", content.kind(), rec.name, rec.path.display()));
        }
        let dir = match &self.opts.file_root {
            Some(r) => r.clone(),
            None => std::env::current_dir().map_err(err)?,
        };
        let path = self.opts.resolve_user_dir_for_write(&dir.join(&file).to_string_lossy())?;
        let append = bool_or(ctx, "append_mode", false)? && path.exists() && plain_text_format(fmt);
        let existing = if append { Some(std::fs::read_to_string(&path).map_err(err)?) } else { None };
        let mut text = content.render(fmt, existing.as_deref())?;
        if let Some(prev) = &existing {
            // json is rewritten as one array; text formats are appended after a blank line (csv without a header)
            if fmt == "csv" {
                text = format!("{prev}{}{text}", if prev.ends_with('\n') { "" } else { "\n" });
            } else if fmt != "json" {
                text = format!("{prev}\n\n{text}");
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(err)?;
        }
        std::fs::write(&path, text).map_err(err)?;
        let verb = if append { "appended to" } else { "saved successfully as" };
        Ok(format!("{} {verb} '{}' at {}", content.kind(), file, path.display()))
    }

    #[cfg(feature = "integrations")]
    async fn save_aws(&self, ctx: &ComponentContext, content: &Content, name: &str) -> Result<String, ComponentError> {
        let fmt = opt(ctx, "file_format")?.or(opt(ctx, "aws_format")?).unwrap_or_else(|| "txt".to_owned());
        let (body, mime) = match fmt.as_str() {
            "json" | "jsonl" => (content.render("json", None)?, "application/json"),
            "csv" | "tsv" => (content.render("csv", None)?, "text/csv"),
            "html" => (content.render("html", None).unwrap_or_else(|_| String::new()), "text/html"),
            "txt" | "md" | "xml" | "yaml" | "log" => (match content {
                Content::Message(t) => t.clone(),
                other => other.render("json", None)?,
            }, "text/plain"),
            other => return Err(ComponentError::build(format!("The '{other}' format is not supported for S3 in this build (text formats only)"))),
        };
        let access = secret_opt(ctx, "aws_access_key_id").ok_or_else(|| ComponentError::build("AWS Access Key ID is required for S3 storage."))?;
        let secret = secret_opt(ctx, "aws_secret_access_key").ok_or_else(|| ComponentError::build("AWS Secret Key is required for S3 storage."))?;
        let bucket = opt(ctx, "bucket_name")?.ok_or_else(|| ComponentError::build("S3 Bucket Name is required."))?;
        let region = opt(ctx, "aws_region")?.unwrap_or_else(|| "us-east-1".to_owned());
        let prefix = opt(ctx, "s3_prefix")?.map(|p| format!("{}/", p.trim_matches('/'))).unwrap_or_default();
        let key = format!("{prefix}{}", with_extension(&bare_file_name(name)?, &fmt));
        let url = format!("https://s3.{region}.amazonaws.com/{bucket}/{}", key.split('/').map(|s| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>()).collect::<Vec<_>>().join("/"));
        let payload = body.into_bytes();
        let headers = nexura_connectors::connectors::s3::sigv4_headers("PUT", &url, &access, &secret, &region, "s3", &payload, chrono::Utc::now(), true, None).map_err(|e| ComponentError::build(e.to_string()))?;
        let mut req = nexura_core::http::HttpRequest::new(nexura_core::http::Method::Put, url).header("content-type", mime).body(payload);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        super::http::send_text(&self.opts, "S3 upload", req, &[&access, &secret]).await?;
        Ok(format!("{} saved successfully as '{key}' in S3 bucket '{bucket}'", content.kind()))
    }

    #[cfg(not(feature = "integrations"))]
    async fn save_aws(&self, _ctx: &ComponentContext, _content: &Content, _name: &str) -> Result<String, ComponentError> {
        Err(ComponentError::build("S3 storage is not compiled in (enable the `integrations` feature)"))
    }
}

#[async_trait]
impl Component for SaveToFile {
    fn template(&self) -> ComponentTemplate {
        let opts_list = vec![json!({"name": "Local", "icon": "hard-drive"}), json!({"name": "AWS", "icon": "Amazon"}), json!({"name": "Google Drive", "icon": "google"})];
        let mut loc = InputSpec::new("storage_location", "Storage Location", InputKind::SortableList { options: opts_list }).real_time_refresh().advanced().value(json!([{"name": "Local", "icon": "hard-drive"}]));
        loc = loc.attr("limit", json!(1)).attr("placeholder", json!("Select Location")).info("Choose where to save the file.");
        let cloud = |i: InputSpec| i.hidden();
        ComponentTemplate::new("SaveToFile", "Write File", "files_and_knowledge")
            .icon("file-text")
            .description("Save content to a file in the specified format and return its path.")
            .input(loc)
            .input(InputSpec::new("input", "File Content", InputKind::DataFrameInput).with_input_types(&["Data", "JSON", "DataFrame", "Table", "Message"]).required().tool_mode().info("The content to save. Accepts a DataFrame, Data, or Message object directly. Can also accept a JSON string (e.g. '[{\"col1\": \"val1\"}]') which will be parsed into a DataFrame, or plain text which will be saved as a Message."))
            .input(InputSpec::str("file_name", "File Name").required().tool_mode().info("File name without extension (e.g. 'report'). Extension is added automatically."))
            .input(InputSpec::str("file_format", "File Format (Tool)").tool_mode().hidden().info("Output format: 'csv', 'json', 'txt', 'html', 'excel', 'markdown'. Overrides pre-configured format."))
            .input(InputSpec::bool("append_mode", "Append").value(json!(false)).info("Append to file if it exists (only for Local storage with plain text formats). Not supported for cloud storage (AWS/Google Drive)."))
            .input(InputSpec::dropdown("local_format", "File Format", &["csv", "excel", "json", "markdown", "txt", "html"]).value(json!("json")).info("Select the file format for local storage."))
            .input(cloud(InputSpec::dropdown("aws_format", "File Format", &["txt", "json", "csv", "xml", "html", "md", "yaml", "log", "tsv", "jsonl", "parquet", "xlsx", "zip"]).value(json!("txt")).info("Select the file format for AWS S3 storage.")))
            .input(cloud(InputSpec::dropdown("gdrive_format", "File Format", &["txt", "html", "json", "csv", "xlsx", "slides", "docs", "jpg", "mp3"]).value(json!("txt")).info("Select the file format for Google Drive storage.")))
            .input(cloud(InputSpec::secret("aws_access_key_id", "AWS Access Key ID").info("Optional. Falls back to the AWS_ACCESS_KEY_ID environment variable.")))
            .input(cloud(InputSpec::secret("aws_secret_access_key", "AWS Secret Key").info("Optional. Falls back to the AWS_SECRET_ACCESS_KEY environment variable.")))
            .input(cloud(InputSpec::str("bucket_name", "S3 Bucket Name").info("Optional. Falls back to the configured object storage bucket.")))
            .input(cloud(InputSpec::str("aws_region", "AWS Region").info("AWS region (e.g., us-east-1, eu-west-1).")))
            .input(cloud(InputSpec::str("s3_prefix", "S3 Prefix").info("Prefix for all files in S3.")))
            .input(cloud(InputSpec::secret("service_account_key", "GCP Credentials Secret Key").required().info("Your Google Cloud Platform service account JSON key as a secret string (complete JSON content).")))
            .input(cloud(InputSpec::str("folder_id", "Google Drive Folder ID").required().info("The Google Drive folder ID where the file will be uploaded. The folder must be shared with the service account email.")))
            .output(OutputDef::new("message", "File Path", &["Message"]).method("save_to_file").info("Save data to a file. Arguments: 'input' - the content to save; 'file_name' - the name to save as, without extension (e.g. 'report'); 'file_format' - output format: 'csv', 'json', 'txt', 'html', 'excel', 'markdown' (optional). Returns a confirmation with the file path or URL."))
    }

    fn update_build_config(&self, node: &mut weftra_core::wire::FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        if field != "storage_location" {
            return Ok(());
        }
        let selected = value.as_array().and_then(|a| a.first()).and_then(|x| x.get("name")).and_then(Value::as_str).unwrap_or("Local").to_owned();
        let show = |node: &mut weftra_core::wire::FrontendNode, names: &[&str], on: bool| {
            for n in names {
                if let Some(f) = node.field_mut(n) {
                    f.show = on.into();
                    if on {
                        f.advanced = false.into();
                    }
                }
            }
        };
        let all = ["append_mode", "local_format", "aws_format", "gdrive_format", "aws_access_key_id", "aws_secret_access_key", "bucket_name", "aws_region", "s3_prefix", "service_account_key", "folder_id"];
        show(node, &all, false);
        match selected.as_str() {
            "Local" => show(node, &["append_mode", "local_format"], true),
            "AWS" => show(node, &["aws_format", "aws_access_key_id", "aws_secret_access_key", "bucket_name", "aws_region", "s3_prefix"], true),
            "Google Drive" => show(node, &["gdrive_format", "service_account_key", "folder_id"], true),
            _ => {}
        }
        Ok(())
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let name = opt(ctx, "file_name")?.ok_or_else(|| ComponentError::build("File name must be provided."))?;
        let content = Content::from_value(ctx.input("input").ok_or_else(|| ComponentError::build("Input type is not set."))?)?;
        let msg = match Self::location(ctx).as_str() {
            "Local" => {
                let fmt = opt(ctx, "file_format")?.or(opt(ctx, "local_format")?).unwrap_or_else(|| content.default_format().to_owned());
                self.save_local(ctx, &content, &name, &fmt).await?
            }
            "AWS" => self.save_aws(ctx, &content, &name).await?,
            "Google Drive" => return Err(ComponentError::build("Google Drive storage is not implemented in this build; use Local or AWS")),
            other => return Err(ComponentError::build(format!("Unsupported storage location: {other}"))),
        };
        ctx.set_status(json!(msg));
        Ok(message_value(msg))
    }
}

// ---------------------------------------------------------------------------------------------
// FileContentRetriever
// ---------------------------------------------------------------------------------------------

/// `FileContentRetriever`: the text (or table) of a file, from a `File` component's output or from disk.
pub struct FileContentRetriever {
    opts: BuiltinOptions,
}

impl FileContentRetriever {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }

    /// `path -> text` of the connected `file_data` rows (`file_path` / `path` / `source` with `text`).
    fn known_texts(ctx: &ComponentContext) -> Result<Vec<(String, String)>, ComponentError> {
        let mut out = Vec::new();
        for d in input_data_items(ctx, "file_data")? {
            let path = ["file_path", "path", "source"].iter().find_map(|k| d.data.get(*k).and_then(Value::as_str)).map(str::to_owned);
            if let Some(p) = path {
                out.push((p, d.get_text()));
            }
        }
        Ok(out)
    }

    async fn text_of(&self, ctx: &ComponentContext, raw: &str) -> Result<String, ComponentError> {
        let known = Self::known_texts(ctx)?;
        let base = |p: &str| p.rsplit(['/', '\\']).next().unwrap_or(p).to_owned();
        if let Some((_, t)) = known.iter().find(|(p, _)| p == raw).or_else(|| known.iter().find(|(p, _)| base(p) == base(raw))) {
            return Ok(t.clone());
        }
        let (_, bytes) = read_input_file(&self.opts, ctx, raw).await.map_err(|_| ComponentError::build(format!("File not found: {}", base(raw))))?;
        String::from_utf8(bytes).map_err(|_| ComponentError::build("The file is not valid UTF-8 text"))
    }
}

#[async_trait]
impl Component for FileContentRetriever {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("FileContentRetriever", "File Content Retriever", "files_ingestion")
            .icon("file-text")
            .description("Retrieves the text content of a file given its path. Connect to an agent as a tool so it can read file contents.")
            .input(InputSpec::handle("file_data", "File Data", &["Data", "DataFrame", "Message"]).list().info("Output from a Read File component."))
            .input(InputSpec::str("persistent_dir", "Persistent Directory").value(json!("")).info("Optional directory for persisting file maps across runs. If empty, maps are kept in memory only (accepted, not used)."))
            .input(InputSpec::new("file_path", "File Path", InputKind::Query).with_input_types(&["Message"]).tool_mode().info("The full file path as a string (e.g., '/path/to/file.csv'). Do not pass search results or other objects."))
            .output(OutputDef::new("content", "File Content", &["Message"]).method("retrieve_content").info("Retrieves file content as text. IMPORTANT: Pass ONLY the file path as a string. Returns: A Message containing the file's text content. Raises ValueError if file path is missing or file not found."))
            .output(OutputDef::new("dataframe", "Table", &["DataFrame", "Table"]).method("retrieve_content_as_dataframe").info("Retrieves file content as a table. Supported formats: CSV, TSV, JSON."))
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let raw = opt(ctx, "file_path")?.ok_or_else(|| ComponentError::build("File path is required"))?;
        let text = self.text_of(ctx, &raw).await?;
        if output == "content" {
            return Ok(message_value(text));
        }
        let lower = raw.to_ascii_lowercase();
        let rows: Vec<Map<String, Value>> = if lower.ends_with(".json") {
            match serde_json::from_str::<Value>(&text).map_err(|e| ComponentError::build(format!("Failed to parse the file: {e}")))? {
                Value::Array(a) => a.into_iter().map(|x| x.as_object().cloned().unwrap_or_else(|| { let mut m = Map::new(); m.insert("value".into(), x); m })).collect(),
                Value::Object(o) => vec![o],
                other => vec![{ let mut m = Map::new(); m.insert("value".into(), other); m }],
            }
        } else if lower.ends_with(".csv") || lower.ends_with(".tsv") {
            csv_rows(&text, if lower.ends_with(".tsv") { '\t' } else { ',' })?
        } else {
            return Err(ComponentError::build("Unsupported format for a table: use CSV, TSV or JSON"));
        };
        Ok(FlowValue::Table(Table::from_rows(rows)))
    }
}

fn csv_rows(text: &str, delimiter: char) -> Result<Vec<Map<String, Value>>, ComponentError> {
    let grid = nexura_text::loader::parse_csv(text, delimiter).map_err(nx)?;
    let mut it = grid.into_iter();
    let header = it.next().unwrap_or_default();
    Ok(it
        .map(|row| {
            let mut m = Map::new();
            for (i, h) in header.iter().enumerate() {
                m.insert(h.clone(), Value::String(row.get(i).cloned().unwrap_or_default()));
            }
            m
        })
        .collect())
}

// ---------------------------------------------------------------------------------------------
// CSVtoData / JSONtoData / VideoFile
// ---------------------------------------------------------------------------------------------

/// Which loader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoaderKind {
    /// `CSVtoData`.
    Csv,
    /// `JSONtoData`.
    Json,
}

/// `CSVtoData` and `JSONtoData` (legacy loaders).
pub struct DataLoader {
    opts: BuiltinOptions,
    kind: LoaderKind,
}

impl DataLoader {
    /// Create the loader of `kind`.
    pub fn new(opts: BuiltinOptions, kind: LoaderKind) -> Self {
        Self { opts, kind }
    }
}

#[async_trait]
impl Component for DataLoader {
    fn template(&self) -> ComponentTemplate {
        match self.kind {
            LoaderKind::Csv => ComponentTemplate::new("CSVtoData", "Load CSV", "data_source")
                .icon("file-spreadsheet")
                .description("Load a CSV file, CSV from a file path, or a valid CSV string and convert it to a list of Data")
                .legacy()
                .input(InputSpec::file("csv_file", "CSV File", &["csv"]).info("Upload a CSV file to convert to a list of Data objects"))
                .input(InputSpec::message_text("csv_path", "CSV File Path").info("Provide the path to the CSV file as pure text"))
                .input(InputSpec::multiline("csv_string", "CSV String").info("Paste a CSV string directly to convert to a list of Data objects"))
                .input(InputSpec::message_text("text_key", "Text Key").value(json!("text")).info("The key to use for the text column. Defaults to 'text'."))
                .output(OutputDef::new("data_list", "JSON List", &["Data", "JSON"]).method("load_csv_to_data")),
            LoaderKind::Json => ComponentTemplate::new("JSONtoData", "Load JSON", "data_source")
                .icon("braces")
                .description("Convert a JSON file, JSON from a file path, or a JSON string to a Data object or a list of Data objects")
                .legacy()
                .input(InputSpec::file("json_file", "JSON File", &["json"]).info("Upload a JSON file to convert to a Data object or list of Data objects"))
                .input(InputSpec::message_text("json_path", "JSON File Path").info("Provide the path to the JSON file as pure text"))
                .input(InputSpec::multiline("json_string", "JSON String").info("Enter a valid JSON string (object or array) to convert to a Data object or list of Data objects"))
                .output(OutputDef::new("data", "JSON", &["Data", "JSON"]).method("convert_json_to_data")),
        }
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let (file_f, path_f, str_f, ext, label) = match self.kind {
            LoaderKind::Csv => ("csv_file", "csv_path", "csv_string", ".csv", "CSV"),
            LoaderKind::Json => ("json_file", "json_path", "json_string", ".json", "JSON"),
        };
        let given: Vec<Option<String>> = [file_f, path_f, str_f].iter().map(|f| opt(ctx, f)).collect::<Result<_, _>>()?;
        if given.iter().filter(|g| g.is_some()).count() != 1 {
            return Err(ComponentError::build(format!("Please provide exactly one of: {label} file, file path, or {label} string.")));
        }
        let text = if let Some(p) = given[0].as_ref().or(given[1].as_ref()) {
            if !p.to_ascii_lowercase().ends_with(ext) {
                return Err(ComponentError::build(format!("The provided file must be a {label} file.")));
            }
            let (_, bytes) = read_input_file(&self.opts, ctx, p).await?;
            String::from_utf8(bytes).map_err(|_| ComponentError::build("The file is not valid UTF-8 text"))?
        } else {
            given[2].clone().unwrap_or_default()
        };
        match self.kind {
            LoaderKind::Csv => {
                let key = opt(ctx, "text_key")?.unwrap_or_else(|| "text".to_owned());
                let rows = csv_rows(&text, ',').map_err(|e| ComponentError::build(format!("CSV parsing error: {e}")))?;
                let out: Vec<FlowValue> = rows.into_iter().map(|r| { let mut d = Data::from_map(r); d.text_key = key.clone(); FlowValue::Data(d) }).collect();
                ctx.set_status(json!(format!("{} rows", out.len())));
                Ok(FlowValue::List(out))
            }
            LoaderKind::Json => {
                let v: Value = serde_json::from_str(&text).map_err(|e| ComponentError::build(format!("Invalid JSON or Python literal: {e}")))?;
                Ok(match v {
                    Value::Array(a) => FlowValue::List(a.into_iter().map(|x| FlowValue::Data(match x { Value::Object(o) => Data::from_map(o), other => Data::from_text(cell(&other)) })).collect()),
                    Value::Object(o) => FlowValue::Data(Data::from_map(o)),
                    other => FlowValue::Data(Data::from_text(cell(&other))),
                })
            }
        }
    }
}

const VIDEO_TYPES: &[&str] = &["mp4", "avi", "mov", "mkv", "webm", "flv", "wmv", "mpg", "mpeg", "m4v", "3gp", "3g2", "m2v", "mxf", "dv", "vob", "ogv", "rm", "rmvb", "amv", "divx", "m2ts", "mts", "ts", "qt", "yuv", "y4m"];

/// `VideoFile`: a video path as a row `{file_path, text}` (no decoding).
pub struct VideoFile {
    opts: BuiltinOptions,
}

impl VideoFile {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for VideoFile {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("VideoFile", "Video File", "twelvelabs")
            .icon("TwelveLabs")
            .description("Load a video file in common video formats.")
            .input(InputSpec::file("file_path", "Video File", VIDEO_TYPES).required().info("Upload a video file in any common video format supported by ffmpeg"))
            .output(OutputDef::new("dataframe", "Table", &["DataFrame", "Table"]).method("load_files"))
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let raw = opt(ctx, "file_path")?.ok_or_else(|| ComponentError::build("No video file provided."))?;
        let ext = raw.rsplit('.').next().map(str::to_ascii_lowercase).unwrap_or_default();
        if !VIDEO_TYPES.contains(&ext.as_str()) {
            return Err(ComponentError::build(format!("Unsupported video format '.{ext}'")));
        }
        let path = self.opts.resolve_user_path(ctx.user_id(), &raw).await?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut row = Map::new();
        row.insert("text".into(), json!(path.to_string_lossy()));
        row.insert("file_path".into(), json!(path.to_string_lossy()));
        row.insert("name".into(), json!(name));
        Ok(FlowValue::Table(Table::from_rows(vec![row])))
    }
}

// ---------------------------------------------------------------------------------------------
// FileSystemTool
// ---------------------------------------------------------------------------------------------

/// `FileSystemTool`: sandboxed read / write / edit / search tools below `file_root` (feature `integrations`).
pub struct FileSystemTool {
    opts: BuiltinOptions,
}

impl FileSystemTool {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }

    #[cfg(feature = "integrations")]
    fn open(&self, ctx: &ComponentContext) -> Result<nexura_tools::filesystem::ScopedFilesystem, ComponentError> {
        if self.opts.file_store.is_some() {
            return Err(ComponentError::build("File system tools are not available on a multi-user host"));
        }
        let root = self.opts.file_root.clone().ok_or_else(|| ComponentError::build("File system tools need a file root (BuiltinOptions::with_file_root)"))?;
        let sub = opt(ctx, "root_path")?.unwrap_or_default();
        if sub.contains("..") || sub.starts_with('/') || sub.contains('\\') {
            return Err(ComponentError::build("Workspace sub-path must be relative and stay inside the workspace"));
        }
        let dir = if sub.is_empty() { root } else { root.join(&sub) };
        std::fs::create_dir_all(&dir).map_err(err)?;
        nexura_tools::filesystem::ScopedFilesystem::open(&dir, Default::default()).map_err(|e| ComponentError::build(e.to_string()))
    }
}

#[async_trait]
impl Component for FileSystemTool {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("FileSystemTool", "File System", "files_and_knowledge")
            .icon("folder")
            .description("Sandboxed filesystem access for agents.")
            .input(InputSpec::str("root_path", "Workspace Sub-path").value(json!("")).info("Sub-folder inside your sandboxed workspace. Leave empty to use the root of the workspace."))
            .input(InputSpec::bool("read_only", "Read Only").value(json!(false)).advanced().info("If true, write and edit operations are disabled."))
            .input(InputSpec::str("tool_mode_trigger", "").tool_mode().hidden())
            .output(OutputDef::new("metadata", "JSON", &["Data"]).method("build_metadata"))
            .output(OutputDef::new("tools", "Tools", &["Tool"]).method("build_tools").no_tool().info("The read / write / edit / search tools for an agent (this build exposes them as a dedicated output)."))
    }

    #[cfg(feature = "integrations")]
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let fs = self.open(ctx)?;
        let read_only = bool_or(ctx, "read_only", false)?;
        if output == "tools" {
            let all = fs.tools(false);
            let tools = if read_only { all.into_iter().filter(|t| { let n = t.spec().name.to_ascii_lowercase(); !(n.contains("write") || n.contains("edit")) }).collect() } else { all };
            return Ok(FlowValue::Tools(tools));
        }
        let mut registered = vec!["read_file", "glob_search", "grep_search"];
        if !read_only {
            registered.extend(["write_file", "edit_file"]);
        }
        let mut m = Map::new();
        m.insert("root_path".into(), json!(opt(ctx, "root_path")?.unwrap_or_default()));
        m.insert("read_only".into(), json!(read_only));
        m.insert("scope_id".into(), json!(fs.scope_id()));
        m.insert("tools".into(), json!(registered));
        Ok(FlowValue::Data(Data::from_map(m)))
    }

    #[cfg(not(feature = "integrations"))]
    async fn run_output(&self, _output: &str, _ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        Err(ComponentError::build("File system tools are not compiled in (enable the `integrations` feature)"))
    }
}

/// Register the file components.
pub(crate) fn register(r: &mut weftra_core::ComponentRegistry, opts: &BuiltinOptions) {
    r.register(SaveToFile::new(opts.clone()))
        .register(FileContentRetriever::new(opts.clone()))
        .register(DataLoader::new(opts.clone(), LoaderKind::Csv))
        .register(DataLoader::new(opts.clone(), LoaderKind::Json))
        .register(VideoFile::new(opts.clone()))
        .register(FileSystemTool::new(opts.clone()));
}
