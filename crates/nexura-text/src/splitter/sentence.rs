//! Rule-based sentence splitter.

use nexura_core::Result;

use super::{merge_splits, SplitterConfig, TextSplitter};

/// Words whose trailing period does not end a sentence (lowercase, without the period).
const ABBREVIATIONS: &[&str] = &[
    "mr", "mrs", "ms", "dr", "prof", "sr", "jr", "st", "vs", "etc", "e.g", "i.e", "fig", "inc", "ltd", "co",
];

/// Splits text into sentences with simple rules, then packs them into chunks.
///
/// A sentence ends at `.`, `!` or `?` (optionally followed by closing quotes or brackets) when
/// the terminator is followed by whitespace or the end of text. Known abbreviations, single
/// initials and decimal numbers do not end sentences. A blank line always ends a sentence.
/// This is a heuristic, not a linguistic model.
#[derive(Debug, Clone)]
pub struct SentenceSplitter {
    /// Shared splitter options (chunks are measured in sentences joined by spaces).
    pub config: SplitterConfig,
}

impl Default for SentenceSplitter {
    fn default() -> Self {
        Self::new()
    }
}

impl SentenceSplitter {
    /// Chunks of up to 1000 characters with no overlap.
    pub fn new() -> Self {
        let config = SplitterConfig { chunk_size: 1000, chunk_overlap: 0, ..SplitterConfig::default() };
        Self { config }
    }

    config_builders!();

    /// Segment `text` into trimmed sentences. Empty sentences are dropped.
    pub fn sentences(text: &str) -> Vec<String> {
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let mut out = Vec::new();
        let mut start = 0usize; // byte offset where the current sentence begins
        let mut i = 0usize;
        let push = |out: &mut Vec<String>, from: usize, to: usize| {
            let piece = text[from..to].trim();
            if !piece.is_empty() {
                out.push(piece.to_string());
            }
        };

        while i < chars.len() {
            let (byte, c) = chars[i];
            // A blank line is a hard sentence boundary.
            if c == '\n' && chars.get(i + 1).is_some_and(|&(_, n)| n == '\n' || n == '\r') {
                push(&mut out, start, byte);
                let mut j = i;
                while j < chars.len() && chars[j].1.is_whitespace() {
                    j += 1;
                }
                start = chars.get(j).map_or(text.len(), |&(b, _)| b);
                i = j;
                continue;
            }
            if !is_terminator(c) {
                i += 1;
                continue;
            }
            // Run of terminators ("?!", "...").
            let mut last_term = i;
            while last_term + 1 < chars.len() && is_terminator(chars[last_term + 1].1) {
                last_term += 1;
            }
            // Closing quotes or brackets that stay with the sentence.
            let mut end = last_term;
            while end + 1 < chars.len() && matches!(chars[end + 1].1, '"' | '\'' | ')' | ']' | '”' | '’') {
                end += 1;
            }
            // CJK full stops end a sentence without trailing whitespace. Latin terminators need
            // whitespace (or the end of text) after them, which keeps "3.14" intact.
            let cjk = matches!(c, '。' | '！' | '？');
            let at_boundary = cjk || chars.get(end + 1).is_none_or(|&(_, n)| n.is_whitespace());
            let is_abbrev = c == '.' && last_term == i && at_end_of_sentence_word(text, byte);
            if at_boundary && !is_abbrev {
                let end_byte = chars.get(end + 1).map_or(text.len(), |&(b, _)| b);
                push(&mut out, start, end_byte);
                start = end_byte;
            }
            i = end + 1;
        }
        push(&mut out, start, text.len());
        out
    }
}

fn is_terminator(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '。' | '！' | '？')
}

/// True when the word ending right before the period at `byte` is an abbreviation or a single
/// initial, in which case the period does not end a sentence.
fn at_end_of_sentence_word(text: &str, period_byte: usize) -> bool {
    let before = &text[..period_byte];
    let word = before.rsplit(|c: char| c.is_whitespace()).next().unwrap_or("");
    let lower = word.to_lowercase();
    if ABBREVIATIONS.contains(&lower.as_str()) {
        return true;
    }
    // A single capital letter ("J. Smith") is an initial. "I" and "A" are words, so they end
    // sentences like any other word.
    let initial = word.chars().count() == 1 && word.chars().all(|c| c.is_alphabetic());
    initial && word != "I" && word != "A"
}

impl TextSplitter for SentenceSplitter {
    fn config(&self) -> &SplitterConfig {
        &self.config
    }

    fn split_text(&self, text: &str) -> Result<Vec<String>> {
        self.config.validate()?;
        let sentences = Self::sentences(text);
        Ok(merge_splits(&sentences, " ", &self.config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_basic_sentences() {
        let out = SentenceSplitter::sentences("Hello there. How are you? I am fine! Thanks.");
        assert_eq!(out, vec!["Hello there.", "How are you?", "I am fine!", "Thanks."]);
    }

    #[test]
    fn empty_input_has_no_sentences() {
        assert!(SentenceSplitter::sentences("").is_empty());
        assert!(SentenceSplitter::sentences("   \n  ").is_empty());
    }

    #[test]
    fn abbreviations_do_not_split() {
        let out = SentenceSplitter::sentences("Dr. Smith went home. Mr. Jones stayed.");
        assert_eq!(out, vec!["Dr. Smith went home.", "Mr. Jones stayed."]);
    }

    #[test]
    fn pronoun_i_and_no_end_sentences() {
        let out = SentenceSplitter::sentences("I said no. He left. Then I. Next one.");
        assert_eq!(out, vec!["I said no.", "He left.", "Then I.", "Next one."]);
    }

    #[test]
    fn initials_do_not_split() {
        let out = SentenceSplitter::sentences("J. Smith wrote it. Done.");
        assert_eq!(out, vec!["J. Smith wrote it.", "Done."]);
    }

    #[test]
    fn decimals_do_not_split() {
        let out = SentenceSplitter::sentences("Pi is 3.14 roughly. Yes.");
        assert_eq!(out, vec!["Pi is 3.14 roughly.", "Yes."]);
    }

    #[test]
    fn ellipsis_and_closing_quotes_stay_together() {
        let out = SentenceSplitter::sentences("He said \"stop.\" Then left... Gone.");
        assert_eq!(out, vec!["He said \"stop.\"", "Then left...", "Gone."]);
    }

    #[test]
    fn blank_line_is_a_boundary() {
        let out = SentenceSplitter::sentences("first part without period\n\nsecond part");
        assert_eq!(out, vec!["first part without period", "second part"]);
    }

    #[test]
    fn unicode_sentences() {
        let out = SentenceSplitter::sentences("これは文です。 次の文！ héllo wörld.");
        assert_eq!(out, vec!["これは文です。", "次の文！", "héllo wörld."]);
    }

    #[test]
    fn split_text_packs_sentences_under_budget() {
        // Sentence lengths: 13, 18, 14. Budget 40 fits the first two (13 + 1 + 18 = 32).
        let s = SentenceSplitter::new().with_chunk_size(40).with_chunk_overlap(0);
        let out = s.split_text("One is short. Two is also short. Three is here.").unwrap();
        assert_eq!(out, vec!["One is short. Two is also short.", "Three is here."]);
    }

    #[test]
    fn split_text_empty_and_invalid_config() {
        let s = SentenceSplitter::new();
        assert!(s.split_text("").unwrap().is_empty());
        assert!(SentenceSplitter::new().with_chunk_size(0).split_text("x.").is_err());
    }
}
