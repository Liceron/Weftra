//! Offset-exact chunkers (ports of the Nexura Python `knowledge/chunks` module).
//!
//! All offsets are in Unicode code points (`char` indices), never bytes, and every chunk
//! satisfies `text.chars()[start_char..end_char] == chunk.text`.

use std::sync::Arc;

use nexura_core::canonical::{canonical_json, sha256_hex};
use nexura_core::{NexuraError, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::tokens::{HeuristicTokenEstimator, TokenEstimator};

/// A bounded segment of a document with exact source offsets and page citations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextChunk {
    /// Deterministic, content-bound id (`chk_<16 hex>`).
    pub chunk_id: String,
    /// Owning document.
    pub document_id: String,
    /// Zero-based position within the document.
    pub chunk_index: usize,
    /// Chunk text.
    pub text: String,
    /// Start offset (code points, inclusive).
    pub start_char: usize,
    /// End offset (code points, exclusive).
    pub end_char: usize,
    /// Estimated token count.
    pub token_count: usize,
    /// First page overlapped (1 when the document has no pages).
    pub page_start: u32,
    /// Last page overlapped.
    pub page_end: u32,
    /// SHA-256 hex of the chunk text.
    pub content_hash: String,
    /// Chunker metadata (for example `headings`).
    #[serde(default)]
    pub metadata: Map<String, Value>,
}

/// Page span of a parsed document, in code points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageSpan {
    /// 1-based page number.
    pub page_number: u32,
    /// Span start (inclusive).
    pub span_start: usize,
    /// Span end (exclusive).
    pub span_end: usize,
}

impl TextChunk {
    #[allow(clippy::too_many_arguments)]
    fn create(
        document_id: &str,
        chunk_index: usize,
        text: String,
        start_char: usize,
        end_char: usize,
        token_count: usize,
        config_hash: &str,
        metadata: Map<String, Value>,
    ) -> Self {
        let content_hash = sha256_hex(text.as_bytes());
        let seed = format!(
            "{document_id}:{chunk_index}:{start_char}:{end_char}:{}:{}",
            &content_hash[..16],
            &config_hash[..config_hash.len().min(8)]
        );
        let chunk_id = format!("chk_{}", &sha256_hex(seed.as_bytes())[..16]);
        Self {
            chunk_id,
            document_id: document_id.to_string(),
            chunk_index,
            text,
            start_char,
            end_char,
            token_count,
            page_start: 1,
            page_end: 1,
            content_hash,
            metadata,
        }
    }
}

/// Splits text into offset-exact chunks.
pub trait Chunker: Send + Sync {
    /// Strategy name (`fixed_window`, `recursive_character`, `markdown_aware`).
    fn name(&self) -> &'static str;
    /// Parameters that define the output, hashed into the index lineage.
    fn config(&self) -> Value;
    /// Hash of [`Chunker::config`] (first 16 hex of SHA-256 over canonical JSON).
    fn config_hash(&self) -> String {
        let canon = canonical_json(&self.config()).unwrap_or_default();
        sha256_hex(canon.as_bytes())[..16].to_string()
    }
    /// Split `text`.
    fn chunk_text(&self, text: &str, document_id: &str) -> Result<Vec<TextChunk>>;

    /// Split a document and assign page ranges by span overlap (fallback: the page containing
    /// `start_char`). Document metadata is merged under the chunk's own metadata.
    fn chunk_document(&self, text: &str, pages: &[PageSpan], metadata: &Map<String, Value>, document_id: &str) -> Result<Vec<TextChunk>> {
        let mut chunks = self.chunk_text(text, document_id)?;
        if pages.is_empty() {
            return Ok(chunks);
        }
        for c in &mut chunks {
            let hit: Vec<u32> = pages.iter().filter(|p| !(c.end_char <= p.span_start || c.start_char >= p.span_end)).map(|p| p.page_number).collect();
            if let (Some(lo), Some(hi)) = (hit.iter().min(), hit.iter().max()) {
                c.page_start = *lo;
                c.page_end = *hi;
            } else if let Some(p) = pages.iter().find(|p| p.span_start <= c.start_char && c.start_char <= p.span_end) {
                c.page_start = p.page_number;
                c.page_end = p.page_number;
            }
            if !metadata.is_empty() {
                let mut merged = metadata.clone();
                for (k, v) in std::mem::take(&mut c.metadata) {
                    merged.insert(k, v);
                }
                c.metadata = merged;
            }
        }
        Ok(chunks)
    }
}

