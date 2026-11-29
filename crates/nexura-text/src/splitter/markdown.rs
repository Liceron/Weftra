//! Markdown splitter that turns each section into a document tagged with its heading path.

use nexura_core::{Document, NexuraError, Result};
use serde_json::{Map, Value};

/// A line-level or aggregated chunk with the header metadata in effect for it.
struct Chunk {
    content: String,
    metadata: Map<String, Value>,
}

/// An open heading in the nesting stack.
struct Header {
    level: usize,
    name: String,
}

/// Splits Markdown by headings (LangChain `MarkdownHeaderTextSplitter`).
///
/// Each heading marker (for example `#` mapped to `"Header 1"`) starts a new section. Every
/// emitted document carries the text of the enclosing headings in its metadata, keyed by the
/// configured name. Heading lines are removed from the content unless
/// [`strip_headers`](Self::with_strip_headers) is turned off. Lines inside fenced code blocks
/// (` ``` ` or `~~~`) are never treated as headings.
///
/// Consecutive sections that end up with identical metadata are merged, as in LangChain.
#[derive(Debug, Clone)]
pub struct MarkdownHeaderTextSplitter {
    /// `(marker, metadata key)` pairs, longest marker first so `##` wins over `#`.
    headers: Vec<(String, String)>,
    strip_headers: bool,
}

impl MarkdownHeaderTextSplitter {
    /// Create a splitter for the given `(marker, metadata key)` pairs, e.g.
    /// `[("#", "Header 1"), ("##", "Header 2")]`.
    pub fn new(headers_to_split_on: &[(&str, &str)]) -> Result<Self> {
        if headers_to_split_on.is_empty() {
            return Err(NexuraError::validation("at least one header to split on is required"));
        }
        let mut headers = Vec::with_capacity(headers_to_split_on.len());
        for (marker, name) in headers_to_split_on {
            if marker.is_empty() || marker.contains('\n') || !marker.starts_with('#') {
                return Err(NexuraError::validation(format!(
                    "header marker '{marker}' must be non-empty, start with '#' and contain no newline"
                )));
            }
            if name.is_empty() {
                return Err(NexuraError::validation("header metadata key must not be empty"));
            }
            headers.push(((*marker).to_string(), (*name).to_string()));
        }
        headers.sort_by_key(|h| std::cmp::Reverse(h.0.len()));
        Ok(Self { headers, strip_headers: true })
    }

    /// Remove heading lines from the content (default: true).
    pub fn with_strip_headers(mut self, strip_headers: bool) -> Self {
        self.strip_headers = strip_headers;
        self
    }

    /// Split a Markdown string into documents with heading metadata.
    pub fn split_text(&self, text: &str) -> Vec<Document> {
        let chunks = self.collect_chunks(text);
        self.aggregate(chunks)
            .into_iter()
            .filter(|c| !c.content.is_empty())
            .map(|c| Document { id: None, page_content: c.content, metadata: c.metadata })
            .collect()
    }

    /// Split each document's content; the document's own metadata is kept and heading metadata
    /// is added on top of it.
    pub fn split_documents(&self, docs: &[Document]) -> Vec<Document> {
        let mut out = Vec::new();
        for doc in docs {
            for mut chunk in self.split_text(&doc.page_content) {
                let mut metadata = doc.metadata.clone();
                metadata.append(&mut chunk.metadata);
                chunk.metadata = metadata;
                out.push(chunk);
            }
        }
        out
    }

    fn level_of(marker: &str) -> usize {
        let hashes = marker.matches('#').count();
        if hashes > 0 { hashes } else { marker.len() }
    }

