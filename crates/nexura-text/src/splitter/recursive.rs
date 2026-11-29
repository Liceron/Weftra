//! Recursive splitter: tries coarse separators first and falls back to finer ones.

use nexura_core::Result;
use regex::Regex;

use super::{merge_splits, separator_regex, split_chars, split_on, KeepSeparator, SplitterConfig, TextSplitter};

/// Source languages with separator presets for [`RecursiveCharacterTextSplitter::for_language`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    /// Rust source: item keywords at line starts, then blank lines, lines and words.
    Rust,
    /// Python source: `class` / `def` boundaries, then blank lines, lines and words.
    Python,
    /// JavaScript / TypeScript source: declarations and control keywords at line starts.
    JavaScript,
    /// Markdown: ATX headings, code fences and thematic breaks (regex separators).
    Markdown,
    /// HTML markup kept as text (tags are not parsed; use the HTML loader to strip tags).
    Html,
}

impl Language {
    /// The ordered separator list for this language and whether the entries are regexes.
    pub fn separators(self) -> (Vec<&'static str>, bool) {
        match self {
            Language::Rust => (
                vec![
                    "\nfn ", "\nimpl ", "\nstruct ", "\nenum ", "\nmod ", "\ntrait ", "\nmatch ", "\nif ", "\nfor ",
                    "\nwhile ", "\nloop ", "\n\n", "\n", " ", "",
                ],
                false,
            ),
            Language::Python => (vec!["\nclass ", "\ndef ", "\n\tdef ", "\n\n", "\n", " ", ""], false),
            Language::JavaScript => (
                vec![
                    "\nfunction ", "\nclass ", "\nconst ", "\nlet ", "\nvar ", "\nexport ", "\nif ", "\nfor ", "\nwhile ",
                    "\nswitch ", "\n\n", "\n", " ", "",
                ],
                false,
            ),
            Language::Markdown => (
                vec![r"\n#{1,6} ", "```\n", r"\n\*\*\*+\n", r"\n---+\n", r"\n___+\n", "\n\n", "\n", " ", ""],
                true,
            ),
            Language::Html => (
                vec![
                    "</div>", "</section>", "</article>", "</table>", "</ul>", "</ol>", "</p>", "<br>", "</li>",
                    "</h1>", "</h2>", "</h3>", "\n\n", "\n", " ", "",
                ],
                false,
            ),
        }
    }
}

/// One compiled separator. An empty separator (`regex` is `None`) means "split into characters".
#[derive(Debug, Clone)]
struct Pattern {
    raw: String,
    regex: Option<Regex>,
}

impl Pattern {
    fn is_empty(&self) -> bool {
        self.regex.is_none()
    }

    fn matches(&self, text: &str) -> bool {
        self.regex.as_ref().is_some_and(|re| re.is_match(text))
    }
}

/// Splits on the first separator that occurs in the text, recursing into oversized pieces with
/// the remaining (finer) separators. LangChain `RecursiveCharacterTextSplitter`.
#[derive(Debug, Clone)]
pub struct RecursiveCharacterTextSplitter {
    /// Shared splitter options.
    pub config: SplitterConfig,
    raw: Vec<String>,
    patterns: Vec<Pattern>,
    is_separator_regex: bool,
    keep_separator: KeepSeparator,
}

impl Default for RecursiveCharacterTextSplitter {
    fn default() -> Self {
        Self::new()
    }
}

impl RecursiveCharacterTextSplitter {
    /// Separators `["\n\n", "\n", " ", ""]`, literal, separators kept at the start of pieces.
    pub fn new() -> Self {
        Self::with_separators(vec!["\n\n".into(), "\n".into(), " ".into(), "".into()], false)
            .expect("default separators are valid literals")
    }

    /// Use custom separators, tried in order. With `is_regex`, each entry is a regular expression.
    pub fn with_separators(separators: Vec<String>, is_regex: bool) -> Result<Self> {
        let patterns = compile(&separators, is_regex)?;
        Ok(Self {
            config: SplitterConfig::default(),
            raw: separators,
            patterns,
            is_separator_regex: is_regex,
            keep_separator: KeepSeparator::Start,
        })
    }

    /// Separator preset for a language.
    pub fn for_language(language: Language) -> Result<Self> {
        let (seps, is_regex) = language.separators();
        Self::with_separators(seps.into_iter().map(str::to_string).collect(), is_regex)
    }

    config_builders!();

    /// Choose where separators are kept (default: [`KeepSeparator::Start`]).
    pub fn with_keep_separator(mut self, keep: KeepSeparator) -> Self {
        self.keep_separator = keep;
        self
    }

    /// The configured separators, in priority order.
    pub fn separators(&self) -> &[String] {
        &self.raw
    }

