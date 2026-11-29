//! JSON and JSON Lines loaders with a small jq-style path selector.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use nexura_core::{Document, NexuraError, Result};
use serde_json::{Map, Value};

use super::{read_text, DocumentLoader};

/// One step of a [`JsonPath`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonPathSegment {
    /// `.name` or `["name"]`: an object member.
    Key(String),
    /// `[n]`: an array element.
    Index(usize),
    /// `[]`: every element of an array, or every value of an object.
    Iterate,
}

/// A jq-lite selector such as `.items[].text`.
///
/// Syntax: a leading `.`, then any mix of `.name`, `[]`, `[n]` and `["name"]`. `.` alone selects
/// the whole document. Selection rules:
///
/// * A missing object key or out-of-range index selects nothing for that branch, so
///   heterogeneous records are skipped rather than failing the load.
/// * `null` values select nothing.
/// * Reading a key or index from a string, number or boolean, or iterating one, is an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonPath {
    segments: Vec<JsonPathSegment>,
}

impl JsonPath {
    /// Parse a selector expression.
    pub fn parse(expr: &str) -> Result<Self> {
        let expr = expr.trim();
        if !expr.starts_with('.') {
            return Err(NexuraError::validation(format!("JSON path '{expr}' must start with '.'")));
        }
        if expr == "." {
            return Ok(Self { segments: Vec::new() });
        }
        let chars: Vec<char> = expr.chars().collect();
        let mut segments = Vec::new();
        let mut i = 0usize;
        while i < chars.len() {
            match chars[i] {
                '.' => {
                    i += 1;
                    if i < chars.len() && chars[i] == '[' {
                        continue;
                    }
                    let start = i;
                    while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                        i += 1;
                    }
                    if i == start {
                        return Err(NexuraError::validation(format!(
                            "expected a key after '.' in JSON path '{expr}'"
                        )));
                    }
                    segments.push(JsonPathSegment::Key(chars[start..i].iter().collect()));
                }
                '[' => {
                    let close = chars[i..]
                        .iter()
                        .position(|&c| c == ']')
                        .map(|p| p + i)
                        .ok_or_else(|| NexuraError::validation(format!("unclosed '[' in JSON path '{expr}'")))?;
                    let inner: String = chars[i + 1..close].iter().collect();
                    let segment = if inner.is_empty() {
                        JsonPathSegment::Iterate
                    } else if inner.chars().all(|c| c.is_ascii_digit()) {
                        let index = inner.parse::<usize>().map_err(|_| {
                            NexuraError::validation(format!("array index '{inner}' is too large"))
                        })?;
                        JsonPathSegment::Index(index)
                    } else if inner.len() >= 2 && inner.starts_with('"') && inner.ends_with('"') {
                        JsonPathSegment::Key(inner[1..inner.len() - 1].to_string())
                    } else {
                        return Err(NexuraError::validation(format!(
                            "unsupported bracket '[{inner}]' in JSON path '{expr}'"
                        )));
                    };
                    segments.push(segment);
                    i = close + 1;
                }
                other => {
                    return Err(NexuraError::validation(format!(
                        "unexpected '{other}' in JSON path '{expr}'"
                    )));
                }
            }
        }
        Ok(Self { segments })
    }

    /// The parsed steps.
    pub fn segments(&self) -> &[JsonPathSegment] {
        &self.segments
    }

    /// Select every value matched by this path, in document order.
    pub fn select<'a>(&self, root: &'a Value) -> Result<Vec<&'a Value>> {
        let mut current: Vec<&'a Value> = vec![root];
        for segment in &self.segments {
            let mut next: Vec<&'a Value> = Vec::new();
            for value in current {
                match (segment, value) {
                    (_, Value::Null) => {}
                    (JsonPathSegment::Key(k), Value::Object(map)) => {
                        if let Some(v) = map.get(k) {
                            next.push(v);
                        }
                    }
                    (JsonPathSegment::Index(i), Value::Array(items)) => {
                        if let Some(v) = items.get(*i) {
                            next.push(v);
                        }
                    }
                    (JsonPathSegment::Iterate, Value::Array(items)) => next.extend(items.iter()),
                    (JsonPathSegment::Iterate, Value::Object(map)) => next.extend(map.values()),
                    (segment, other) => {
                        return Err(NexuraError::validation(format!(
                            "cannot apply {} to a JSON {} value",
                            describe(segment),
                            type_name(other)
                        )));
                    }
                }
            }
            current = next;
        }
        Ok(current)
    }
}

