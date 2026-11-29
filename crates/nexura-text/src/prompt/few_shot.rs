//! Few-shot prompt templates: formatted examples between a prefix and a suffix.

use std::collections::BTreeMap;

use nexura_core::{NexuraError, Result};
use serde::{Deserialize, Serialize};

use super::{PromptTemplate, Values};

/// One example: field name to value, rendered through the example prompt.
pub type Example = BTreeMap<String, String>;

/// A prompt made of an optional prefix, a list of formatted examples and a suffix
/// (LangChain `FewShotPromptTemplate`).
///
/// The prefix and suffix are templates whose variables are supplied at format time. Each example
/// is rendered with `example_prompt`. The non-empty pieces are joined with `example_separator`
/// (default `"\n\n"`).
///
/// ```
/// use nexura_text::{FewShotPromptTemplate, PromptTemplate, prompt::values};
/// use std::collections::BTreeMap;
///
/// let example_prompt = PromptTemplate::new("Q: {q}\nA: {a}").unwrap();
/// let mut ex = BTreeMap::new();
/// ex.insert("q".to_string(), "2+2?".to_string());
/// ex.insert("a".to_string(), "4".to_string());
/// let fs = FewShotPromptTemplate::new(example_prompt, "Q: {question}\nA:")
///     .unwrap()
///     .with_examples(vec![ex]);
/// let out = fs.format(&values([("question", "3+3?")])).unwrap();
/// assert_eq!(out, "Q: 2+2?\nA: 4\n\nQ: 3+3?\nA:");
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct FewShotPromptTemplate {
    examples: Vec<Example>,
    example_prompt: PromptTemplate,
    prefix: Option<PromptTemplate>,
    suffix: PromptTemplate,
    example_separator: String,
}

impl FewShotPromptTemplate {
    /// Start a few-shot template with `example_prompt` for each example and `suffix` at the end.
    pub fn new(example_prompt: PromptTemplate, suffix: impl Into<String>) -> Result<Self> {
        Ok(Self {
            examples: Vec::new(),
            example_prompt,
            prefix: None,
            suffix: PromptTemplate::new(suffix)?,
            example_separator: "\n\n".to_string(),
        })
    }

    /// Replace the examples.
    pub fn with_examples(mut self, examples: Vec<Example>) -> Self {
        self.examples = examples;
        self
    }

    /// Append one example.
    pub fn with_example(mut self, example: Example) -> Self {
        self.examples.push(example);
        self
    }

    /// Set the text placed before the examples.
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Result<Self> {
        self.prefix = Some(PromptTemplate::new(prefix)?);
        Ok(self)
    }

    /// Set the string placed between pieces (default `"\n\n"`).
    pub fn with_example_separator(mut self, separator: impl Into<String>) -> Self {
        self.example_separator = separator.into();
        self
    }

    /// The examples in order.
    pub fn examples(&self) -> &[Example] {
        &self.examples
    }

    /// Variables required by the prefix and suffix, in order, without duplicates.
    pub fn input_variables(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let prefix_vars = self.prefix.iter().flat_map(|p| p.input_variables().iter());
        for name in prefix_vars.chain(self.suffix.input_variables().iter()) {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    }

    /// Render the prefix, every example, and the suffix.
    ///
    /// Errors when the prefix or suffix lacks a value, or when an example lacks a field the
    /// example prompt needs.
    pub fn format(&self, values: &Values) -> Result<String> {
        let mut pieces: Vec<String> = Vec::new();
        if let Some(prefix) = &self.prefix {
            pieces.push(prefix.format(values)?);
        }
        for (index, example) in self.examples.iter().enumerate() {
            let example_values: Values = example.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let rendered = self.example_prompt.format(&example_values).map_err(|e| {
                NexuraError::validation(format!("example {index}: {e}"))
            })?;
            pieces.push(rendered);
        }
        pieces.push(self.suffix.format(values)?);
        Ok(pieces.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(&self.example_separator))
    }
}

/// Serialized form of a few-shot template.
#[derive(Debug, Serialize, Deserialize)]
struct FewShotRepr {
    example_prompt: PromptTemplate,
    suffix: String,
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default = "default_separator")]
    example_separator: String,
    #[serde(default)]
    examples: Vec<Example>,
}

fn default_separator() -> String {
    "\n\n".to_string()
}

