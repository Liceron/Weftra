//! HTML to plain text: a small hand-written tokenizer, no DOM and no external parser.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use nexura_core::{Document, Result};
use serde_json::Value;

use super::{read_text, DocumentLoader};

/// Elements whose content is never shown as text.
const SKIPPED: &[&str] = &["script", "style", "template"];

/// Elements that start a new line.
const BLOCK: &[&str] = &[
    "address", "article", "aside", "blockquote", "br", "dd", "details", "dialog", "div", "dl", "dt", "fieldset",
    "figcaption", "figure", "footer", "form", "h1", "h2", "h3", "h4", "h5", "h6", "header", "hr", "li", "main", "nav",
    "ol", "option", "p", "pre", "section", "summary", "table", "tbody", "tfoot", "thead", "tr", "ul",
];

/// Strip markup from HTML and return `(text, title)`.
///
/// * Tags are removed. Block-level elements become line breaks, and table cells become spaces.
/// * `<script>`, `<style>` and `<template>` contents and HTML comments are dropped.
/// * The `<title>` text is returned separately and not repeated in the body.
/// * Entities `&amp; &lt; &gt; &quot; &apos; &nbsp;` and numeric `&#NN;` / `&#xHH;` are decoded.
///   Unknown entities are kept literally.
/// * Whitespace runs collapse to one space within a line, and blank lines are removed, so block
///   elements are separated by single newlines.
///
/// This is text extraction, not a layout engine. Content of `<pre>` is not kept verbatim.
pub fn strip_html(html: &str) -> (String, Option<String>) {
    let chars: Vec<char> = html.chars().collect();
    let lower: Vec<char> = chars.iter().map(|c| c.to_ascii_lowercase()).collect();
    let n = chars.len();
    let mut out = String::with_capacity(html.len());
    let mut title: Option<String> = None;
    let mut i = 0usize;

    while i < n {
        let c = chars[i];
        if c == '<' {
            if starts_with(&lower, i, "<!--") {
                i = find_seq(&lower, i + 4, "-->").map_or(n, |p| p + 3);
                continue;
            }
            if matches!(chars.get(i + 1), Some('!') | Some('?')) {
                i = find_char(&chars, i, '>').map_or(n, |p| p + 1);
                continue;
            }
            if let Some(end) = find_char(&chars, i + 1, '>') {
                let inner: String = chars[i + 1..end].iter().collect();
                let closing = inner.starts_with('/');
                let name: String = inner
                    .trim_start_matches('/')
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                let starts_like_tag = inner.trim_start_matches('/').chars().next().is_some_and(|c| c.is_ascii_alphabetic());
                if starts_like_tag && !name.is_empty() {
                    i = end + 1;
                    if !closing && SKIPPED.contains(&name.as_str()) {
                        i = skip_element(&lower, i, &name);
                        continue;
                    }
                    if !closing && name == "title" {
                        let close = find_seq(&lower, i, "</title").unwrap_or(n);
                        let raw: String = chars[i..close].iter().collect();
                        title = Some(normalize(&strip_html(&raw).0).replace('\n', " ").trim().to_string());
                        i = find_char(&chars, close, '>').map_or(n, |p| p + 1);
                        continue;
                    }
                    if BLOCK.contains(&name.as_str()) {
                        out.push('\n');
                    } else if name == "td" || name == "th" {
                        out.push(' ');
                    }
                    continue;
                }
            }
            // A '<' that does not start a tag is ordinary text.
            out.push('<');
            i += 1;
            continue;
        }
        if c == '&' {
            if let Some((decoded, len)) = decode_entity(&chars, i) {
                out.push_str(&decoded);
                i += len;
                continue;
            }
        }
        out.push(if c.is_whitespace() { ' ' } else { c });
        i += 1;
    }
    (normalize(&out), title)
}

fn starts_with(hay: &[char], at: usize, needle: &str) -> bool {
    for (offset, nc) in needle.chars().enumerate() {
        if hay.get(at + offset) != Some(&nc) {
            return false;
        }
    }
    true
}

fn find_char(hay: &[char], from: usize, target: char) -> Option<usize> {
    (from..hay.len()).find(|&j| hay[j] == target)
}

fn find_seq(hay: &[char], from: usize, needle: &str) -> Option<usize> {
    (from..hay.len()).find(|&j| starts_with(hay, j, needle))
}

/// Index just past the closing tag of `name`, or the end of input when it is missing.
fn skip_element(lower: &[char], from: usize, name: &str) -> usize {
    let needle = format!("</{name}");
    let mut j = from;
    while let Some(p) = find_seq(lower, j, &needle) {
        // The closing tag must be followed by '>' or whitespace, so "</scriptx" is not a match.
        let after = lower.get(p + needle.len());
        if after.is_none_or(|c| *c == '>' || c.is_whitespace() || *c == '/') {
            return find_char(lower, p, '>').map_or(lower.len(), |e| e + 1);
        }
        j = p + 1;
    }
    lower.len()
}

/// Decode an entity starting at `i` (which holds `&`). Returns the text and the number of
/// characters consumed.
fn decode_entity(chars: &[char], i: usize) -> Option<(String, usize)> {
    let limit = (i + 12).min(chars.len());
    let semi = (i + 1..limit).find(|&j| chars[j] == ';')?;
    let name: String = chars[i + 1..semi].iter().collect();
    let len = semi + 1 - i;
    let decoded = match name.as_str() {
        "amp" => "&".to_string(),
        "lt" => "<".to_string(),
        "gt" => ">".to_string(),
        "quot" => "\"".to_string(),
        "apos" => "'".to_string(),
        "nbsp" => " ".to_string(),
        _ => {
            let code = if let Some(hex) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                name.strip_prefix('#')?.parse::<u32>().ok()?
            };
            char::from_u32(code)?.to_string()
        }
    };
    Some((decoded, len))
}

