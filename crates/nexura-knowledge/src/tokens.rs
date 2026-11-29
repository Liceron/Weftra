//! Offline token estimators (ports of the Nexura Python estimators).

/// Estimates how many model tokens a text will occupy, without a real tokenizer.
pub trait TokenEstimator: Send + Sync {
    /// Estimated token count. `0` for the empty string, otherwise at least `1`.
    fn estimate_tokens(&self, text: &str) -> usize;
}

/// Language-aware heuristic estimator (the default).
///
/// Per character: CJK, Indic and Arabic scripts add 2 tokens each, emoji add 3, whitespace
/// flushes the current Latin run, punctuation flushes and adds 1, anything else extends the
/// Latin run. A flushed run of `n` chars adds `max(1, (n + 3) / 4)`.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeuristicTokenEstimator;

const PUNCTUATION: &str = ".,!?;:\"'()[]{}/\\-_@#%&*+=<>|`~^$";

fn flush(run: &mut usize, tokens: &mut usize) {
    if *run > 0 {
        *tokens += (*run).div_ceil(4).max(1);
        *run = 0;
    }
}

impl TokenEstimator for HeuristicTokenEstimator {
    fn estimate_tokens(&self, text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        let mut tokens = 0usize;
        let mut run = 0usize;
        for ch in text.chars() {
            let c = ch as u32;
            let is_cjk = (0x4E00..=0x9FFF).contains(&c)
                || (0x3400..=0x4DBF).contains(&c)
                || (0x20000..=0x2A6DF).contains(&c)
                || (0x3040..=0x309F).contains(&c)
                || (0x30A0..=0x30FF).contains(&c)
                || (0xAC00..=0xD7AF).contains(&c);
            let is_indic = (0x0900..=0x0DFF).contains(&c);
            let is_arabic = (0x0600..=0x06FF).contains(&c);
            let is_emoji = (0x1F300..=0x1F9FF).contains(&c) || (0x1F600..=0x1F64F).contains(&c) || (0x2600..=0x27BF).contains(&c);
            if is_cjk || is_indic || is_arabic {
                flush(&mut run, &mut tokens);
                tokens += 2;
            } else if is_emoji {
                flush(&mut run, &mut tokens);
                tokens += 3;
            } else if ch.is_whitespace() {
                flush(&mut run, &mut tokens);
            } else if PUNCTUATION.contains(ch) {
                flush(&mut run, &mut tokens);
                tokens += 1;
            } else {
                run += 1;
            }
        }
        flush(&mut run, &mut tokens);
        tokens.max(1)
    }
}

/// Character-ratio estimator: `max(1, int(chars / chars_per_token + 0.9))`.
#[derive(Debug, Clone, Copy)]
pub struct CharacterTokenEstimator {
    chars_per_token: f64,
}

impl CharacterTokenEstimator {
    /// `chars_per_token` is clamped to at least 1.0 (Python default 4.0).
    pub fn new(chars_per_token: f64) -> Self {
        Self { chars_per_token: chars_per_token.max(1.0) }
    }
}

impl Default for CharacterTokenEstimator {
    fn default() -> Self {
        Self::new(4.0)
    }
}

impl TokenEstimator for CharacterTokenEstimator {
    fn estimate_tokens(&self, text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        ((text.chars().count() as f64 / self.chars_per_token + 0.9) as usize).max(1)
    }
}

/// Whitespace word-ratio estimator: `max(1, int(words * ratio + 0.5))`, ratio default 1.33.
#[derive(Debug, Clone, Copy)]
pub struct WordTokenEstimator {
    tokens_per_word: f64,
}

impl WordTokenEstimator {
    /// `tokens_per_word` is clamped to at least 1.0.
    pub fn new(tokens_per_word: f64) -> Self {
        Self { tokens_per_word: tokens_per_word.max(1.0) }
    }
}

impl Default for WordTokenEstimator {
    fn default() -> Self {
        Self::new(1.33)
    }
}

impl TokenEstimator for WordTokenEstimator {
    fn estimate_tokens(&self, text: &str) -> usize {
        let words = text.split_whitespace().count();
        if words == 0 {
            return 0;
        }
        ((words as f64 * self.tokens_per_word + 0.5) as usize).max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_estimator_rounds_half_up() {
        let e = WordTokenEstimator::default();
        assert_eq!(e.estimate_tokens(""), 0);
        assert_eq!(e.estimate_tokens("   "), 0);
        assert_eq!(e.estimate_tokens("one"), 1); // int(1.33 + .5) = 1
        assert_eq!(e.estimate_tokens("one two"), 3); // int(2.66 + .5) = 3
        assert_eq!(e.estimate_tokens("a b c"), 4); // int(3.99 + .5) = 4
        assert_eq!(e.estimate_tokens(&"w ".repeat(100)), 133);
        assert_eq!(WordTokenEstimator::new(0.1).estimate_tokens("a b c"), 3); // ratio clamped to 1
    }

    #[test]
    fn character_estimator() {
        let e = CharacterTokenEstimator::default();
        assert_eq!(e.estimate_tokens(""), 0);
        assert_eq!(e.estimate_tokens("a"), 1);
        assert_eq!(e.estimate_tokens("abcd"), 1); // 1.0 + .9
        assert_eq!(e.estimate_tokens("abcde"), 2); // 1.25 + .9 = 2.15
        assert_eq!(e.estimate_tokens("héllo wörld!"), 3); // 12 chars -> 3.9
    }

    #[test]
    fn heuristic_estimator() {
        let e = HeuristicTokenEstimator;
        assert_eq!(e.estimate_tokens(""), 0);
        assert_eq!(e.estimate_tokens("hello"), 2); // 5 chars -> (5+3)/4
        assert_eq!(e.estimate_tokens("hello world"), 4);
        assert_eq!(e.estimate_tokens("a,b"), 3); // 1 + punct 1 + 1
        assert_eq!(e.estimate_tokens("你好"), 4);
        assert_eq!(e.estimate_tokens("😀"), 3);
        assert_eq!(e.estimate_tokens("   "), 1); // never zero for non-empty
        assert_eq!(e.estimate_tokens("नमस्ते"), 12); // 6 code points x 2
    }
}