#[derive(Clone)]
struct Base {
    chunk_size: usize,
    chunk_overlap: usize,
    estimator: Arc<dyn TokenEstimator>,
    max_chunk_tokens: Option<usize>,
}

impl Base {
    fn new(chunk_size: usize, chunk_overlap: usize) -> Result<Self> {
        if chunk_size == 0 {
            return Err(NexuraError::validation(format!("INVALID_CHUNKER_CONFIG: chunk_size must be positive, got {chunk_size}")));
        }
        if chunk_overlap >= chunk_size {
            return Err(NexuraError::validation(format!(
                "INVALID_CHUNKER_CONFIG: chunk_overlap ({chunk_overlap}) must be strictly less than chunk_size ({chunk_size})"
            )));
        }
        Ok(Self { chunk_size, chunk_overlap, estimator: Arc::new(HeuristicTokenEstimator), max_chunk_tokens: None })
    }

    fn tokens(&self, segment: &str, index: usize, document_id: &str) -> Result<usize> {
        let t = self.estimator.estimate_tokens(segment);
        if let Some(max) = self.max_chunk_tokens {
            if t > max {
                return Err(NexuraError::validation(format!(
                    "TOKEN_LIMIT_EXCEEDED: chunk {index} of document {document_id} has {t} tokens, limit {max}"
                )));
            }
        }
        Ok(t)
    }

    fn config(&self, name: &str) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("name".into(), json!(name));
        m.insert("chunk_size".into(), json!(self.chunk_size));
        m.insert("chunk_overlap".into(), json!(self.chunk_overlap));
        m.insert("max_chunk_tokens".into(), json!(self.max_chunk_tokens));
        m
    }
}

macro_rules! chunker_options {
    ($ty:ty) => {
        impl $ty {
            /// Use a custom token estimator for `token_count` (default: heuristic).
            pub fn with_token_estimator(mut self, estimator: Arc<dyn TokenEstimator>) -> Self {
                self.base.estimator = estimator;
                self.on_base_changed();
                self
            }

            /// Fail with `TOKEN_LIMIT_EXCEEDED` when a chunk is estimated above `max` tokens.
            pub fn with_max_chunk_tokens(mut self, max: usize) -> Self {
                self.base.max_chunk_tokens = Some(max);
                self.on_base_changed();
                self
            }
        }
    };
}

fn slice(chars: &[char], start: usize, end: usize) -> String {
    chars[start..end].iter().collect()
}

/// Fixed windows of `chunk_size` code points with `chunk_overlap` shared between neighbours.
#[derive(Clone)]
pub struct FixedWindowChunker {
    base: Base,
}

impl FixedWindowChunker {
    /// Python defaults are 500 / 50.
    pub fn new(chunk_size: usize, chunk_overlap: usize) -> Result<Self> {
        Ok(Self { base: Base::new(chunk_size, chunk_overlap)? })
    }

    fn on_base_changed(&mut self) {}
}

chunker_options!(FixedWindowChunker);

impl Default for FixedWindowChunker {
    fn default() -> Self {
        Self::new(500, 50).expect("valid defaults")
    }
}