/// Collapse whitespace inside each line and drop lines that end up empty.
fn normalize(text: &str) -> String {
    text.split('\n')
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Loads an HTML file as text. The `<title>` (when present) goes into `title` metadata.
#[derive(Debug, Clone)]
pub struct HtmlTextLoader {
    path: PathBuf,
    lossy: bool,
}

impl HtmlTextLoader {
    /// Load `path` with strict UTF-8 decoding.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), lossy: false }
    }

    /// Replace invalid UTF-8 instead of failing (default: false).
    pub fn with_lossy(mut self, lossy: bool) -> Self {
        self.lossy = lossy;
        self
    }

    /// The file this loader reads.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Build a document from HTML text.
    pub fn document_from_str(html: &str, source: &str) -> Document {
        let (text, title) = strip_html(html);
        let mut doc = Document::new(text).with_metadata("source", Value::String(source.to_string()));
        if let Some(title) = title.filter(|t| !t.is_empty()) {
            doc.metadata.insert("title".to_string(), Value::String(title));
        }
        doc
    }
}

#[async_trait]
impl DocumentLoader for HtmlTextLoader {
    async fn load(&self) -> Result<Vec<Document>> {
        let html = read_text(&self.path, self.lossy).await?;
        Ok(vec![Self::document_from_str(&html, &self.path.to_string_lossy())])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(html: &str) -> String {
        strip_html(html).0
    }

    #[test]
    fn strips_simple_tags() {
        assert_eq!(text("<p>Hello <b>bold</b> world</p>"), "Hello bold world");
    }

    #[test]
    fn block_elements_become_lines() {
        assert_eq!(text("<div>one</div><div>two</div>"), "one\ntwo");
        assert_eq!(text("a<br>b<br/>c"), "a\nb\nc");
        assert_eq!(text("<ul><li>x</li><li>y</li></ul>"), "x\ny");
    }

    #[test]
    fn script_and_style_contents_are_dropped() {
        let html = "<style>p{color:red}</style><p>keep</p><script>var a = '<b>no</b>';</script>tail";
        assert_eq!(text(html), "keep\ntail");
    }

    #[test]
    fn script_tag_is_case_insensitive() {
        assert_eq!(text("<SCRIPT>x()</SCRIPT>visible"), "visible");
    }

    #[test]
    fn comments_are_dropped() {
        assert_eq!(text("a<!-- hidden <p>x</p> -->b"), "ab");
        assert_eq!(text("<!DOCTYPE html>hi"), "hi");
    }

    #[test]
    fn named_and_numeric_entities() {
        assert_eq!(text("&amp; &lt;tag&gt; &quot;q&quot; &apos;a&apos;"), "& <tag> \"q\" 'a'");
        assert_eq!(text("&#65;&#x42;&#X43;"), "ABC");
        assert_eq!(text("a&nbsp;b"), "a b");
    }

    #[test]
    fn unknown_entities_stay_literal() {
        assert_eq!(text("AT&T &unknown; & alone"), "AT&T &unknown; & alone");
        assert_eq!(text("&#xZZ;"), "&#xZZ;");
    }

    #[test]
    fn entity_decoding_does_not_create_tags() {
        assert_eq!(text("&lt;script&gt;alert(1)&lt;/script&gt;"), "<script>alert(1)</script>");
    }

    #[test]
    fn title_is_extracted_and_not_repeated() {
        let (body, title) = strip_html("<html><head><title> My  Page </title></head><body>Body</body></html>");
        assert_eq!(title.as_deref(), Some("My Page"));
        assert_eq!(body, "Body");
    }

    #[test]
    fn whitespace_collapses_and_blank_lines_removed() {
        let html = "<p>  lots\n\t of   space </p>\n\n\n<p>next</p>";
        assert_eq!(text(html), "lots of space\nnext");
    }

    #[test]
    fn table_cells_are_separated_by_spaces() {
        assert_eq!(text("<table><tr><td>a</td><td>b</td></tr><tr><td>c</td></tr></table>"), "a b\nc");
    }

    #[test]
    fn stray_angle_brackets_are_text() {
        assert_eq!(text("1 < 2 and 3 > 2"), "1 < 2 and 3 > 2");
        assert_eq!(text("x <"), "x <");
    }

    #[test]
    fn unclosed_tag_does_not_panic() {
        assert_eq!(text("start <div no end"), "start <div no end");
        assert_eq!(text("<script>never closed"), "");
    }

    #[test]
    fn unicode_text_and_tags() {
        assert_eq!(text("<p>日本語 &amp; <em>émoji 🎉</em></p>"), "日本語 & émoji 🎉");
    }

    #[test]
    fn document_has_source_and_title_metadata() {
        let doc = HtmlTextLoader::document_from_str("<title>T</title><p>x</p>", "page.html");
        assert_eq!(doc.page_content, "x");
        assert_eq!(doc.metadata["source"], "page.html");
        assert_eq!(doc.metadata["title"], "T");
        let no_title = HtmlTextLoader::document_from_str("<p>x</p>", "p.html");
        assert!(!no_title.metadata.contains_key("title"));
    }

    #[tokio::test]
    async fn loads_html_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.html");
        tokio::fs::write(&path, "<!doctype html><title>Home</title><h1>Welcome</h1><script>x</script>")
            .await
            .unwrap();
        let docs = HtmlTextLoader::new(&path).load().await.unwrap();
        assert_eq!(docs[0].page_content, "Welcome");
        assert_eq!(docs[0].metadata["title"], "Home");
    }
}
