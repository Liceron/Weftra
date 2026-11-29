//! Data sources: `File`, `Directory`, `URLComponent`, `APIRequest`.

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use nexura_core::http::{HttpRequest, HttpResponse, Method};
use weftra_core::value::{Data, Table};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use nexura_text::loader::{parse_csv, strip_html};
use nexura_text::{Document, DocumentLoader, HtmlTextLoader, MarkdownLoader, TextLoader};
use serde_json::{json, Map, Value};
use url::Url;

use crate::options::BuiltinOptions;
use crate::util::*;

const DATA: &[&str] = &["Data", "JSON"];
const FRAME: &[&str] = &["DataFrame", "Table"];

/// Text file extensions the `File` and `Directory` components read.
pub const TEXT_FILE_TYPES: &[&str] = &["txt", "md", "mdx", "markdown", "csv", "json", "jsonl", "yaml", "yml", "xml", "html", "htm", "py", "sh", "sql", "js", "ts", "tsx", "rs", "toml", "log"];

/// Binary formats the `File` component reads besides the text types: PDF (text layer) and DOCX through the
/// `nexura-knowledge` parsers, ZIP archives member by member, and images (a row with the path and no text, no OCR).
pub const BINARY_FILE_TYPES: &[&str] = &["pdf", "docx", "zip", "bmp", "gif", "jpeg", "jpg", "png", "tiff", "webp"];
const IMAGE_TYPES: &[&str] = &["bmp", "gif", "jpeg", "jpg", "png", "tiff", "webp"];

fn file_types() -> Vec<&'static str> {
    TEXT_FILE_TYPES.iter().chain(BINARY_FILE_TYPES.iter()).copied().collect()
}