    fn collect_chunks(&self, text: &str) -> Vec<Chunk> {
        let mut out: Vec<Chunk> = Vec::new();
        let mut content: Vec<String> = Vec::new();
        let mut current_meta: Map<String, Value> = Map::new();
        let mut initial_meta: Map<String, Value> = Map::new();
        let mut stack: Vec<Header> = Vec::new();
        let mut in_code = false;
        let mut fence = "";

        let flush = |out: &mut Vec<Chunk>, content: &mut Vec<String>, meta: &Map<String, Value>| {
            if !content.is_empty() {
                out.push(Chunk { content: content.join("\n"), metadata: meta.clone() });
                content.clear();
            }
        };

        for raw in text.split('\n') {
            let stripped: String = raw.trim().chars().filter(|c| !c.is_control()).collect();

            if !in_code {
                if stripped.starts_with("```") && stripped.matches("```").count() == 1 {
                    in_code = true;
                    fence = "```";
                } else if stripped.starts_with("~~~") {
                    in_code = true;
                    fence = "~~~";
                }
            } else if stripped.starts_with(fence) {
                in_code = false;
                fence = "";
            }
            if in_code {
                content.push(stripped);
                continue;
            }

            let mut matched = false;
            for (marker, name) in &self.headers {
                let m = marker.len();
                let is_header = stripped.starts_with(marker.as_str())
                    && (stripped.len() == m || stripped[m..].starts_with(' '));
                if !is_header {
                    continue;
                }
                let level = Self::level_of(marker);
                while stack.last().is_some_and(|h| h.level >= level) {
                    if let Some(popped) = stack.pop() {
                        initial_meta.remove(&popped.name);
                    }
                }
                let title = stripped[m..].trim().to_string();
                stack.push(Header { level, name: name.clone() });
                initial_meta.insert(name.clone(), Value::String(title));
                flush(&mut out, &mut content, &current_meta);
                if !self.strip_headers {
                    content.push(stripped.clone());
                }
                matched = true;
                break;
            }
            if !matched {
                if !stripped.is_empty() {
                    content.push(stripped);
                } else {
                    flush(&mut out, &mut content, &current_meta);
                }
            }
            current_meta = initial_meta.clone();
        }
        flush(&mut out, &mut content, &current_meta);
        out
    }