    fn split_inner(&self, text: &str, seps: &[Pattern]) -> Vec<String> {
        // Pick the first separator that occurs in the text. An empty separator ends the search
        // and splits into characters. With no match, fall back to the last separator.
        let mut chosen = seps.last();
        let mut finer: &[Pattern] = &[];
        for (i, pattern) in seps.iter().enumerate() {
            if pattern.is_empty() {
                chosen = Some(pattern);
                finer = &[];
                break;
            }
            if pattern.matches(text) {
                chosen = Some(pattern);
                finer = &seps[i + 1..];
                break;
            }
        }

        let splits = match chosen.and_then(|p| p.regex.as_ref()) {
            Some(re) => split_on(text, re, self.keep_separator),
            None => split_chars(text),
        };

        let joiner = match chosen {
            Some(p) if self.keep_separator == KeepSeparator::Off && !self.is_separator_regex => p.raw.as_str(),
            _ => "",
        };

        let mut final_chunks = Vec::new();
        let mut good: Vec<String> = Vec::new();
        for split in splits {
            if self.config.len(&split) < self.config.chunk_size {
                good.push(split);
                continue;
            }
            if !good.is_empty() {
                final_chunks.extend(merge_splits(&good, joiner, &self.config));
                good.clear();
            }
            if finer.is_empty() {
                final_chunks.push(split);
            } else {
                final_chunks.extend(self.split_inner(&split, finer));
            }
        }
        if !good.is_empty() {
            final_chunks.extend(merge_splits(&good, joiner, &self.config));
        }
        final_chunks
    }
}

fn compile(separators: &[String], is_regex: bool) -> Result<Vec<Pattern>> {
    separators
        .iter()
        .map(|sep| {
            let regex = if sep.is_empty() { None } else { Some(separator_regex(sep, is_regex)?) };
            Ok(Pattern { raw: sep.clone(), regex })
        })
        .collect()
}

impl TextSplitter for RecursiveCharacterTextSplitter {
    fn config(&self) -> &SplitterConfig {
        &self.config
    }

