//! Markdown loader with YAML-style front matter stripped into metadata.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use nexura_core::{Document, Result};
use serde_json::Value;

use super::{read_text, DocumentLoader};

/// Split a leading `---` front-matter block from a Markdown document.
///
/// Only flat `key: value` lines are understood. Surrounding single or double quotes are removed
/// from values. Comment lines (starting with `#`), blank lines, and nested or list structures are
/// ignored. Returns the pairs in order and the body that follows the closing `---`. When there is
/// no complete block, the pairs are empty and the whole text is the body.
pub fn parse_front_matter(text: &str) -> (Vec<(String, String)>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return (Vec::new(), text);
    };
    if first.trim_end_matches(['\r', '\n']) != "---" {
        return (Vec::new(), text);
    }
    let mut consumed = first.len();
    let mut pairs = Vec::new();
    for line in lines {
        consumed += line.len();
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "---" {
            let body = text[consumed..].trim_start_matches(['\r', '\n']);
            return (pairs, body);
        }
        let content = trimmed.trim();
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = content.split_once(':') {
            let key = key.trim();
            if !key.is_empty() {
                pairs.push((key.to_string(), unquote(value.trim()).to_string()));
            }
        }
    }
    // No closing delimiter: treat the whole file as body.
    (Vec::new(), text)
}

fn unquote(value: &str) -> &str {
    let bytes = value.as_bytes();
    if value.len() >= 2 && (bytes[0] == b'"' || bytes[0] == b'\'') && bytes[value.len() - 1] == bytes[0] {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

/// Build a document from Markdown text: front-matter keys become metadata next to `source`.
pub(crate) fn markdown_document(text: &str, source: &str) -> Document {
    let (pairs, body) = parse_front_matter(text);
    let mut doc = Document::new(body.to_string()).with_metadata("source", Value::String(source.to_string()));
    for (key, value) in pairs {
        doc.metadata.insert(key, Value::String(value));
    }
    doc
}

/// Loads one Markdown file as a document. Front-matter fields become metadata.
#[derive(Debug, Clone)]
pub struct MarkdownLoader {
    path: PathBuf,
    lossy: bool,
}

impl MarkdownLoader {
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
}

#[async_trait]
impl DocumentLoader for MarkdownLoader {
    async fn load(&self) -> Result<Vec<Document>> {
        let text = read_text(&self.path, self.lossy).await?;
        Ok(vec![markdown_document(&text, &self.path.to_string_lossy())])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_pairs_and_body() {
        let text = "---\ntitle: \"Hello\"\nauthor: Ada\n# comment\n\ndate: 2024-01-02\n---\n\n# Body\ntext";
        let (pairs, body) = parse_front_matter(text);
        assert_eq!(
            pairs,
            vec![
                ("title".to_string(), "Hello".to_string()),
                ("author".to_string(), "Ada".to_string()),
                ("date".to_string(), "2024-01-02".to_string()),
            ]
        );
        assert_eq!(body, "# Body\ntext");
    }

    #[test]
    fn no_front_matter_keeps_whole_text() {
        let text = "# Title\n---\nnot front matter";
        let (pairs, body) = parse_front_matter(text);
        assert!(pairs.is_empty());
        assert_eq!(body, text);
    }

    #[test]
    fn unterminated_front_matter_is_body() {
        let text = "---\ntitle: x\nno end";
        let (pairs, body) = parse_front_matter(text);
        assert!(pairs.is_empty());
        assert_eq!(body, text);
    }

    #[test]
    fn crlf_front_matter() {
        let text = "---\r\ntitle: Win\r\n---\r\nbody\r\n";
        let (pairs, body) = parse_front_matter(text);
        assert_eq!(pairs, vec![("title".to_string(), "Win".to_string())]);
        assert_eq!(body, "body\r\n");
    }

    #[test]
    fn value_with_colon_keeps_remainder() {
        let (pairs, _) = parse_front_matter("---\nurl: https://x.y/z\n---\n");
        assert_eq!(pairs, vec![("url".to_string(), "https://x.y/z".to_string())]);
    }

    #[test]
    fn empty_front_matter_block() {
        let (pairs, body) = parse_front_matter("---\n---\nbody");
        assert!(pairs.is_empty());
        assert_eq!(body, "body");
    }

    #[test]
    fn document_has_source_and_metadata() {
        let doc = markdown_document("---\ntags: rust\n---\nHi", "post.md");
        assert_eq!(doc.page_content, "Hi");
        assert_eq!(doc.metadata["source"], "post.md");
        assert_eq!(doc.metadata["tags"], "rust");
    }

    #[test]
    fn unicode_front_matter() {
        let doc = markdown_document("---\n題名: 日本\n---\n本文", "a.md");
        assert_eq!(doc.metadata["題名"], "日本");
        assert_eq!(doc.page_content, "本文");
    }

    #[tokio::test]
    async fn loads_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.md");
        tokio::fs::write(&path, "---\ntitle: T\n---\n# Heading\nbody").await.unwrap();
        let docs = MarkdownLoader::new(&path).load().await.unwrap();
        assert_eq!(docs[0].metadata["title"], "T");
        assert_eq!(docs[0].page_content, "# Heading\nbody");
    }
}
