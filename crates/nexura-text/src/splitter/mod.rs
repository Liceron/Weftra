//! Text splitters: break long text into chunks of bounded length.
//!
//! The shared machinery lives here: [`SplitterConfig`] (chunk size, overlap, length
//! function), the [`TextSplitter`] trait, and the merge step that packs small pieces into
//! chunks while carrying an overlap, mirroring LangChain's `TextSplitter._merge_splits`.

use std::fmt;
use std::sync::Arc;

use nexura_core::{Document, NexuraError, Result};
use serde_json::Value;


/// Builder methods shared by every splitter; expects a `config: SplitterConfig` field.
macro_rules! config_builders {
    () => {
        /// Set the maximum chunk length (measured by the length function).
        pub fn with_chunk_size(mut self, chunk_size: usize) -> Self {
            self.config.chunk_size = chunk_size;
            self
        }

        /// Set the maximum overlap between consecutive chunks.
        pub fn with_chunk_overlap(mut self, chunk_overlap: usize) -> Self {
            self.config.chunk_overlap = chunk_overlap;
            self
        }

        /// Replace the length function (default: Unicode scalar count).
        pub fn with_length_function(mut self, length_function: $crate::splitter::LengthFunction) -> Self {
            self.config.length_function = length_function;
            self
        }

        /// Record each chunk's character offset in metadata under `start_index`.
        pub fn with_add_start_index(mut self, add_start_index: bool) -> Self {
            self.config.add_start_index = add_start_index;
            self
        }

        /// Trim chunks and drop empty ones (default: true).
        pub fn with_strip_whitespace(mut self, strip_whitespace: bool) -> Self {
            self.config.strip_whitespace = strip_whitespace;
            self
        }
    };
}

mod character;
mod markdown;
mod recursive;
mod sentence;
mod token;

pub use character::CharacterTextSplitter;
pub use markdown::MarkdownHeaderTextSplitter;
pub use recursive::{Language, RecursiveCharacterTextSplitter};
pub use sentence::SentenceSplitter;
pub use token::TokenTextSplitter;

/// Measures the length of a piece of text (characters, tokens, ...).
pub type LengthFunction = Arc<dyn Fn(&str) -> usize + Send + Sync>;

/// Length in Unicode scalar values (LangChain's default `len`).
pub fn char_length(text: &str) -> usize {
    text.chars().count()
}

/// Whitespace-token approximation: the number of whitespace-separated words.
///
/// Useful as a cheap stand-in for a real tokenizer. Whitespace has length zero, so joining
/// words with a single space does not inflate the count.
pub fn whitespace_token_length(text: &str) -> usize {
    text.split_whitespace().count()
}

/// Where a separator is kept when text is split on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeepSeparator {
    /// Drop separators.
    #[default]
    Off,
    /// Keep the separator at the start of the following piece.
    Start,
    /// Keep the separator at the end of the preceding piece.
    End,
}

/// Options shared by every splitter.
#[derive(Clone)]
pub struct SplitterConfig {
    /// Maximum length of a chunk, measured by `length_function`.
    pub chunk_size: usize,
    /// Maximum overlap between consecutive chunks, measured by `length_function`.
    pub chunk_overlap: usize,
    /// Function used to measure lengths.
    pub length_function: LengthFunction,
    /// Store the character offset of each chunk in metadata under `start_index`.
    pub add_start_index: bool,
    /// Trim whitespace around every produced chunk and drop chunks that become empty.
    pub strip_whitespace: bool,
}

impl Default for SplitterConfig {
    fn default() -> Self {
        Self {
            chunk_size: 4000,
            chunk_overlap: 200,
            length_function: Arc::new(char_length),
            add_start_index: false,
            strip_whitespace: true,
        }
    }
}

impl fmt::Debug for SplitterConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SplitterConfig")
            .field("chunk_size", &self.chunk_size)
            .field("chunk_overlap", &self.chunk_overlap)
            .field("add_start_index", &self.add_start_index)
            .field("strip_whitespace", &self.strip_whitespace)
            .finish_non_exhaustive()
    }
}

impl SplitterConfig {
    /// Reject configurations that cannot produce meaningful chunks.
    pub fn validate(&self) -> Result<()> {
        if self.chunk_size == 0 {
            return Err(NexuraError::validation("chunk_size must be greater than zero"));
        }
        if self.chunk_overlap > self.chunk_size {
            return Err(NexuraError::validation(format!(
                "chunk_overlap ({}) cannot be larger than chunk_size ({})",
                self.chunk_overlap, self.chunk_size
            )));
        }
        Ok(())
    }

    /// Measure `text` with the configured length function.
    pub fn len(&self, text: &str) -> usize {
        (self.length_function)(text)
    }

    /// Join pieces with `separator`, trimming the result when `strip_whitespace` is set.
    /// Returns `None` when the joined text is empty.
    fn join_docs(&self, pieces: &[&str], separator: &str) -> Option<String> {
        let joined = pieces.join(separator);
        let text = if self.strip_whitespace { joined.trim().to_string() } else { joined };
        if text.is_empty() { None } else { Some(text) }
    }
}