    fn split_text(&self, text: &str) -> Result<Vec<String>> {
        self.config.validate()?;
        Ok(self.split_inner(text, &self.patterns))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexura_core::Document;

    fn small(size: usize, overlap: usize) -> RecursiveCharacterTextSplitter {
        RecursiveCharacterTextSplitter::new().with_chunk_size(size).with_chunk_overlap(overlap)
    }

    #[test]
    fn default_separators_are_paragraph_line_word_char() {
        let s = RecursiveCharacterTextSplitter::new();
        assert_eq!(s.separators(), &["\n\n", "\n", " ", ""]);
    }

    #[test]
    fn prefers_paragraph_boundaries() {
        let s = small(25, 0);
        let out = s.split_text("first paragraph here.\n\nsecond paragraph here.").unwrap();
        assert_eq!(out, vec!["first paragraph here.", "second paragraph here."]);
    }

    #[test]
    fn falls_back_to_words_then_characters() {
        let s = small(5, 0);
        let out = s.split_text("alpha beta gamma").unwrap();
        assert!(out.iter().all(|c| c.chars().count() <= 5), "{out:?}");
        assert_eq!(out.concat().replace(' ', ""), "alphabetagamma");

        let long = "abcdefghijklmnop";
        let out = s.split_text(long).unwrap();
        assert!(out.iter().all(|c| c.chars().count() <= 5));
        assert_eq!(out.concat(), long);
    }

    #[test]
    fn empty_and_whitespace_input() {
        let s = small(10, 0);
        assert!(s.split_text("").unwrap().is_empty());
        assert!(s.split_text("   \n\n  ").unwrap().is_empty());
    }

    #[test]
    fn chunks_never_exceed_size_for_plain_text() {
        let text = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(20);
        let s = small(40, 10);
        let out = s.split_text(&text).unwrap();
        assert!(out.len() > 5);
        assert!(out.iter().all(|c| c.chars().count() <= 40), "{out:?}");
    }

    #[test]
    fn overlap_is_applied_between_chunks() {
        let s = small(12, 6);
        let out = s.split_text("one two three four five six").unwrap();
        assert!(out.len() >= 2);
        let first_words: Vec<&str> = out[0].split(' ').collect();
        let second_words: Vec<&str> = out[1].split(' ').collect();
        assert!(first_words.last().is_some_and(|w| second_words.contains(w)), "{out:?}");
    }

    #[test]
    fn unicode_is_split_on_char_boundaries() {
        let s = small(3, 0);
        let out = s.split_text("日本語のテキスト").unwrap();
        assert!(out.iter().all(|c| c.chars().count() <= 3));
        assert_eq!(out.concat(), "日本語のテキスト");
    }

    #[test]
    fn keep_separator_end_keeps_matches_on_previous_piece() {
        let s = RecursiveCharacterTextSplitter::with_separators(vec!["\n".into(), "".into()], false)
            .unwrap()
            .with_keep_separator(KeepSeparator::End)
            .with_chunk_size(4)
            .with_chunk_overlap(0);
        let out = s.split_text("aa\nbb\ncc").unwrap();
        assert_eq!(out, vec!["aa", "bb", "cc"]);
    }

    #[test]
    fn keep_separator_off_drops_separators() {
        let s = RecursiveCharacterTextSplitter::with_separators(vec!["|".into(), "".into()], false)
            .unwrap()
            .with_keep_separator(KeepSeparator::Off)
            .with_chunk_size(100)
            .with_chunk_overlap(0);
        // The separator is removed; pieces re-join with the literal separator.
        assert_eq!(s.split_text("a|b|c").unwrap(), vec!["a|b|c"]);
    }

    #[test]
    fn regex_separators_are_matched() {
        let s = RecursiveCharacterTextSplitter::with_separators(vec![r"\d+".into(), "".into()], true)
            .unwrap()
            .with_chunk_size(5)
            .with_chunk_overlap(0);
        let out = s.split_text("abc12defgh345ij").unwrap();
        assert!(out.iter().all(|c| c.chars().count() <= 5), "{out:?}");
        assert!(out.iter().any(|c| c.starts_with("12")), "{out:?}");
    }

    #[test]
    fn invalid_regex_is_rejected_at_construction() {
        assert!(RecursiveCharacterTextSplitter::with_separators(vec!["(".into()], true).is_err());
    }

    #[test]
    fn python_preset_splits_on_def_and_class() {
        let src = "class A:\n    pass\n\ndef f():\n    return 1\n\ndef g():\n    return 2\n";
        let s = RecursiveCharacterTextSplitter::for_language(Language::Python)
            .unwrap()
            .with_chunk_size(30)
            .with_chunk_overlap(0);
        let out = s.split_text(src).unwrap();
        assert!(out.iter().any(|c| c.starts_with("def f")), "{out:?}");
        assert!(out.iter().any(|c| c.starts_with("def g")), "{out:?}");
    }

    #[test]
    fn rust_preset_splits_on_fn_items() {
        let src = "fn a() -> u8 {\n    1\n}\n\nfn b() -> u8 {\n    2\n}\n";
        let s = RecursiveCharacterTextSplitter::for_language(Language::Rust)
            .unwrap()
            .with_chunk_size(20)
            .with_chunk_overlap(0);
        let out = s.split_text(src).unwrap();
        assert!(out.iter().any(|c| c.starts_with("fn b")), "{out:?}");
    }

    #[test]
    fn javascript_preset_splits_on_function() {
        let src = "const x = 1;\nfunction foo() {\n  return x;\n}\nfunction bar() {}\n";
        let s = RecursiveCharacterTextSplitter::for_language(Language::JavaScript)
            .unwrap()
            .with_chunk_size(25)
            .with_chunk_overlap(0);
        let out = s.split_text(src).unwrap();
        assert!(out.iter().any(|c| c.starts_with("function bar")), "{out:?}");
    }

    #[test]
    fn markdown_preset_splits_on_headings() {
        let src = "# Title\nintro text\n\n## Section\nbody text here\n";
        let s = RecursiveCharacterTextSplitter::for_language(Language::Markdown)
            .unwrap()
            .with_chunk_size(20)
            .with_chunk_overlap(0);
        let out = s.split_text(src).unwrap();
        assert!(out.iter().any(|c| c.starts_with("## Section")), "{out:?}");
    }

    #[test]
    fn html_preset_splits_on_block_closers() {
        let src = "<div>one</div><div>two</div><div>three</div>";
        let s = RecursiveCharacterTextSplitter::for_language(Language::Html)
            .unwrap()
            .with_chunk_size(20)
            .with_chunk_overlap(0);
        let out = s.split_text(src).unwrap();
        assert!(out.len() >= 2, "{out:?}");
        assert!(out.iter().all(|c| c.chars().count() <= 20));
    }

    #[test]
    fn split_documents_preserves_metadata() {
        let s = small(12, 0).with_add_start_index(true);
        let docs = vec![
            Document::new("alpha beta gamma delta").with_metadata("source", "a.txt".into()),
            Document::new("epsilon").with_metadata("source", "b.txt".into()),
        ];
        let out = s.split_documents(&docs).unwrap();
        assert!(out.len() >= 3);
        assert!(out.iter().take(out.len() - 1).all(|d| d.metadata["source"] == "a.txt"));
        assert_eq!(out.last().unwrap().metadata["source"], "b.txt");
        assert_eq!(out[0].metadata["start_index"], 0);
    }
}