    /// Merge neighbouring chunks that share metadata (joined by a Markdown hard break), and
    /// fold a heading line that was kept into the section that follows it.
    fn aggregate(&self, chunks: Vec<Chunk>) -> Vec<Chunk> {
        let mut agg: Vec<Chunk> = Vec::new();
        for chunk in chunks {
            if let Some(last) = agg.last_mut() {
                if last.metadata == chunk.metadata {
                    last.content.push_str("  \n");
                    last.content.push_str(&chunk.content);
                    continue;
                }
                let last_line_is_heading = last.content.rsplit('\n').next().is_some_and(|l| l.starts_with('#'));
                if !self.strip_headers
                    && last.metadata.len() < chunk.metadata.len()
                    && last_line_is_heading
                {
                    last.content.push_str("  \n");
                    last.content.push_str(&chunk.content);
                    last.metadata = chunk.metadata;
                    continue;
                }
            }
            agg.push(chunk);
        }
        agg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn splitter() -> MarkdownHeaderTextSplitter {
        MarkdownHeaderTextSplitter::new(&[("#", "Header 1"), ("##", "Header 2")]).unwrap()
    }

    fn meta(pairs: &[(&str, &str)]) -> Map<String, Value> {
        pairs.iter().map(|(k, v)| (k.to_string(), Value::String(v.to_string()))).collect()
    }

    #[test]
    fn splits_sections_with_nested_header_metadata() {
        let md = "# Title\nintro text\n## Section\nbody text\n";
        let docs = splitter().split_text(md);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].page_content, "intro text");
        assert_eq!(docs[0].metadata, meta(&[("Header 1", "Title")]));
        assert_eq!(docs[1].page_content, "body text");
        assert_eq!(docs[1].metadata, meta(&[("Header 1", "Title"), ("Header 2", "Section")]));
    }

    #[test]
    fn sibling_header_replaces_previous_level() {
        let md = "# A\n## One\nx\n## Two\ny\n# B\nz\n";
        let docs = splitter().split_text(md);
        let contents: Vec<&str> = docs.iter().map(|d| d.page_content.as_str()).collect();
        assert_eq!(contents, vec!["x", "y", "z"]);
        assert_eq!(docs[1].metadata, meta(&[("Header 1", "A"), ("Header 2", "Two")]));
        assert_eq!(docs[2].metadata, meta(&[("Header 1", "B")]));
    }

    #[test]
    fn strip_headers_false_keeps_heading_lines() {
        let md = "# Title\nintro\n";
        let docs = MarkdownHeaderTextSplitter::new(&[("#", "H1")]).unwrap().with_strip_headers(false).split_text(md);
        assert_eq!(docs.len(), 1);
        // Kept heading and body lines form one section, joined by a newline.
        assert_eq!(docs[0].page_content, "# Title\nintro");
        assert_eq!(docs[0].metadata, meta(&[("H1", "Title")]));
    }

    #[test]
    fn headers_inside_code_fences_are_ignored() {
        let md = "# Real\n```\n# not a header\n## also not\n```\nafter\n";
        let docs = splitter().split_text(md);
        assert_eq!(docs.len(), 1);
        assert!(docs[0].page_content.contains("# not a header"));
        assert!(docs[0].page_content.contains("after"));
        assert_eq!(docs[0].metadata, meta(&[("Header 1", "Real")]));
    }

    #[test]
    fn tilde_fences_are_respected() {
        let md = "# Real\n~~~\n## fake\n~~~\nend\n";
        let docs = splitter().split_text(md);
        assert_eq!(docs.len(), 1);
        assert!(!docs[0].metadata.contains_key("Header 2"));
    }

    #[test]
    fn longer_marker_wins_over_prefix() {
        // "##" must not be read as "#" followed by "# Section".
        let md = "## Only level two\nbody\n";
        let docs = splitter().split_text(md);
        assert_eq!(docs[0].metadata, meta(&[("Header 2", "Only level two")]));
    }

    #[test]
    fn hash_without_space_is_not_a_header() {
        let docs = splitter().split_text("#hashtag line\nmore\n");
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].page_content, "#hashtag line\nmore");
        assert!(docs[0].metadata.is_empty());
    }

    #[test]
    fn empty_input_and_heading_only_input() {
        assert!(splitter().split_text("").is_empty());
        assert!(splitter().split_text("# Only heading\n").is_empty());
    }

    #[test]
    fn unicode_headings_and_content() {
        let docs = splitter().split_text("# 見出し\n本文です\n");
        assert_eq!(docs[0].metadata, meta(&[("Header 1", "見出し")]));
        assert_eq!(docs[0].page_content, "本文です");
    }

    #[test]
    fn kept_headings_fold_into_the_following_section() {
        let docs = MarkdownHeaderTextSplitter::new(&[("#", "H1"), ("##", "H2")])
            .unwrap()
            .with_strip_headers(false)
            .split_text("# A\n## B\ntext");
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].page_content, "# A  \n## B\ntext");
        assert_eq!(docs[0].metadata, meta(&[("H1", "A"), ("H2", "B")]));
    }

    #[test]
    fn same_metadata_sections_are_merged() {
        let md = "# A\npara one\n\npara two\n";
        let docs = splitter().split_text(md);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].page_content, "para one  \npara two");
    }

    #[test]
    fn split_documents_keeps_source_metadata() {
        let src = Document::new("# T\nbody").with_metadata("source", "doc.md".into());
        let out = splitter().split_documents(&[src]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].metadata["source"], "doc.md");
        assert_eq!(out[0].metadata["Header 1"], "T");
    }

    #[test]
    fn invalid_configuration_is_rejected() {
        assert!(MarkdownHeaderTextSplitter::new(&[]).is_err());
        assert!(MarkdownHeaderTextSplitter::new(&[("x", "H")]).is_err());
        assert!(MarkdownHeaderTextSplitter::new(&[("#", "")]).is_err());
    }
}