impl From<FewShotPromptTemplate> for FewShotRepr {
    fn from(fs: FewShotPromptTemplate) -> Self {
        Self {
            example_prompt: fs.example_prompt,
            suffix: fs.suffix.template().to_string(),
            prefix: fs.prefix.map(|p| p.template().to_string()),
            example_separator: fs.example_separator,
            examples: fs.examples,
        }
    }
}

impl TryFrom<FewShotRepr> for FewShotPromptTemplate {
    type Error = NexuraError;

    fn try_from(repr: FewShotRepr) -> Result<Self> {
        let mut fs = FewShotPromptTemplate::new(repr.example_prompt, repr.suffix)?
            .with_examples(repr.examples)
            .with_example_separator(repr.example_separator);
        if let Some(prefix) = repr.prefix {
            fs = fs.with_prefix(prefix)?;
        }
        Ok(fs)
    }
}

impl Serialize for FewShotPromptTemplate {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        FewShotRepr::from(self.clone()).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FewShotPromptTemplate {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let repr = FewShotRepr::deserialize(deserializer)?;
        FewShotPromptTemplate::try_from(repr).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::values;

    fn example(pairs: &[(&str, &str)]) -> Example {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn qa() -> FewShotPromptTemplate {
        FewShotPromptTemplate::new(PromptTemplate::new("Input: {input}\nOutput: {output}").unwrap(), "Input: {q}\nOutput:")
            .unwrap()
    }

    #[test]
    fn no_examples_renders_only_suffix() {
        assert_eq!(qa().format(&values([("q", "x")])).unwrap(), "Input: x\nOutput:");
    }

    #[test]
    fn examples_are_rendered_between_prefix_and_suffix() {
        let fs = qa()
            .with_prefix("Translate.")
            .unwrap()
            .with_example(example(&[("input", "hi"), ("output", "salut")]))
            .with_example(example(&[("input", "bye"), ("output", "adieu")]));
        let out = fs.format(&values([("q", "thanks")])).unwrap();
        assert_eq!(
            out,
            "Translate.\n\nInput: hi\nOutput: salut\n\nInput: bye\nOutput: adieu\n\nInput: thanks\nOutput:"
        );
    }

    #[test]
    fn custom_separator_is_used() {
        let fs = qa()
            .with_example_separator("\n---\n")
            .with_example(example(&[("input", "a"), ("output", "b")]));
        let out = fs.format(&values([("q", "c")])).unwrap();
        assert_eq!(out, "Input: a\nOutput: b\n---\nInput: c\nOutput:");
    }

    #[test]
    fn empty_prefix_is_skipped() {
        let fs = qa().with_prefix("").unwrap();
        assert_eq!(fs.format(&values([("q", "x")])).unwrap(), "Input: x\nOutput:");
    }

    #[test]
    fn input_variables_come_from_prefix_and_suffix() {
        let fs = qa().with_prefix("About {topic}").unwrap();
        assert_eq!(fs.input_variables(), vec!["topic", "q"]);
    }

    #[test]
    fn missing_suffix_value_is_an_error() {
        assert!(qa().format(&Values::new()).is_err());
    }

    #[test]
    fn example_missing_field_is_reported_with_index() {
        let fs = qa().with_example(example(&[("input", "only input")]));
        let err = fs.format(&values([("q", "x")])).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("example 0"), "{msg}");
        assert!(msg.contains("output"), "{msg}");
    }

    #[test]
    fn unicode_examples() {
        let fs = qa().with_example(example(&[("input", "猫"), ("output", "cat")]));
        let out = fs.format(&values([("q", "犬")])).unwrap();
        assert!(out.contains("Input: 猫\nOutput: cat"));
        assert!(out.ends_with("Input: 犬\nOutput:"));
    }

    #[test]
    fn serde_round_trip() {
        let fs = qa()
            .with_prefix("P {topic}")
            .unwrap()
            .with_example(example(&[("input", "a"), ("output", "b")]));
        let json = serde_json::to_value(&fs).unwrap();
        assert_eq!(json["suffix"], "Input: {q}\nOutput:");
        assert_eq!(json["prefix"], "P {topic}");
        let back: FewShotPromptTemplate = serde_json::from_value(json).unwrap();
        assert_eq!(back, fs);
    }

    #[test]
    fn deserialize_rejects_bad_suffix() {
        let json = serde_json::json!({
            "example_prompt": {"template": "{a}"},
            "suffix": "{bad.attr}",
        });
        assert!(serde_json::from_value::<FewShotPromptTemplate>(json).is_err());
    }
}
