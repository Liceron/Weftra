//! Splits on a single separator, then packs the pieces into chunks.

use nexura_core::Result;

use super::{merge_splits, separator_regex, split_on, KeepSeparator, SplitterConfig, TextSplitter};

/// Splits text on one separator (LangChain `CharacterTextSplitter`).
///
/// Pieces produced by the separator are merged back together up to `chunk_size`. Pieces that
/// are individually longer than `chunk_size` are emitted as-is; use
/// [`RecursiveCharacterTextSplitter`](super::RecursiveCharacterTextSplitter) to break those.
#[derive(Debug, Clone)]
pub struct CharacterTextSplitter {
    /// Shared splitter options.
    pub config: SplitterConfig,
    separator: String,
    is_separator_regex: bool,
    keep_separator: KeepSeparator,
}

impl Default for CharacterTextSplitter {
    fn default() -> Self {
        Self::new()
    }
}

impl CharacterTextSplitter {
    /// A splitter on `"\n\n"` with the default chunk size (4000) and overlap (200).
    pub fn new() -> Self {
        Self {
            config: SplitterConfig::default(),
            separator: "\n\n".to_string(),
            is_separator_regex: false,
            keep_separator: KeepSeparator::Off,
        }
    }

    config_builders!();

    /// Set the separator. With `is_regex`, the separator is treated as a regular expression.
    pub fn with_separator(mut self, separator: impl Into<String>, is_regex: bool) -> Self {
        self.separator = separator.into();
        self.is_separator_regex = is_regex;
        self
    }

    /// Choose where the separator is kept (default: dropped).
    pub fn with_keep_separator(mut self, keep: KeepSeparator) -> Self {
        self.keep_separator = keep;
        self
    }
}

impl TextSplitter for CharacterTextSplitter {
    fn config(&self) -> &SplitterConfig {
        &self.config
    }

    fn split_text(&self, text: &str) -> Result<Vec<String>> {
        self.config.validate()?;
        let re = separator_regex(&self.separator, self.is_separator_regex)?;
        let splits = split_on(text, &re, self.keep_separator);
        // A literal separator is re-inserted between pieces unless it is kept inside them. A regex
        // match cannot be reproduced, so regex pieces are joined with nothing (matches are dropped).
        let joiner = if self.keep_separator != KeepSeparator::Off || self.is_separator_regex {
            ""
        } else {
            self.separator.as_str()
        };
        Ok(merge_splits(&splits, joiner, &self.config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::splitter::char_length;
    use nexura_core::Document;

    #[test]
    fn splits_on_paragraphs_by_default() {
        let s = CharacterTextSplitter::new().with_chunk_size(20).with_chunk_overlap(0);
        let out = s.split_text("para one\n\npara two\n\npara three").unwrap();
        assert_eq!(out, vec!["para one\n\npara two", "para three"]);
    }

    #[test]
    fn empty_input_gives_no_chunks() {
        let s = CharacterTextSplitter::new();
        assert!(s.split_text("").unwrap().is_empty());
        assert!(s.split_text("\n\n\n\n").unwrap().is_empty());
    }

    #[test]
    fn overlap_repeats_trailing_pieces() {
        let s = CharacterTextSplitter::new()
            .with_separator(" ", false)
            .with_chunk_size(9)
            .with_chunk_overlap(4);
        let out = s.split_text("aa bb cc dd").unwrap();
        assert_eq!(out, vec!["aa bb cc", "cc dd"]);
    }

    #[test]
    fn regex_separator_is_honoured() {
        let s = CharacterTextSplitter::new().with_separator(r"\d", true).with_chunk_size(3).with_chunk_overlap(0);
        let out = s.split_text("a1bb2c").unwrap();
        assert_eq!(out, vec!["abb", "c"]);
    }

    #[test]
    fn keep_separator_start_keeps_separator_text() {
        let s = CharacterTextSplitter::new()
            .with_separator("\n", false)
            .with_keep_separator(KeepSeparator::Start)
            .with_chunk_size(3)
            .with_chunk_overlap(0);
        let out = s.split_text("aa\nbb\ncc").unwrap();
        assert_eq!(out, vec!["aa", "bb", "cc"]);
    }

    #[test]
    fn invalid_config_is_rejected() {
        let s = CharacterTextSplitter::new().with_chunk_size(0);
        assert!(s.split_text("x").is_err());
        let s = CharacterTextSplitter::new().with_chunk_size(5).with_chunk_overlap(6);
        assert!(s.split_text("x").is_err());
    }

    #[test]
    fn custom_length_function_is_used() {
        let s = CharacterTextSplitter::new()
            .with_separator(" ", false)
            .with_chunk_size(2)
            .with_chunk_overlap(0)
            .with_length_function(std::sync::Arc::new(|t: &str| t.split_whitespace().count()));
        assert_eq!(s.split_text("a b c d e").unwrap(), vec!["a b", "c d", "e"]);
    }

    #[test]
    fn split_documents_keeps_metadata_and_start_index() {
        let s = CharacterTextSplitter::new()
            .with_separator(" ", false)
            .with_chunk_size(5)
            .with_chunk_overlap(0)
            .with_add_start_index(true);
        let doc = Document::new("one two three").with_metadata("source", "f.txt".into());
        let out = s.split_documents(&[doc]).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].page_content, "one");
        assert_eq!(out[1].page_content, "two");
        assert_eq!(out[1].metadata["start_index"], 4);
        assert_eq!(out[2].metadata["start_index"], 8);
        assert!(out.iter().all(|d| d.metadata["source"] == "f.txt"));
    }

    #[test]
    fn strip_whitespace_false_keeps_padding() {
        let text = " a \n\n b ";
        let kept = CharacterTextSplitter::new()
            .with_separator("\n\n", false)
            .with_chunk_size(100)
            .with_chunk_overlap(0)
            .with_strip_whitespace(false)
            .split_text(text)
            .unwrap();
        assert_eq!(kept, vec![" a \n\n b "]);
        let stripped = CharacterTextSplitter::new()
            .with_separator("\n\n", false)
            .with_chunk_size(100)
            .with_chunk_overlap(0)
            .split_text(text)
            .unwrap();
        assert_eq!(stripped, vec!["a \n\n b"]);
    }

    #[test]
    fn start_index_points_at_each_chunk_with_overlap_and_repeats() {
        let text = "a b a b a b a b";
        let s = CharacterTextSplitter::new()
            .with_separator(" ", false)
            .with_chunk_size(5)
            .with_chunk_overlap(3)
            .with_add_start_index(true);
        let out = s.split_documents(&[Document::new(text)]).unwrap();
        assert!(out.len() >= 3, "{out:?}");
        let mut previous: Option<u64> = None;
        for doc in &out {
            let start = doc.metadata["start_index"].as_u64().unwrap();
            let len = doc.page_content.chars().count();
            let slice: String = text.chars().skip(start as usize).take(len).collect();
            assert_eq!(slice, doc.page_content);
            if let Some(prev) = previous {
                assert!(start > prev, "starts must increase: {prev} then {start}");
            }
            previous = Some(start);
        }
    }

    #[test]
    fn unicode_text_uses_char_length() {
        let s = CharacterTextSplitter::new().with_separator(" ", false).with_chunk_size(4).with_chunk_overlap(0);
        let out = s.split_text("ééé ñññ").unwrap();
        assert_eq!(out, vec!["ééé", "ñññ"]);
        assert_eq!(char_length("ééé"), 3);
    }
}
