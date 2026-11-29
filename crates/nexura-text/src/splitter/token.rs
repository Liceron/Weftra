//! Token-budget splitter with a pluggable length function.

use std::sync::Arc;

use nexura_core::Result;

use super::{merge_splits, whitespace_token_length, SplitterConfig, TextSplitter};

/// Splits text into word-level units and packs them under a token budget.
///
/// LangChain's `TokenTextSplitter` relies on tiktoken. Nexura has no tokenizer dependency, so
/// the budget is measured by a [`LengthFunction`](super::LengthFunction). The default is a
/// whitespace-token approximation; supply a real tokenizer's count through
/// [`with_length_function`](TokenTextSplitter::with_length_function) for exact budgets.
///
/// Words are re-joined with single spaces, so line breaks inside the input are not preserved, and
/// a chunk that is not a verbatim substring of its source gets no `start_index`.
///
/// The default counts one token per word. Nexura's `WordTokenEstimator` assumes about 1.33 tokens
/// per word; pass `Arc::new(|t| (whitespace_token_length(t) as f64 * 1.33).round() as usize)` to
/// match it.
#[derive(Debug, Clone)]
pub struct TokenTextSplitter {
    /// Shared splitter options.
    pub config: SplitterConfig,
}

impl Default for TokenTextSplitter {
    fn default() -> Self {
        Self::new()
    }
}

impl TokenTextSplitter {
    /// Budget of 256 tokens with 32 tokens of overlap, counted by whitespace tokens.
    pub fn new() -> Self {
        let config = SplitterConfig {
            chunk_size: 256,
            chunk_overlap: 32,
            length_function: Arc::new(whitespace_token_length),
            ..SplitterConfig::default()
        };
        Self { config }
    }

    config_builders!();
}

impl TextSplitter for TokenTextSplitter {
    fn config(&self) -> &SplitterConfig {
        &self.config
    }

    fn split_text(&self, text: &str) -> Result<Vec<String>> {
        self.config.validate()?;
        let words: Vec<String> = text.split_whitespace().map(str::to_string).collect();
        Ok(merge_splits(&words, " ", &self.config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_budget_counts_whitespace_tokens() {
        let s = TokenTextSplitter::new().with_chunk_size(3).with_chunk_overlap(0);
        let out = s.split_text("one two three four five").unwrap();
        assert_eq!(out, vec!["one two three", "four five"]);
    }

    #[test]
    fn overlap_counts_tokens() {
        let s = TokenTextSplitter::new().with_chunk_size(3).with_chunk_overlap(1);
        let out = s.split_text("a b c d e").unwrap();
        assert_eq!(out, vec!["a b c", "c d e"]);
    }

    #[test]
    fn empty_and_whitespace_only_input() {
        let s = TokenTextSplitter::new();
        assert!(s.split_text("").unwrap().is_empty());
        assert!(s.split_text(" \n\t ").unwrap().is_empty());
    }

    #[test]
    fn custom_length_function_replaces_default() {
        // Count characters instead of words: budget 7 fits "ab cd" (5) but not "ab cd ef" (8).
        let s = TokenTextSplitter::new()
            .with_length_function(Arc::new(|t: &str| t.chars().count()))
            .with_chunk_size(7)
            .with_chunk_overlap(0);
        let out = s.split_text("ab cd ef gh").unwrap();
        assert_eq!(out, vec!["ab cd", "ef gh"]);
    }

    #[test]
    fn unicode_words_are_kept_intact() {
        let s = TokenTextSplitter::new().with_chunk_size(2).with_chunk_overlap(0);
        let out = s.split_text("日本語 テキスト 追加 語").unwrap();
        assert_eq!(out, vec!["日本語 テキスト", "追加 語"]);
    }

    #[test]
    fn start_index_omitted_when_chunk_is_not_a_source_substring() {
        // Words are re-joined with one space, so "a b" does not occur in "a  b".
        let s = TokenTextSplitter::new().with_add_start_index(true).with_chunk_size(10).with_chunk_overlap(0);
        let out = s.split_documents(&[nexura_core::Document::new("a  b")]).unwrap();
        assert_eq!(out[0].page_content, "a b");
        assert!(!out[0].metadata.contains_key("start_index"));
    }

    #[test]
    fn invalid_config_is_rejected() {
        assert!(TokenTextSplitter::new().with_chunk_size(0).split_text("a").is_err());
    }

    #[test]
    fn chunks_respect_budget() {
        let text = (0..50).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" ");
        let s = TokenTextSplitter::new().with_chunk_size(10).with_chunk_overlap(2);
        for chunk in s.split_text(&text).unwrap() {
            assert!(whitespace_token_length(&chunk) <= 10, "{chunk}");
        }
    }
}