impl Chunker for FixedWindowChunker {
    fn name(&self) -> &'static str {
        "fixed_window"
    }

    fn config(&self) -> Value {
        Value::Object(self.base.config("fixed_window"))
    }

    fn chunk_text(&self, text: &str, document_id: &str) -> Result<Vec<TextChunk>> {
        let chars: Vec<char> = text.chars().collect();
        if chars.is_empty() {
            return Ok(Vec::new());
        }
        let hash = self.config_hash();
        let step = self.base.chunk_size - self.base.chunk_overlap;
        let mut out = Vec::new();
        let (mut pos, mut idx) = (0usize, 0usize);
        loop {
            let end = (pos + self.base.chunk_size).min(chars.len());
            let seg = slice(&chars, pos, end);
            let tokens = self.base.tokens(&seg, idx, document_id)?;
            out.push(TextChunk::create(document_id, idx, seg, pos, end, tokens, &hash, Map::new()));
            if end >= chars.len() {
                break;
            }
            pos += step;
            idx += 1;
        }
        Ok(out)
    }
}

/// Hierarchical splitter: paragraphs, lines, sentences, words, then hard character slices of
/// `chunk_size`. Pieces are re-merged into windows with overlap, offsets stay exact.
#[derive(Clone)]
pub struct RecursiveCharacterChunker {
    base: Base,
    separators: Vec<String>,
}

/// Default separator priority of [`RecursiveCharacterChunker`].
pub const DEFAULT_SEPARATORS: [&str; 5] = ["\n\n", "\n", ". ", " ", ""];

impl RecursiveCharacterChunker {
    /// Python defaults are 500 / 50 with [`DEFAULT_SEPARATORS`].
    pub fn new(chunk_size: usize, chunk_overlap: usize) -> Result<Self> {
        Ok(Self { base: Base::new(chunk_size, chunk_overlap)?, separators: DEFAULT_SEPARATORS.iter().map(|s| s.to_string()).collect() })
    }

    /// Replace the separator list (highest priority first).
    pub fn with_separators(mut self, separators: Vec<String>) -> Self {
        self.separators = separators;
        self
    }

    fn on_base_changed(&mut self) {}

    fn hard_split(&self, start: usize, end: usize) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        let mut cur = start;
        while cur < end {
            let nxt = (cur + self.base.chunk_size).min(end);
            spans.push((cur, nxt));
            cur = nxt;
        }
        spans
    }

    fn split_spans(&self, chars: &[char], start: usize, end: usize, sep_index: usize) -> Vec<(usize, usize)> {
        if end - start <= self.base.chunk_size {
            return vec![(start, end)];
        }
        if sep_index >= self.separators.len() {
            return self.hard_split(start, end);
        }
        let sep: Vec<char> = self.separators[sep_index].chars().collect();
        if sep.is_empty() {
            return self.hard_split(start, end);
        }
        let mut sub = Vec::new();
        let mut cur = start;
        while cur < end {
            match find(chars, &sep, cur, end) {
                None => {
                    sub.push((cur, end));
                    break;
                }
                Some(idx) => {
                    let boundary = idx + sep.len();
                    sub.push((cur, boundary));
                    cur = boundary;
                }
            }
        }
        if sub.len() <= 1 {
            return self.split_spans(chars, start, end, sep_index + 1);
        }
        let mut out = Vec::new();
        for (s, e) in sub {
            if e - s > self.base.chunk_size {
                out.extend(self.split_spans(chars, s, e, sep_index + 1));
            } else {
                out.push((s, e));
            }
        }
        out
    }
}

chunker_options!(RecursiveCharacterChunker);

impl Default for RecursiveCharacterChunker {
    fn default() -> Self {
        Self::new(500, 50).expect("valid defaults")
    }
}

/// First occurrence of `needle` in `hay[from..to]` (char-wise), as an absolute index.
fn find(hay: &[char], needle: &[char], from: usize, to: usize) -> Option<usize> {
    if needle.is_empty() || to < needle.len() || from > to - needle.len() {
        return None;
    }
    (from..=to - needle.len()).find(|&i| hay[i..i + needle.len()] == *needle)
}