fn describe(segment: &JsonPathSegment) -> String {
    match segment {
        JsonPathSegment::Key(k) => format!("key '{k}'"),
        JsonPathSegment::Index(i) => format!("index [{i}]"),
        JsonPathSegment::Iterate => "[]".to_string(),
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Content of a selected value: strings are used as-is, other JSON is serialized. With a
/// content key, the value is read from that member of an object; `None` means the element has
/// no such member and is skipped.
fn content_of(value: &Value, content_key: Option<&str>) -> Option<String> {
    let target = match content_key {
        None => value,
        Some(key) => match value {
            Value::Object(map) => map.get(key)?,
            _ => return None,
        },
    };
    Some(match target {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

fn build_documents(
    values: Vec<&Value>,
    content_key: Option<&str>,
    source: &str,
    extra: impl Fn(usize) -> Map<String, Value>,
) -> Vec<Document> {
    let mut docs = Vec::new();
    for value in values {
        if let Some(content) = content_of(value, content_key) {
            let mut metadata = extra(docs.len());
            metadata.insert("source".to_string(), Value::String(source.to_string()));
            docs.push(Document { id: None, page_content: content, metadata });
        }
    }
    docs
}

/// Loads a JSON document: the selector picks values, one document per value.
#[derive(Debug, Clone)]
pub struct JsonLoader {
    path: PathBuf,
    jq: JsonPath,
    content_key: Option<String>,
    lossy: bool,
}

impl JsonLoader {
    /// Load `path`, selecting the whole document (`.`) by default.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            jq: JsonPath::parse(".").expect("'.' is a valid path"),
            content_key: None,
            lossy: false,
        }
    }

    /// Select values with a path such as `.items[].text`.
    pub fn with_jq_path(mut self, expr: &str) -> Result<Self> {
        self.jq = JsonPath::parse(expr)?;
        Ok(self)
    }

    /// Read the content from this member of each selected object (for example `"text"`).
    pub fn with_content_key(mut self, key: impl Into<String>) -> Self {
        self.content_key = Some(key.into());
        self
    }

    /// Replace invalid UTF-8 instead of failing (default: false).
    pub fn with_lossy(mut self, lossy: bool) -> Self {
        self.lossy = lossy;
        self
    }

    /// Build documents from JSON text. Metadata: `source` and `seq_num` (0-based).
    pub fn documents_from_str(&self, text: &str, source: &str) -> Result<Vec<Document>> {
        let root: Value = serde_json::from_str(text)
            .map_err(|e| NexuraError::validation(format!("invalid JSON in {source}: {e}")))?;
        let values = self.jq.select(&root)?;
        Ok(build_documents(values, self.content_key.as_deref(), source, |seq| {
            let mut m = Map::new();
            m.insert("seq_num".to_string(), Value::from(seq));
            m
        }))
    }
}

#[async_trait]
impl DocumentLoader for JsonLoader {
    async fn load(&self) -> Result<Vec<Document>> {
        let text = read_text(&self.path, self.lossy).await?;
        self.documents_from_str(&text, &display(&self.path))
    }
}

/// Loads JSON Lines (one JSON value per line): the selector applies to each line.
///
/// Metadata: `source`, `seq_num` (0-based document index) and `line` (1-based line number).
/// Blank lines are skipped.
#[derive(Debug, Clone)]
pub struct JsonLinesLoader {
    path: PathBuf,
    jq: JsonPath,
    content_key: Option<String>,
    lossy: bool,
}

impl JsonLinesLoader {
    /// Load `path`, selecting each whole line by default.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            jq: JsonPath::parse(".").expect("'.' is a valid path"),
            content_key: None,
            lossy: false,
        }
    }

    /// Select values from each line with a path such as `.text`.
    pub fn with_jq_path(mut self, expr: &str) -> Result<Self> {
        self.jq = JsonPath::parse(expr)?;
        Ok(self)
    }

    /// Read the content from this member of each selected object.
    pub fn with_content_key(mut self, key: impl Into<String>) -> Self {
        self.content_key = Some(key.into());
        self
    }

    /// Replace invalid UTF-8 instead of failing (default: false).
    pub fn with_lossy(mut self, lossy: bool) -> Self {
        self.lossy = lossy;
        self
    }

    /// Build documents from JSON Lines text.
    pub fn documents_from_str(&self, text: &str, source: &str) -> Result<Vec<Document>> {
        let mut docs = Vec::new();
        for (line_index, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let root: Value = serde_json::from_str(line).map_err(|e| {
                NexuraError::validation(format!("invalid JSON on line {} of {source}: {e}", line_index + 1))
            })?;
            let values = self.jq.select(&root)?;
            let line_no = line_index + 1;
            for value in values {
                if let Some(content) = content_of(value, self.content_key.as_deref()) {
                    let mut metadata = Map::new();
                    metadata.insert("source".to_string(), Value::String(source.to_string()));
                    metadata.insert("seq_num".to_string(), Value::from(docs.len()));
                    metadata.insert("line".to_string(), Value::from(line_no));
                    docs.push(Document { id: None, page_content: content, metadata });
                }
            }
        }
        Ok(docs)
    }
}

#[async_trait]
impl DocumentLoader for JsonLinesLoader {
    async fn load(&self) -> Result<Vec<Document>> {
        let text = read_text(&self.path, self.lossy).await?;
        self.documents_from_str(&text, &display(&self.path))
    }
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_mixed_path_segments() {
        let p = JsonPath::parse(".items[].text").unwrap();
        assert_eq!(
            p.segments(),
            &[
                JsonPathSegment::Key("items".into()),
                JsonPathSegment::Iterate,
                JsonPathSegment::Key("text".into()),
            ]
        );
        assert_eq!(JsonPath::parse(".a[0][\"b c\"]").unwrap().segments().len(), 3);
        assert!(JsonPath::parse(".").unwrap().segments().is_empty());
        assert_eq!(JsonPath::parse(".[2]").unwrap().segments(), &[JsonPathSegment::Index(2)]);
    }

    #[test]
    fn rejects_malformed_paths() {
        assert!(JsonPath::parse("items").is_err());
        assert!(JsonPath::parse(".a..b").is_err());
        assert!(JsonPath::parse(".a[").is_err());
        assert!(JsonPath::parse(".a[x]").is_err());
        assert!(JsonPath::parse(".a-b").is_err());
        assert!(JsonPath::parse(".a.").is_err());
    }

    #[test]
    fn selects_nested_values_and_iterates() {
        let doc = json!({"items": [{"text": "a"}, {"text": "b"}]});
        let p = JsonPath::parse(".items[].text").unwrap();
        let vals: Vec<&str> = p.select(&doc).unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(vals, vec!["a", "b"]);
    }

    #[test]
    fn index_and_root_selection() {
        let doc = json!([10, 20, 30]);
        assert_eq!(JsonPath::parse(".[1]").unwrap().select(&doc).unwrap(), vec![&json!(20)]);
        assert_eq!(JsonPath::parse(".").unwrap().select(&doc).unwrap(), vec![&doc]);
        assert!(JsonPath::parse(".[9]").unwrap().select(&doc).unwrap().is_empty());
    }

    #[test]
    fn missing_keys_and_nulls_select_nothing() {
        let doc = json!({"items": [{"text": "a"}, {"other": 1}, null]});
        let p = JsonPath::parse(".items[].text").unwrap();
        assert_eq!(p.select(&doc).unwrap().len(), 1);
    }

    #[test]
    fn type_mismatch_is_an_error() {
        let doc = json!({"s": "str"});
        assert!(JsonPath::parse(".s.x").unwrap().select(&doc).is_err());
        assert!(JsonPath::parse(".s[]").unwrap().select(&doc).is_err());
        let arr = json!([1]);
        assert!(JsonPath::parse(".x").unwrap().select(&arr).is_err());
    }

    #[test]
    fn quoted_bracket_key_with_unicode() {
        let doc = json!({"名前 x": 5});
        assert_eq!(JsonPath::parse(".[\"名前 x\"]").unwrap().select(&doc).unwrap(), vec![&json!(5)]);
    }

    #[test]
    fn json_loader_one_document_per_selected_string() {
        let text = r#"{"items": [{"text": "first"}, {"text": "second"}]}"#;
        let loader = JsonLoader::new("x.json").with_jq_path(".items[].text").unwrap();
        let docs = loader.documents_from_str(text, "x.json").unwrap();
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[1].page_content, "second");
        assert_eq!(docs[1].metadata["seq_num"], 1);
        assert_eq!(docs[1].metadata["source"], "x.json");
    }

    #[test]
    fn json_loader_content_key_selects_member_of_objects() {
        let text = r#"{"items": [{"id": 1, "body": "hello"}, {"id": 2}]}"#;
        let loader = JsonLoader::new("x").with_jq_path(".items[]").unwrap().with_content_key("body");
        let docs = loader.documents_from_str(text, "s").unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].page_content, "hello");
    }

    #[test]
    fn json_loader_serializes_non_string_content() {
        let loader = JsonLoader::new("x").with_jq_path(".nums[]").unwrap();
        let docs = loader.documents_from_str(r#"{"nums": [1, {"a": true}]}"#, "s").unwrap();
        assert_eq!(docs[0].page_content, "1");
        assert_eq!(docs[1].page_content, "{\"a\":true}");
        // Selecting the array itself yields one document with the serialized array.
        let whole = JsonLoader::new("x").with_jq_path(".nums").unwrap();
        let docs = whole.documents_from_str(r#"{"nums": [1, 2]}"#, "s").unwrap();
        assert_eq!(docs[0].page_content, "[1,2]");
    }

    #[test]
    fn json_loader_default_selects_whole_document() {
        let docs = JsonLoader::new("x").documents_from_str(r#"{"a":1}"#, "s").unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].page_content, r#"{"a":1}"#);
    }

    #[test]
    fn json_loader_invalid_json_is_validation_error() {
        let err = JsonLoader::new("x").documents_from_str("{bad", "s").unwrap_err();
        assert_eq!(err.code(), "VALIDATION_ERROR");
    }

    #[test]
    fn json_lines_loader_reads_each_line() {
        let text = "{\"text\": \"one\"}\n\n{\"text\": \"two\"}\n";
        let loader = JsonLinesLoader::new("x").with_jq_path(".text").unwrap();
        let docs = loader.documents_from_str(text, "log.jsonl").unwrap();
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].page_content, "one");
        assert_eq!(docs[1].metadata["line"], 3);
        assert_eq!(docs[1].metadata["seq_num"], 1);
    }

    #[test]
    fn json_lines_loader_with_content_key() {
        let text = "{\"q\": \"x\", \"a\": \"y\"}\n";
        let loader = JsonLinesLoader::new("x").with_content_key("a");
        let docs = loader.documents_from_str(text, "s").unwrap();
        assert_eq!(docs[0].page_content, "y");
    }

    #[test]
    fn json_lines_reports_bad_line_number() {
        let err = JsonLinesLoader::new("x").documents_from_str("{}\n{oops\n", "s").unwrap_err();
        assert!(err.to_string().contains("line 2"));
    }

    #[test]
    fn unicode_content() {
        let docs = JsonLinesLoader::new("x").documents_from_str("\"日本語\"\n", "s").unwrap();
        assert_eq!(docs[0].page_content, "日本語");
    }

    #[tokio::test]
    async fn loads_json_and_jsonl_files() {
        let dir = tempfile::tempdir().unwrap();
        let jpath = dir.path().join("d.json");
        tokio::fs::write(&jpath, r#"{"items":[{"text":"hi"}]}"#).await.unwrap();
        let docs = JsonLoader::new(&jpath).with_jq_path(".items[].text").unwrap().load().await.unwrap();
        assert_eq!(docs[0].page_content, "hi");

        let lpath = dir.path().join("d.jsonl");
        tokio::fs::write(&lpath, "{\"t\":\"a\"}\n{\"t\":\"b\"}\n").await.unwrap();
        let docs = JsonLinesLoader::new(&lpath).with_jq_path(".t").unwrap().load().await.unwrap();
        assert_eq!(docs.len(), 2);
        assert!(docs[0].metadata["source"].as_str().unwrap().ends_with("d.jsonl"));
    }
}