/// A splitter that turns text into chunks.
///
/// Only [`split_text`](TextSplitter::split_text) is required. The default
/// [`split_documents`](TextSplitter::split_documents) keeps each source document's metadata on
/// its chunks and, when `add_start_index` is set, records each chunk's character offset.
pub trait TextSplitter: Send + Sync {
    /// The configuration shared by this splitter.
    fn config(&self) -> &SplitterConfig;

    /// Split `text` into chunks.
    fn split_text(&self, text: &str) -> Result<Vec<String>>;

    /// Split each document's content, copying its metadata onto every chunk.
    fn split_documents(&self, docs: &[Document]) -> Result<Vec<Document>> {
        self.config().validate()?;
        let mut out = Vec::new();
        for doc in docs {
            let chunks = self.split_text(&doc.page_content)?;
            let starts = if self.config().add_start_index {
                start_indexes(&doc.page_content, &chunks)
            } else {
                vec![None; chunks.len()]
            };
            for (chunk, start) in chunks.into_iter().zip(starts) {
                let mut metadata = doc.metadata.clone();
                if let Some(start) = start {
                    metadata.insert("start_index".to_string(), Value::from(start));
                }
                out.push(Document { id: None, page_content: chunk, metadata });
            }
        }
        Ok(out)
    }
}

/// Character offsets of each chunk inside `text`, searching forward so that overlapping
/// chunks resolve to their own positions. Chunks that cannot be located get `None`.
pub(crate) fn start_indexes(text: &str, chunks: &[String]) -> Vec<Option<usize>> {
    let mut prev_byte: Option<usize> = None;
    chunks
        .iter()
        .map(|chunk| {
            let from = match prev_byte {
                Some(p) => p + text[p..].chars().next().map_or(0, char::len_utf8).max(1),
                None => 0,
            };
            let found = text.get(from..).and_then(|rest| rest.find(chunk.as_str())).map(|i| from + i).or_else(|| {
                text.find(chunk.as_str())
            });
            match found {
                Some(byte) => {
                    prev_byte = Some(byte);
                    Some(text[..byte].chars().count())
                }
                None => None,
            }
        })
        .collect()
}

/// Pack `splits` into chunks of at most `chunk_size`, carrying up to `chunk_overlap` of
/// trailing pieces into the next chunk. Port of LangChain's `_merge_splits`.
///
/// A piece longer than `chunk_size` is emitted on its own and logged as a warning.
pub(crate) fn merge_splits(splits: &[String], separator: &str, cfg: &SplitterConfig) -> Vec<String> {
    let sep_len = cfg.len(separator);
    let mut docs = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut total = 0usize;

    // Length added by the separator before a piece, given how many pieces are queued.
    let sep_before = |queued: usize| if queued > 0 { sep_len } else { 0 };

    for piece in splits {
        let len = cfg.len(piece);
        if total + len + sep_before(current.len()) > cfg.chunk_size {
            if total > cfg.chunk_size {
                tracing::warn!(
                    "created a chunk of size {total}, which is longer than the specified {}",
                    cfg.chunk_size
                );
            }
            if !current.is_empty() {
                if let Some(doc) = cfg.join_docs(&current, separator) {
                    docs.push(doc);
                }
                // Drop leading pieces while the queue still exceeds the overlap, or while it
                // would keep the next piece from fitting.
                while !current.is_empty()
                    && (total > cfg.chunk_overlap
                        || (total + len + sep_before(current.len()) > cfg.chunk_size && total > 0))
                {
                    let first = cfg.len(current[0]) + if current.len() > 1 { sep_len } else { 0 };
                    total = total.saturating_sub(first);
                    current.remove(0);
                }
            }
        }
        current.push(piece);
        total += len + if current.len() > 1 { sep_len } else { 0 };
    }
    if let Some(doc) = cfg.join_docs(&current, separator) {
        docs.push(doc);
    }
    docs
}

/// Split `text` on every match of `pattern` (or on a literal when `regex` is `None`).
///
/// With [`KeepSeparator::Off`] matches are removed. With `Start` / `End` the matched text
/// stays attached to the following / preceding piece. Empty pieces are dropped.
pub(crate) fn split_on(text: &str, pattern: &regex::Regex, keep: KeepSeparator) -> Vec<String> {
    let mut cuts: Vec<(usize, usize)> = Vec::new(); // (cut_start, cut_end) byte ranges removed
    for m in pattern.find_iter(text) {
        if m.start() == m.end() {
            continue;
        }
        cuts.push((m.start(), m.end()));
    }
    let mut pieces = Vec::new();
    let mut last = 0usize;
    for (start, end) in cuts {
        match keep {
            KeepSeparator::Off => {
                pieces.push(&text[last..start]);
                last = end;
            }
            KeepSeparator::Start => {
                pieces.push(&text[last..start]);
                last = start;
            }
            KeepSeparator::End => {
                pieces.push(&text[last..end]);
                last = end;
            }
        }
    }
    pieces.push(&text[last..]);
    pieces.into_iter().filter(|p| !p.is_empty()).map(str::to_string).collect()
}