impl Chunker for RecursiveCharacterChunker {
    fn name(&self) -> &'static str {
        "recursive_character"
    }

    fn config(&self) -> Value {
        let mut m = self.base.config("recursive_character");
        m.insert("separators".into(), json!(self.separators));
        Value::Object(m)
    }

    fn chunk_text(&self, text: &str, document_id: &str) -> Result<Vec<TextChunk>> {
        let chars: Vec<char> = text.chars().collect();
        if chars.is_empty() {
            return Ok(Vec::new());
        }
        let hash = self.config_hash();
        let spans = self.split_spans(&chars, 0, chars.len(), 0);
        let mut out = Vec::new();
        let (mut idx, mut i) = (0usize, 0usize);
        while i < spans.len() {
            let cur_start = spans[i].0;
            let mut cur_end = spans[i].1;
            let mut last = i;
            let mut j = i + 1;
            while j < spans.len() {
                let cand = spans[j].1;
                if cand - cur_start <= self.base.chunk_size {
                    cur_end = cand;
                    last = j;
                    j += 1;
                } else {
                    break;
                }
            }
            let seg = slice(&chars, cur_start, cur_end);
            let tokens = self.base.tokens(&seg, idx, document_id)?;
            out.push(TextChunk::create(document_id, idx, seg, cur_start, cur_end, tokens, &hash, Map::new()));
            idx += 1;
            if last >= spans.len() - 1 {
                break;
            }
            // Walk back over whole spans that fit in the overlap budget.
            let mut accum = 0usize;
            let mut back = last;
            while back > i {
                let len = spans[back].1 - spans[back].0;
                if accum + len <= self.base.chunk_overlap {
                    accum += len;
                    back -= 1;
                } else {
                    break;
                }
            }
            i = (i + 1).max(back + 1);
        }
        Ok(out)
    }
}

/// Markdown header-aware chunker. Sections start at `#`..`######` headers; text before the
/// first header is the `Introduction` section. Each chunk carries `metadata.headings`, the
/// breadcrumb of enclosing headers. Oversized sections are sub-chunked recursively.
#[derive(Clone)]
pub struct MarkdownChunker {
    base: Base,
    inner: RecursiveCharacterChunker,
    header: Regex,
}

impl MarkdownChunker {
    /// Python defaults are 500 / 50.
    pub fn new(chunk_size: usize, chunk_overlap: usize) -> Result<Self> {
        Ok(Self {
            base: Base::new(chunk_size, chunk_overlap)?,
            inner: RecursiveCharacterChunker::new(chunk_size, chunk_overlap)?,
            header: Regex::new(r"(?m)^(#{1,6})\s+(.+)$").expect("static regex"),
        })
    }

    fn on_base_changed(&mut self) {
        self.inner.base = self.base.clone();
    }
}

chunker_options!(MarkdownChunker);

impl Default for MarkdownChunker {
    fn default() -> Self {
        Self::new(500, 50).expect("valid defaults")
    }
}