fn ext_of(p: &std::path::Path) -> String {
    p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

struct Loaded {
    path: String,
    text: String,
    rows: Vec<Map<String, Value>>,
    json: Option<Value>,
}

/// A PDF, DOCX, ZIP or image file.
async fn load_binary(path: &std::path::Path, ext: &str) -> Result<Loaded, ComponentError> {
    use nexura_knowledge::{detect_mime, parse_archive, parse_document, ParseLimits};
    let display = path.to_string_lossy().into_owned();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let bytes = tokio::fs::read(path).await.map_err(|e| ComponentError::build(format!("cannot read '{name}': {e}")))?;
    let limits = ParseLimits::default();
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    if IMAGE_TYPES.contains(&ext) {
        // no OCR: the row carries the path only
        let mut m = Map::new();
        m.insert("text".into(), json!(""));
        m.insert("file_path".into(), json!(display));
        return Ok(Loaded { path: display, text: String::new(), rows: vec![m], json: None });
    }
    if ext == "zip" {
        let out = parse_archive(&name, &bytes, &limits).map_err(nx)?;
        for m in out.members {
            let mut r = Map::new();
            r.insert("text".into(), json!(m.parsed.text));
            r.insert("file_path".into(), json!(display));
            r.insert("archive_member".into(), json!(m.path));
            texts.push(m.parsed.text);
            rows.push(r);
        }
    } else {
        let mime = detect_mime(&bytes, &name);
        let parsed = parse_document(&name, mime, &bytes, &limits).map_err(nx)?;
        let mut r = Map::new();
        r.insert("text".into(), json!(parsed.text));
        r.insert("file_path".into(), json!(display));
        for (k, v) in parsed.metadata {
            r.entry(k).or_insert(v);
        }
        texts.push(parsed.text);
        rows.push(r);
    }
    if rows.is_empty() {
        rows.push([("text".to_owned(), json!("")), ("file_path".to_owned(), json!(display))].into_iter().collect());
    }
    Ok(Loaded { path: display, text: texts.join("\n\n"), rows, json: None })
}

async fn load_file(path: &std::path::Path) -> Result<Loaded, ComponentError> {
    let ext = ext_of(path);
    if BINARY_FILE_TYPES.contains(&ext.as_str()) {
        return load_binary(path, &ext).await;
    }
    if !TEXT_FILE_TYPES.contains(&ext.as_str()) {
        return Err(ComponentError::build(format!("Unsupported file type '.{ext}' for {}", path.display())));
    }
    let display = path.to_string_lossy().into_owned();
    let docs: Vec<Document> = match ext.as_str() {
        "md" | "mdx" | "markdown" => MarkdownLoader::new(path).load().await.map_err(nx)?,
        "html" | "htm" => HtmlTextLoader::new(path).load().await.map_err(nx)?,
        _ => TextLoader::new(path).with_lossy(true).load().await.map_err(nx)?,
    };
    let text = docs.iter().map(|d| d.page_content.clone()).collect::<Vec<_>>().join("\n");
    let mut json = None;
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    match ext.as_str() {
        "csv" => {
            let table = parse_csv(&text, ',').map_err(nx)?;
            if let Some((head, body)) = table.split_first() {
                for r in body {
                    let mut m = Map::new();
                    for (i, h) in head.iter().enumerate() {
                        m.insert(h.clone(), json!(r.get(i).cloned().unwrap_or_default()));
                    }
                    rows.push(m);
                }
            }
        }
        "json" => {
            let v: Value = serde_json::from_str(&text).map_err(|e| ComponentError::build(format!("{display} is not valid JSON: {e}")))?;
            match &v {
                Value::Array(a) => rows.extend(a.iter().map(|x| match x {
                    Value::Object(o) => o.clone(),
                    other => [("text".to_owned(), other.clone())].into_iter().collect(),
                })),
                Value::Object(o) => rows.push(o.clone()),
                other => rows.push([("text".to_owned(), other.clone())].into_iter().collect()),
            }
            json = Some(v);
        }
        _ => {}
    }
    if rows.is_empty() {
        rows.push([("text".to_owned(), json!(text))].into_iter().collect());
    }
    for r in &mut rows {
        r.insert("file_path".into(), json!(display));
    }
    Ok(Loaded { path: display, text, rows, json })
}

/// `File` ("Read File").
pub struct FileComponent {
    opts: BuiltinOptions,
}

impl FileComponent {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for FileComponent {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("File", "Read File", "files_and_knowledge")
            .description("Loads and returns the content from local text files.")
            .icon("file-text")
            .input(InputSpec::file("path", "Files", &file_types()).list().info("Supported file extensions: text, markdown, csv, json, html, PDF, DOCX, ZIP archives and images (images give a row without text)."))
            .input(InputSpec::handle("file_path", "Server File Path", &["Data", "JSON", "Message"]).list().info("Data object with a 'file_path' property pointing to a server file or a Message object with a path to the file."))
            .input(InputSpec::str("separator", "Separator").value(json!("\n\n")).advanced().info("Specify the separator to use between multiple outputs in Message format."))
            .input(InputSpec::bool("silent_errors", "Silent Errors").value(json!(false)).advanced().info("If true, errors will not raise an exception."))
            .input(InputSpec::bool("delete_server_file_after_processing", "Delete Server File After Processing").value(json!(true)).advanced().info("Accepted for parity; files are never deleted by this build."))
            .input(InputSpec::bool("ignore_unsupported_extensions", "Ignore Unsupported Extensions").value(json!(true)).advanced())
            .input(InputSpec::bool("advanced_mode", "Advanced Parser").value(json!(false)).advanced().info("Docling-based parsing is not available; the built-in parsers are always used."))
            .input(InputSpec::int("concurrency_multithreading", "Processing Concurrency").value(json!(1)).advanced().info("Accepted for parity; files are read one after the other."))
            .output(OutputDef::new("message", "Raw Content", &["Message"]).method("load_files_message"))
            .output(OutputDef::new("dataframe", "Structured Content", FRAME).method("load_files_structured"))
            .output(OutputDef::new("json", "Structured Content", &["JSON", "Data"]).method("load_files_json"))
            .output(OutputDef::new("path", "File Path", &["Message"]).method("load_files_path"))
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let mut paths: Vec<String> = Vec::new();
        for v in ctx.list("path") {
            for item in v.items() {
                if let Ok(s) = item.to_text() {
                    paths.extend(s.split('\n').map(|x| x.trim().to_owned()).filter(|x| !x.is_empty()));
                }
            }
        }
        for v in ctx.list("file_path") {
            for d in data_items(&v)? {
                if let Some(p) = d.data.get("file_path").or_else(|| d.data.get("path")).and_then(Value::as_str) {
                    paths.push(p.to_owned());
                } else if !d.get_text().trim().is_empty() {
                    paths.push(d.get_text().trim().to_owned());
                }
            }
        }
        if paths.is_empty() {
            return Err(ComponentError::build("Please upload a file or provide a server file path"));
        }
        let silent = bool_or(ctx, "silent_errors", false)?;
        let ignore_unsupported = bool_or(ctx, "ignore_unsupported_extensions", true)?;
        let mut loaded = Vec::new();
        for p in &paths {
            // `/api/v2/files` ids and user file names resolve through the host file store first
            let resolved = self.opts.resolve_user_path(ctx.user_id(), p).await?;
            match load_file(&resolved).await {
                Ok(l) => loaded.push(l),
                Err(e) => {
                    let unsupported = e.to_string().starts_with("Unsupported file type");
                    if silent || (unsupported && ignore_unsupported) {
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        if loaded.is_empty() {
            return Err(ComponentError::build("No files could be loaded"));
        }
        Ok(match output {
            "dataframe" => FlowValue::Table(Table::from_rows(loaded.into_iter().flat_map(|l| l.rows).collect())),
            "json" => {
                let mut vals: Vec<Value> = loaded.iter().map(|l| l.json.clone().unwrap_or_else(|| json!({"text": l.text, "file_path": l.path}))).collect();
                let v = if vals.len() == 1 { vals.remove(0) } else { Value::Array(vals) };
                FlowValue::Data(match v {
                    Value::Object(o) => Data::from_map(o),
                    other => Data::from_map([("data".to_owned(), other)].into_iter().collect()),
                })
            }
            "path" => message_value(loaded.iter().map(|l| l.path.clone()).collect::<Vec<_>>().join("\n")),
            _ => message_value(loaded.iter().map(|l| l.text.clone()).collect::<Vec<_>>().join(&text_or(ctx, "separator", "\n\n")?)),
        })
    }
}

/// `Directory`.
pub struct DirectoryComponent {
    opts: BuiltinOptions,
}

impl DirectoryComponent {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for DirectoryComponent {
    fn template(&self) -> ComponentTemplate {
        let mut types = InputSpec::new("types", "File Types", InputKind::Multiselect { options: TEXT_FILE_TYPES.iter().map(|s| (*s).to_owned()).collect() }).info("File types to load. Select one or more types or leave empty to load all supported types.");
        types.value = Some(json!([]));
        ComponentTemplate::new("Directory", "Directory", "files_and_knowledge")
            .description("Recursively load files from a directory.")
            .icon("folder")
            .input(InputSpec::message_text("path", "Path").value(json!(".")).info("Path to the directory to load files from. Defaults to current directory ('.')"))
            .input(types)
            .input(InputSpec::int("depth", "Depth").value(json!(0)).info("Depth to search for files (0 = unlimited)."))
            .input(InputSpec::bool("load_hidden", "Load Hidden").value(json!(false)).advanced().info("If true, hidden files will be loaded."))
            .input(InputSpec::bool("recursive", "Recursive").value(json!(true)).advanced().info("If true, the search will be recursive."))
            .input(InputSpec::bool("silent_errors", "Silent Errors").value(json!(false)).advanced())
            .input(InputSpec::int("max_concurrency", "Max Concurrency").value(json!(2)).advanced().info("Accepted for parity; files are read one after the other."))
            .input(InputSpec::bool("use_multithreading", "Use Multithreading").value(json!(false)).advanced().info("Accepted for parity."))
            .output(OutputDef::new("dataframe", "Loaded Files", FRAME).method("as_dataframe"))
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let root: PathBuf = self.opts.resolve_user_path(ctx.user_id(), &text_or(ctx, "path", ".")?).await?;
        let types: HashSet<String> = ctx.list("types").iter().filter_map(|v| v.to_text().ok()).flat_map(|s| s.split(',').map(|x| x.trim().trim_start_matches('.').to_ascii_lowercase()).collect::<Vec<_>>()).filter(|s| !s.is_empty()).collect();
        let depth = int_or(ctx, "depth", 0)?.max(0) as usize;
        let recursive = bool_or(ctx, "recursive", true)?;
        let silent = bool_or(ctx, "silent_errors", false)?;
        let load_hidden = bool_or(ctx, "load_hidden", false)?;
        let mut files: Vec<PathBuf> = Vec::new();
        let mut stack: Vec<(PathBuf, usize)> = vec![(root.clone(), 0)];
        while let Some((dir, level)) = stack.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(e) => e,
                Err(_) if silent => continue,
                Err(e) => return Err(ComponentError::build(format!("cannot read directory '{}': {e}", dir.display()))),
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') && !load_hidden {
                    continue;
                }
                let path = entry.path();
                // never follow links out of the tree
                let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
                if meta.is_dir() {
                    if recursive && (depth == 0 || level + 1 < depth) {
                        stack.push((path, level + 1));
                    }
                } else if meta.is_file() {
                    let ext = ext_of(&path);
                    let allowed = if types.is_empty() { TEXT_FILE_TYPES.contains(&ext.as_str()) } else { types.contains(&ext) };
                    if allowed {
                        files.push(path);
                    }
                }
            }
        }
        files.sort();
        let mut docs: Vec<Document> = Vec::new();
        for path in files {
            match tokio::fs::read(&path).await {
                Ok(bytes) => {
                    let mut d = Document::new(String::from_utf8_lossy(&bytes).into_owned());
                    d.metadata.insert("source".into(), json!(path.to_string_lossy()));
                    docs.push(d);
                }
                Err(_) if silent => {}
                Err(e) => return Err(ComponentError::build(format!("cannot read '{}': {e}", path.display()))),
            }
        }
        let rows = docs
            .into_iter()
            .map(|d| {
                let source = d.metadata.get("source").cloned().unwrap_or(Value::Null);
                [("text".to_owned(), json!(d.page_content)), ("file_path".to_owned(), source)].into_iter().collect()
            })
            .collect();
        Ok(FlowValue::Table(Table::from_rows(rows)))
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------------------------

pub(crate) fn host_is_private(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") || h.ends_with(".local") || h.ends_with(".internal") {
        return true;
    }
    match h.parse::<IpAddr>() {
        Ok(IpAddr::V4(a)) => a.is_loopback() || a.is_private() || a.is_link_local() || a.is_unspecified() || a.is_broadcast(),
        Ok(IpAddr::V6(a)) => a.is_loopback() || a.is_unspecified() || (a.segments()[0] & 0xfe00) == 0xfc00 || (a.segments()[0] & 0xffc0) == 0xfe80,
        Err(_) => false,
    }
}

fn check_url(opts: &BuiltinOptions, raw: &str) -> Result<Url, ComponentError> {
    let u = Url::parse(raw).map_err(|e| ComponentError::build(format!("Invalid URL '{raw}': {e}")))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(ComponentError::build(format!("Unsupported URL scheme '{}'", u.scheme())));
    }
    let host = u.host_str().ok_or_else(|| ComponentError::build("URL has no host"))?;
    if opts.network.block_private_hosts && host_is_private(host) {
        return Err(ComponentError::build(format!("Requests to private or local host '{host}' are blocked")));
    }
    Ok(u)
}

/// Send a request through the injected transport, following up to five redirects manually
/// (the production transport never follows them).
async fn send_http(opts: &BuiltinOptions, ctx: &ComponentContext, mut req: HttpRequest, follow: bool) -> Result<(HttpResponse, String), ComponentError> {
    let transport = opts.transport_or_default();
    for _hop in 0..=5 {
        let url = check_url(opts, &req.url)?;
        req.url = url.to_string();
        ctx.check_cancelled()?;
        let resp = tokio::select! {
            r = transport.send(req.clone()) => r.map_err(nx)?,
            () = ctx.cancelled() => return Err(ComponentError::Cancelled),
        };
        if follow && matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = resp.header("location") {
                let next = url.join(loc).map_err(|e| ComponentError::build(format!("Invalid redirect target: {e}")))?;
                if !matches!(resp.status, 307 | 308) {
                    req.method = Method::Get;
                    req.body = None;
                }
                req.url = next.to_string();
                continue;
            }
        }
        return Ok((resp, req.url));
    }
    Err(ComponentError::build("Too many redirects"))
}

fn headers_from_rows(v: Option<&FlowValue>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(v) = v else { return out };
    let rows = match v {
        FlowValue::Table(t) => t.rows.clone(),
        FlowValue::Json(Value::Array(a)) => a.iter().filter_map(|x| x.as_object().cloned()).collect(),
        FlowValue::List(l) => l.iter().filter_map(|x| x.to_data().ok().map(|d| d.data)).collect(),
        FlowValue::Data(d) => vec![d.data.clone()],
        FlowValue::Json(Value::Object(o)) => vec![o.clone()],
        _ => vec![],
    };
    for r in rows {
        match (r.get("key"), r.get("value")) {
            (Some(Value::String(k)), Some(val)) if !k.is_empty() => out.push((k.clone(), json_to_string(val))),
            _ => {
                if !r.is_empty() && !r.contains_key("key") {
                    out.extend(r.iter().map(|(k, v)| (k.clone(), json_to_string(v))));
                }
            }
        }
    }
    out
}

/// `URLComponent`.
pub struct UrlComponent {
    opts: BuiltinOptions,
}

impl UrlComponent {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

const MAX_PAGES: usize = 50;

fn extract_links(html: &str, base: &Url) -> Vec<Url> {
    let re = regex::Regex::new(r#"(?i)href\s*=\s*["']([^"'#]+)["']"#).expect("static regex");
    re.captures_iter(html).filter_map(|c| base.join(&c[1]).ok()).filter(|u| matches!(u.scheme(), "http" | "https")).collect()
}

#[async_trait]
impl Component for UrlComponent {
    fn template(&self) -> ComponentTemplate {
        let mut headers = InputSpec::table("headers", "Headers").advanced().info("The headers to send with the request");
        headers.value = Some(json!([{"key": "User-Agent", "value": "weftra/1.0"}]));
        ComponentTemplate::new("URLComponent", "URL", "data_source")
            .description("Fetch content from one or more web pages, following links recursively.")
            .icon("layout-template")
            .input(InputSpec::message_text("urls", "URLs").list().tool_mode().info("Enter one or more URLs. URLs without a scheme get https://."))
            .input(InputSpec::slider("max_depth", "Depth", 1.0, 5.0, 1.0).value(json!(1)).info("Controls how many 'clicks' away from the initial page the crawler will go."))
            .input(InputSpec::bool("prevent_outside", "Prevent Outside").value(json!(true)).advanced().info("If enabled, only crawls URLs within the same domain as the root URL."))
            .input(InputSpec::bool("use_async", "Use Async").value(json!(true)).advanced())
            .input(InputSpec::bool("follow_redirects", "Follow Redirects").value(json!(true)).advanced())
            .input(dropdown("format", "Output Format", &["Text", "HTML", "Markdown"], "Text").info("Output Format. Use 'Text' to extract the text from the HTML or 'HTML' for the raw HTML content."))
            .input(InputSpec::int("timeout", "Timeout").value(json!(30)).advanced().info("Timeout for the request in seconds."))
            .input(headers)
            .input(InputSpec::bool("filter_text_html", "Filter Text/HTML").value(json!(true)).advanced())
            .input(InputSpec::bool("continue_on_failure", "Continue on Failure").value(json!(true)).advanced())
            .input(InputSpec::bool("check_response_status", "Check Response Status").value(json!(false)).advanced())
            .input(InputSpec::bool("autoset_encoding", "Autoset Encoding").value(json!(true)).advanced())
            .output(OutputDef::new("page_results", "Extracted Pages", FRAME).method("fetch_content"))
            .output(OutputDef::new("raw_results", "Raw Content", &["Message"]).method("fetch_content_as_message").no_tool())
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let mut roots: Vec<String> = Vec::new();
        for v in ctx.list("urls") {
            for s in v.to_text()?.split(|c: char| c == ',' || c.is_whitespace()) {
                let s = s.trim();
                if !s.is_empty() {
                    roots.push(if s.contains("://") { s.to_owned() } else { format!("https://{s}") });
                }
            }
        }
        if roots.is_empty() {
            return Err(ComponentError::build("No URL provided"));
        }
        let depth = int_or(ctx, "max_depth", 1)?.clamp(1, 5) as usize;
        let prevent_outside = bool_or(ctx, "prevent_outside", true)?;
        let follow = bool_or(ctx, "follow_redirects", true)?;
        let format = opt(ctx, "format")?.unwrap_or_else(|| "Text".to_owned());
        let timeout = Duration::from_secs(int_or(ctx, "timeout", 30)?.max(1) as u64);
        let keep_going = bool_or(ctx, "continue_on_failure", true)?;
        let check_status = bool_or(ctx, "check_response_status", false)?;
        let filter_html = bool_or(ctx, "filter_text_html", true)?;
        let headers = headers_from_rows(ctx.input("headers"));

        let mut seen: HashSet<String> = HashSet::new();
        let mut frontier: Vec<(String, String)> = roots.iter().map(|r| (r.clone(), r.clone())).collect();
        let mut rows: Vec<Map<String, Value>> = Vec::new();
        for level in 1..=depth {
            let mut next: Vec<(String, String)> = Vec::new();
            for (url, root) in std::mem::take(&mut frontier) {
                if rows.len() >= MAX_PAGES || !seen.insert(url.clone()) {
                    continue;
                }
                let mut req = HttpRequest::get(url.clone()).timeout(Some(timeout));
                for (k, v) in &headers {
                    req = req.header(k.clone(), v.clone());
                }
                let fetched = async {
                    let (resp, final_url) = send_http(&self.opts, ctx, req, follow).await?;
                    if check_status && !resp.is_success() {
                        return Err(ComponentError::build(format!("HTTP {} for {final_url}", resp.status)));
                    }
                    let ctype = resp.header("content-type").unwrap_or_default().to_owned();
                    let body = resp.text().await.map_err(nx)?;
                    Ok::<_, ComponentError>((final_url, ctype, body))
                }
                .await;
                let (final_url, ctype, body) = match fetched {
                    Ok(x) => x,
                    Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
                    Err(e) if keep_going => {
                        ctx.log(output, json!({"url": url, "error": e.to_string()}));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let is_html = ctype.is_empty() || ctype.contains("html");
                if filter_html && !(is_html || ctype.contains("text/")) {
                    continue;
                }
                let (text, title) = if format == "HTML" || !is_html { (body.clone(), None) } else { strip_html(&body) };
                let mut m: Map<String, Value> = Map::new();
                m.insert("text".into(), json!(text));
                m.insert("source".into(), json!(final_url));
                if let Some(t) = title {
                    m.insert("title".into(), json!(t));
                }
                if !ctype.is_empty() {
                    m.insert("content_type".into(), json!(ctype));
                }
                rows.push(m);
                if level < depth && is_html {
                    if let (Ok(base), Ok(root_u)) = (Url::parse(&final_url), Url::parse(&root)) {
                        for l in extract_links(&body, &base) {
                            if prevent_outside && l.host_str() != root_u.host_str() {
                                continue;
                            }
                            next.push((l.to_string(), root.clone()));
                        }
                    }
                }
            }
            frontier = next;
        }
        if rows.is_empty() {
            return Err(ComponentError::build("No content could be fetched from the given URLs"));
        }
        if output == "raw_results" {
            return Ok(message_value(rows.iter().map(|r| r.get("text").map(json_to_string).unwrap_or_default()).collect::<Vec<_>>().join("\n\n")));
        }
        Ok(FlowValue::Table(Table::from_rows(rows)))
    }
}

/// Split a cURL command line into tokens (single and double quotes, backslash escapes, line continuations).
pub fn shell_split(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_tok = false;
    let mut quote: Option<char> = None;
    let mut chars = s.replace("\\\n", " ").chars().collect::<Vec<_>>().into_iter().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(n) = chars.next() {
                    if !matches!(n, '"' | '\\' | '$' | '`') {
                        cur.push('\\');
                    }
                    cur.push(n);
                }
            }
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_tok = true;
            }
            (None, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    in_tok = true;
                }
            }
            (None, c) if c.is_whitespace() => {
                if in_tok {
                    out.push(std::mem::take(&mut cur));
                    in_tok = false;
                }
            }
            (None, c) => {
                cur.push(c);
                in_tok = true;
            }
        }
    }
    if in_tok {
        out.push(cur);
    }
    out
}

struct ParsedCurl {
    method: Option<Method>,
    url: Option<String>,
    headers: Vec<(String, String)>,
    body: Option<String>,
}

fn parse_method(s: &str) -> Option<Method> {
    Some(match s.to_ascii_uppercase().as_str() {
        "GET" => Method::Get,
        "POST" => Method::Post,
        "PUT" => Method::Put,
        "PATCH" => Method::Patch,
        "DELETE" => Method::Delete,
        "HEAD" => Method::Head,
        _ => return None,
    })
}

fn parse_curl(cmd: &str) -> Result<ParsedCurl, ComponentError> {
    let toks = shell_split(cmd);
    let mut p = ParsedCurl { method: None, url: None, headers: vec![], body: None };
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        let take = |i: &mut usize| -> Result<String, ComponentError> {
            *i += 1;
            toks.get(*i).cloned().ok_or_else(|| ComponentError::build(format!("cURL option '{t}' needs a value")))
        };
        match t.as_str() {
            "curl" if i == 0 => {}
            "-X" | "--request" => p.method = parse_method(&take(&mut i)?),
            "-H" | "--header" => {
                let h = take(&mut i)?;
                if let Some((k, v)) = h.split_once(':') {
                    p.headers.push((k.trim().to_owned(), v.trim().to_owned()));
                }
            }
            "-d" | "--data" | "--data-raw" | "--data-binary" | "--data-ascii" => p.body = Some(take(&mut i)?),
            "--json" => {
                p.body = Some(take(&mut i)?);
                p.headers.push(("Content-Type".into(), "application/json".into()));
            }
            "--url" => p.url = Some(take(&mut i)?),
            "-u" | "--user" => {
                let u = take(&mut i)?;
                p.headers.push(("Authorization".into(), format!("Basic {}", b64(u.as_bytes()))));
            }
            "-L" | "--location" | "-s" | "--silent" | "-k" | "--insecure" | "-i" | "--include" | "-v" | "--verbose" | "--compressed" => {}
            other if other.starts_with('-') => {}
            other => p.url = Some(other.to_owned()),
        }
        i += 1;
    }
    if p.url.is_none() {
        return Err(ComponentError::build("The cURL command has no URL"));
    }
    Ok(p)
}

fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// `APIRequest` ("API Request"): a tool-capable HTTP client.
pub struct ApiRequest {
    opts: BuiltinOptions,
}

impl ApiRequest {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

#[async_trait]
impl Component for ApiRequest {
    fn template(&self) -> ComponentTemplate {
        let mut headers = InputSpec::table("headers", "Headers").advanced().with_input_types(&["Data", "JSON"]).info("The headers to send with the request as a dictionary.");
        headers.value = Some(json!([{"key": "User-Agent", "value": "weftra/1.0"}]));
        let mut body = InputSpec::table("body", "Body").advanced().with_input_types(&["Data", "JSON"]).info("The body to send with the request as a dictionary (for POST, PATCH, PUT).");
        body.value = Some(json!([]));
        ComponentTemplate::new("APIRequest", "API Request", "data_source")
            .description("Make HTTP requests using URL or cURL commands.")
            .icon("Globe")
            .input(InputSpec::message_text("url_input", "URL").info("Enter the URL for the API request."))
            .input(InputSpec::multiline("curl_input", "cURL").advanced().real_time_refresh().tool_mode().info("Paste a curl command to populate the fields."))
            .input(dropdown("method", "Method", &["GET", "POST", "PATCH", "PUT", "DELETE"], "GET").info("The HTTP method to use."))
            .input(InputSpec::new("mode", "Mode", InputKind::Tab { options: vec!["URL".into(), "cURL".into()] }).value(json!("URL")).info("Choose between using a URL or processing a cURL command."))
            .input(InputSpec::data("query_params", "Query Parameters").info("The query parameters to append to the URL."))
            .input(body)
            .input(headers)
            .input(InputSpec::int("timeout", "Timeout").value(json!(30)).info("The timeout to use for the request."))
            .input(InputSpec::bool("follow_redirects", "Follow Redirects").value(json!(false)).advanced())
            .input(InputSpec::bool("include_httpx_metadata", "Include HTTPx Metadata").value(json!(false)).advanced().info("Include response headers and status code in the output."))
            .output(OutputDef::new("data", "API Response", DATA).method("make_api_request"))
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let curl = opt(ctx, "curl_input")?;
        let use_curl = opt(ctx, "mode")?.as_deref() == Some("cURL") || (curl.is_some() && opt(ctx, "url_input")?.is_none());
        let (mut method, mut url, mut headers, mut raw_body) = (parse_method(&text_or(ctx, "method", "GET")?).unwrap_or(Method::Get), opt(ctx, "url_input")?, headers_from_rows(ctx.input("headers")), None::<String>);
        if use_curl {
            let p = parse_curl(&curl.ok_or_else(|| ComponentError::build("No cURL command provided"))?)?;
            url = p.url;
            headers = p.headers;
            raw_body = p.body;
            method = p.method.unwrap_or(if raw_body.is_some() { Method::Post } else { Method::Get });
        }
        let url = url.ok_or_else(|| ComponentError::build("URL is required"))?;
        let mut u = check_url(&self.opts, &if url.contains("://") { url.clone() } else { format!("https://{url}") })?;
        if let Some(q) = ctx.input("query_params") {
            let d = q.to_data()?;
            if !d.data.is_empty() {
                let mut pairs = u.query_pairs_mut();
                for (k, v) in &d.data {
                    pairs.append_pair(k, &json_to_string(v));
                }
            }
        }
        let mut req = HttpRequest::new(method, u.to_string()).timeout(Some(Duration::from_secs(int_or(ctx, "timeout", 30)?.max(1) as u64)));
        let mut has_ct = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
        if matches!(method, Method::Post | Method::Put | Method::Patch | Method::Delete) {
            if let Some(b) = raw_body {
                req = req.body(b.into_bytes());
            } else if let Some(v) = ctx.input("body") {
                let kv = headers_from_rows(Some(v));
                if !kv.is_empty() {
                    let obj: Map<String, Value> = kv.into_iter().map(|(k, v)| (k, serde_json::from_str(&v).unwrap_or(Value::String(v)))).collect();
                    req = req.body(serde_json::to_vec(&Value::Object(obj)).map_err(err)?);
                    if !has_ct {
                        headers.push(("Content-Type".into(), "application/json".into()));
                        has_ct = true;
                    }
                }
            }
        }
        let _ = has_ct;
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let (resp, final_url) = send_http(&self.opts, ctx, req, bool_or(ctx, "follow_redirects", false)?).await?;
        let status = resp.status;
        let resp_headers: Map<String, Value> = resp.headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), json!(v))).collect();
        let text = resp.text().await.map_err(nx)?;
        let result = serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text));
        let mut data = Map::new();
        data.insert("source".into(), json!(final_url));
        data.insert("result".into(), result);
        if bool_or(ctx, "include_httpx_metadata", false)? {
            data.insert("headers".into(), Value::Object(resp_headers));
            data.insert("status_code".into(), json!(status));
        }
        Ok(FlowValue::Data(Data::from_map(data)))
    }
}