/// Split `text` into individual characters.
pub(crate) fn split_chars(text: &str) -> Vec<String> {
    text.chars().map(|c| c.to_string()).collect()
}

/// Build a regex from a separator, escaping it unless it is a regex.
pub(crate) fn separator_regex(separator: &str, is_regex: bool) -> Result<regex::Regex> {
    let pattern = if is_regex { separator.to_string() } else { regex::escape(separator) };
    regex::Regex::new(&pattern)
        .map_err(|e| NexuraError::validation(format!("invalid separator regex '{separator}': {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(size: usize, overlap: usize) -> SplitterConfig {
        SplitterConfig { chunk_size: size, chunk_overlap: overlap, ..Default::default() }
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn validate_rejects_zero_size_and_large_overlap() {
        assert!(cfg(0, 0).validate().is_err());
        assert!(cfg(10, 11).validate().is_err());
        assert!(cfg(10, 10).validate().is_ok());
    }

    #[test]
    fn merge_packs_pieces_without_overlap() {
        let out = merge_splits(&strs(&["aaa", "bbb", "ccc"]), " ", &cfg(7, 0));
        assert_eq!(out, vec!["aaa bbb", "ccc"]);
    }

    #[test]
    fn merge_carries_overlap_pieces() {
        // With overlap 3, the trailing "bbb" survives into the next chunk.
        let out = merge_splits(&strs(&["aaa", "bbb", "ccc"]), " ", &cfg(7, 3));
        assert_eq!(out, vec!["aaa bbb", "bbb ccc"]);
    }

    #[test]
    fn merge_overlap_never_exceeds_limit_and_chunks_fit() {
        let pieces: Vec<String> = (0..20).map(|i| format!("w{i:02}")).collect();
        let c = cfg(12, 6);
        let out = merge_splits(&pieces, " ", &c);
        assert!(out.len() > 1);
        for chunk in &out {
            assert!(chunk.chars().count() <= 12, "chunk too long: {chunk}");
        }
        // Consecutive chunks share at least one piece because overlap is non-zero.
        assert!(out[0].split(' ').next_back() == out[1].split(' ').next());
    }

    #[test]
    fn merge_oversized_piece_is_emitted_alone() {
        let out = merge_splits(&strs(&["short", "this-is-way-too-long", "x"]), " ", &cfg(5, 0));
        assert_eq!(out, vec!["short", "this-is-way-too-long", "x"]);
    }

    #[test]
    fn merge_empty_input_gives_nothing() {
        assert!(merge_splits(&[], " ", &cfg(5, 0)).is_empty());
        assert!(merge_splits(&strs(&["", ""]), " ", &cfg(5, 0)).is_empty());
    }

    #[test]
    fn merge_counts_unicode_by_chars() {
        // Each "é" is one char but two bytes; 3 chars fit in a size-3 chunk.
        let out = merge_splits(&strs(&["éé", "é", "éé"]), "", &cfg(3, 0));
        assert_eq!(out, vec!["ééé", "éé"]);
    }

    #[test]
    fn split_on_keep_modes() {
        let re = separator_regex("\n", false).unwrap();
        assert_eq!(split_on("a\nb\nc", &re, KeepSeparator::Off), vec!["a", "b", "c"]);
        assert_eq!(split_on("a\nb\nc", &re, KeepSeparator::Start), vec!["a", "\nb", "\nc"]);
        assert_eq!(split_on("a\nb\nc", &re, KeepSeparator::End), vec!["a\n", "b\n", "c"]);
    }

    #[test]
    fn split_on_drops_empty_pieces() {
        let re = separator_regex("\n\n", false).unwrap();
        assert_eq!(split_on("\n\nx\n\n\n\ny\n\n", &re, KeepSeparator::Off), vec!["x", "y"]);
        assert!(split_on("", &re, KeepSeparator::Off).is_empty());
    }

    #[test]
    fn separator_regex_escapes_literals() {
        let re = separator_regex("a.b", false).unwrap();
        assert!(re.is_match("a.b"));
        assert!(!re.is_match("axb"));
        assert!(separator_regex("(", true).is_err());
    }

    #[test]
    fn start_indexes_track_overlapping_chunks() {
        let text = "hello world foo";
        let chunks = strs(&["hello", "world", "foo"]);
        assert_eq!(start_indexes(text, &chunks), vec![Some(0), Some(6), Some(12)]);
    }

    #[test]
    fn start_indexes_are_character_offsets() {
        let text = "héllo wörld";
        let chunks = strs(&["wörld"]);
        assert_eq!(start_indexes(text, &chunks), vec![Some(6)]);
    }

    #[test]
    fn whitespace_token_length_counts_words() {
        assert_eq!(whitespace_token_length("one  two\nthree"), 3);
        assert_eq!(whitespace_token_length(" "), 0);
        assert_eq!(char_length("héllo"), 5);
    }
}