impl Chunker for MarkdownChunker {
    fn name(&self) -> &'static str {
        "markdown_aware"
    }

    fn config(&self) -> Value {
        Value::Object(self.base.config("markdown_aware"))
    }

    fn chunk_text(&self, text: &str, document_id: &str) -> Result<Vec<TextChunk>> {
        if text.is_empty() {
            return Ok(Vec::new());
        }
        let matches: Vec<_> = self.header.captures_iter(text).collect();
        if matches.is_empty() {
            return self.inner.chunk_text(text, document_id);
        }
        let chars: Vec<char> = text.chars().collect();
        // byte offset -> char offset
        let mut byte_to_char = vec![0usize; text.len() + 1];
        let mut ci = 0usize;
        for (b, ch) in text.char_indices() {
            for k in 0..ch.len_utf8() {
                byte_to_char[b + k] = ci;
            }
            ci += 1;
        }
        byte_to_char[text.len()] = ci;

        let mut sections: Vec<(usize, usize, Vec<String>)> = Vec::new();
        let mut stack: Vec<(usize, String)> = Vec::new();
        for (idx, m) in matches.iter().enumerate() {
            let whole = m.get(0).expect("group 0");
            let level = m[1].len();
            let title = m[2].trim().to_string();
            let sec_start = byte_to_char[whole.start()];
            let sec_end = matches.get(idx + 1).map_or(chars.len(), |n| byte_to_char[n.get(0).expect("group 0").start()]);
            while stack.last().is_some_and(|(l, _)| *l >= level) {
                stack.pop();
            }
            stack.push((level, title));
            if idx == 0 && sec_start > 0 {
                sections.push((0, sec_start, vec!["Introduction".to_string()]));
            }
            sections.push((sec_start, sec_end, stack.iter().map(|(_, t)| t.clone()).collect()));
        }

        let hash = self.config_hash();
        let mut out = Vec::new();
        let mut idx = 0usize;
        for (s, e, crumbs) in sections {
            let mut meta = Map::new();
            meta.insert("headings".into(), json!(crumbs));
            if e - s <= self.base.chunk_size {
                let seg = slice(&chars, s, e);
                let tokens = self.base.tokens(&seg, idx, document_id)?;
                out.push(TextChunk::create(document_id, idx, seg, s, e, tokens, &hash, meta));
                idx += 1;
            } else {
                let sec_text = slice(&chars, s, e);
                for sc in self.inner.chunk_text(&sec_text, document_id)? {
                    out.push(TextChunk::create(document_id, idx, sc.text, s + sc.start_char, s + sc.end_char, sc.token_count, &hash, meta.clone()));
                    idx += 1;
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_exact(text: &str, chunks: &[TextChunk]) {
        let chars: Vec<char> = text.chars().collect();
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(c.chunk_index, i);
            assert_eq!(slice(&chars, c.start_char, c.end_char), c.text, "offsets must be exact");
        }
    }

    #[test]
    fn config_validation() {
        assert!(FixedWindowChunker::new(0, 0).is_err());
        assert!(FixedWindowChunker::new(10, 10).is_err());
        assert!(RecursiveCharacterChunker::new(10, 11).is_err());
        assert!(MarkdownChunker::new(10, 0).is_ok());
        let e = FixedWindowChunker::new(10, 10).err().unwrap();
        assert!(e.to_string().contains("INVALID_CHUNKER_CONFIG"));
    }

    #[test]
    fn fixed_window_windows_and_overlap() {
        let c = FixedWindowChunker::new(10, 3).unwrap();
        assert!(c.chunk_text("", "d").unwrap().is_empty());
        let text = "abcdefghijklmnopqrstuvwxyz";
        let chunks = c.chunk_text(text, "d").unwrap();
        let spans: Vec<_> = chunks.iter().map(|c| (c.start_char, c.end_char)).collect();
        assert_eq!(spans, vec![(0, 10), (7, 17), (14, 24), (21, 26)]);
        assert_exact(text, &chunks);
        // exactly chunk_overlap shared characters
        assert_eq!(&chunks[0].text[7..], &chunks[1].text[..3]);
        // text shorter than a window, and exactly one window
        assert_eq!(c.chunk_text("short", "d").unwrap().len(), 1);
        assert_eq!(c.chunk_text("0123456789", "d").unwrap().len(), 1);
    }

    #[test]
    fn fixed_window_uses_code_points_not_bytes() {
        let text = "héllo wörld 你好世界 😀😀 end";
        let c = FixedWindowChunker::new(5, 1).unwrap();
        let chunks = c.chunk_text(text, "d").unwrap();
        assert_exact(text, &chunks);
        assert_eq!(chunks.last().unwrap().end_char, text.chars().count());
    }

    #[test]
    fn chunk_ids_are_deterministic_and_content_bound() {
        let c = FixedWindowChunker::new(10, 0).unwrap();
        let a = c.chunk_text("aaaaaaaaaabbbbbbbbbb", "d1").unwrap();
        let b = c.chunk_text("aaaaaaaaaabbbbbbbbbb", "d1").unwrap();
        assert_eq!(a, b);
        assert!(a[0].chunk_id.starts_with("chk_") && a[0].chunk_id.len() == 20);
        assert_ne!(a[0].chunk_id, a[1].chunk_id);
        let other_doc = c.chunk_text("aaaaaaaaaabbbbbbbbbb", "d2").unwrap();
        assert_ne!(a[0].chunk_id, other_doc[0].chunk_id);
        assert_eq!(a[0].content_hash, sha256_hex(b"aaaaaaaaaa"));
        let other_cfg = FixedWindowChunker::new(10, 1).unwrap();
        assert_ne!(c.config_hash(), other_cfg.config_hash());
    }

    #[test]
    fn recursive_prefers_paragraphs_then_merges_with_overlap() {
        let c = RecursiveCharacterChunker::new(20, 5).unwrap();
        let text = "aaaa aaaa aaaa\n\nbbbb bbbb bbbb\n\ncccc cccc";
        let chunks = c.chunk_text(text, "d").unwrap();
        assert_exact(text, &chunks);
        assert_eq!(chunks[0].text, "aaaa aaaa aaaa\n\n");
        assert_eq!(chunks[1].text, "bbbb bbbb bbbb\n\n");
        assert_eq!(chunks[2].text, "cccc cccc");
        assert!(chunks.iter().all(|c| c.text.chars().count() <= 20));
    }

    #[test]
    fn recursive_overlap_reuses_whole_trailing_spans() {
        // spans of 4 ("ab\n\n" style): overlap 8 lets two trailing spans carry over
        let c = RecursiveCharacterChunker::new(12, 8).unwrap();
        let text = "aaa\n\nbbb\n\nccc\n\nddd\n\neee";
        let chunks = c.chunk_text(text, "d").unwrap();
        assert_exact(text, &chunks);
        let spans: Vec<_> = chunks.iter().map(|c| (c.start_char, c.end_char)).collect();
        // spans are (0,5)(5,10)(10,15)(15,20)(20,23); window 12 holds two spans.
        assert_eq!(spans, vec![(0, 10), (5, 15), (10, 20), (15, 23)]);
    }

    #[test]
    fn recursive_hard_splits_unbreakable_text_to_chunk_size() {
        let c = RecursiveCharacterChunker::new(10, 0).unwrap();
        let text = "x".repeat(35);
        let chunks = c.chunk_text(&text, "d").unwrap();
        let spans: Vec<_> = chunks.iter().map(|c| (c.start_char, c.end_char)).collect();
        assert_eq!(spans, vec![(0, 10), (10, 20), (20, 30), (30, 35)]);
        assert_exact(&text, &chunks);
        // custom separators without "" still hard split
        let c2 = RecursiveCharacterChunker::new(10, 0).unwrap().with_separators(vec!["\n".into()]);
        assert_eq!(c2.chunk_text(&text, "d").unwrap().len(), 4);
    }

    #[test]
    fn recursive_falls_through_missing_separators_and_handles_unicode() {
        let c = RecursiveCharacterChunker::new(8, 2).unwrap();
        let text = "alpha beta gamma delta 你好世界你好世界你好世界 😀😀😀😀😀😀😀😀😀";
        let chunks = c.chunk_text(text, "d").unwrap();
        assert_exact(text, &chunks);
        assert!(chunks.iter().all(|c| c.text.chars().count() <= 8));
        assert_eq!(chunks.last().unwrap().end_char, text.chars().count());
        assert!(c.chunk_text("", "d").unwrap().is_empty());
    }

    #[test]
    fn token_limit_is_enforced() {
        let c = FixedWindowChunker::new(100, 0).unwrap().with_max_chunk_tokens(2);
        let e = c.chunk_text("one two three four five six", "d").unwrap_err();
        assert!(e.to_string().contains("TOKEN_LIMIT_EXCEEDED"));
        let c = FixedWindowChunker::new(100, 0).unwrap().with_max_chunk_tokens(2).with_token_estimator(Arc::new(crate::tokens::WordTokenEstimator::default()));
        assert!(c.chunk_text("one", "d").is_ok());
        let md = MarkdownChunker::new(100, 0).unwrap().with_max_chunk_tokens(1);
        assert!(md.chunk_text("# Title\nsome words here", "d").is_err());
    }

    #[test]
    fn markdown_breadcrumbs_and_introduction() {
        let text = "preface text\n# A\nintro a\n## A1\nbody a1\n## A2\nbody a2\n# B\nbody b\n";
        let chunks = MarkdownChunker::new(500, 0).unwrap().chunk_text(text, "d").unwrap();
        assert_exact(text, &chunks);
        let crumbs: Vec<Value> = chunks.iter().map(|c| c.metadata["headings"].clone()).collect();
        assert_eq!(
            crumbs,
            vec![json!(["Introduction"]), json!(["A"]), json!(["A", "A1"]), json!(["A", "A2"]), json!(["B"])]
        );
        assert_eq!(chunks[0].text, "preface text\n");
        assert_eq!(chunks[4].text, "# B\nbody b\n");
    }

    #[test]
    fn markdown_without_headers_and_without_intro() {
        let c = MarkdownChunker::new(10, 0).unwrap();
        let plain = c.chunk_text("no headers at all in here", "d").unwrap();
        assert!(plain.iter().all(|c| c.metadata.is_empty()));
        assert_exact("no headers at all in here", &plain);
        let text = "# Only\ncontent";
        let chunks = c.chunk_text(text, "d").unwrap();
        // 14 chars > size 10: sub-chunked, every chunk keeps the breadcrumb
        assert!(chunks.len() >= 2);
        assert!(chunks.iter().all(|c| c.metadata["headings"] == json!(["Only"])));
        assert_exact(text, &chunks);
        assert!(c.chunk_text("", "d").unwrap().is_empty());
    }

    #[test]
    fn markdown_large_section_subchunks_keep_absolute_offsets_with_unicode() {
        let text = format!("é intro\n# T\n{}", "wörd ".repeat(20));
        let chunks = MarkdownChunker::new(30, 0).unwrap().chunk_text(&text, "d").unwrap();
        assert_exact(&text, &chunks);
        assert_eq!(chunks[0].metadata["headings"], json!(["Introduction"]));
        assert_eq!(chunks[1].start_char, 8);
        assert_eq!(chunks.iter().map(|c| c.chunk_index).collect::<Vec<_>>(), (0..chunks.len()).collect::<Vec<_>>());
    }

    #[test]
    fn markdown_nested_header_pops_to_level() {
        let text = "# A\n### C\nx\n## B\ny\n";
        let chunks = MarkdownChunker::new(500, 0).unwrap().chunk_text(text, "d").unwrap();
        let crumbs: Vec<Value> = chunks.iter().map(|c| c.metadata["headings"].clone()).collect();
        assert_eq!(crumbs, vec![json!(["A"]), json!(["A", "C"]), json!(["A", "B"])]);
    }

    #[test]
    fn chunk_document_assigns_pages_and_merges_metadata() {
        let c = FixedWindowChunker::new(10, 0).unwrap();
        let text = "a".repeat(30);
        let pages = [
            PageSpan { page_number: 1, span_start: 0, span_end: 12 },
            PageSpan { page_number: 2, span_start: 12, span_end: 30 },
        ];
        let mut meta = Map::new();
        meta.insert("lang".into(), json!("en"));
        let chunks = c.chunk_document(&text, &pages, &meta, "d").unwrap();
        assert_eq!((chunks[0].page_start, chunks[0].page_end), (1, 1));
        assert_eq!((chunks[1].page_start, chunks[1].page_end), (1, 2));
        assert_eq!((chunks[2].page_start, chunks[2].page_end), (2, 2));
        assert_eq!(chunks[0].metadata["lang"], "en");
        // no pages: defaults to 1..1 and metadata untouched
        let plain = c.chunk_document(&text, &[], &meta, "d").unwrap();
        assert_eq!((plain[0].page_start, plain[0].page_end), (1, 1));
        assert!(plain[0].metadata.is_empty());
    }
}
