//! The f-string [`PromptTemplate`].

use std::collections::BTreeMap;

use nexura_core::{NexuraError, Result};
use serde::{Deserialize, Serialize};

use super::fstring::{self, Segment};
use super::Values;

/// A text template with `{variable}` fields.
///
/// Input variables are inferred from the template. Partial variables are fixed values bound at
/// construction time; they are removed from the required inputs and can be overridden by values
/// passed to [`format`](Self::format).
///
/// ```
/// use nexura_text::{PromptTemplate, prompt::values};
///
/// let t = PromptTemplate::new("Answer {tone}: {question}").unwrap();
/// assert_eq!(t.input_variables(), ["tone", "question"]);
/// let out = t.format(&values([("tone", "briefly"), ("question", "why?")])).unwrap();
/// assert_eq!(out, "Answer briefly: why?");
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "PromptTemplateRepr", into = "PromptTemplateRepr")]
pub struct PromptTemplate {
    template: String,
    segments: Vec<Segment>,
    input_variables: Vec<String>,
    partial_variables: BTreeMap<String, String>,
}

impl PromptTemplate {
    /// Parse a template. Input variables are the distinct `{name}` fields in order.
    pub fn new(template: impl Into<String>) -> Result<Self> {
        let template = template.into();
        let segments = fstring::parse(&template)?;
        let input_variables = fstring::field_names(&segments);
        Ok(Self { template, segments, input_variables, partial_variables: BTreeMap::new() })
    }

    /// The raw template text.
    pub fn template(&self) -> &str {
        &self.template
    }

    /// Variables that must be supplied to [`format`](Self::format).
    pub fn input_variables(&self) -> &[String] {
        &self.input_variables
    }

    /// Variables bound in advance.
    pub fn partial_variables(&self) -> &BTreeMap<String, String> {
        &self.partial_variables
    }

    /// Bind `name` to `value` in advance. The variable stops being a required input.
    ///
    /// Errors when the template has no `{name}` field, which usually means a typo.
    pub fn with_partial(mut self, name: impl Into<String>, value: impl Into<String>) -> Result<Self> {
        let name = name.into();
        if !self.input_variables.contains(&name) {
            return Err(NexuraError::validation(format!(
                "partial variable '{name}' does not appear in the template"
            )));
        }
        self.input_variables.retain(|n| n != &name);
        self.partial_variables.insert(name, value.into());
        Ok(self)
    }

    /// Render the template. Values passed here take precedence over partial variables.
    ///
    /// Errors listing every required variable that has no value.
    pub fn format(&self, values: &Values) -> Result<String> {
        fstring::render(&self.segments, |name| {
            values.get(name).or_else(|| self.partial_variables.get(name)).map(String::as_str)
        })
    }
}

/// Serialized form: the template text and its partial variables. Inputs are re-derived on load.
#[derive(Debug, Serialize, Deserialize)]
struct PromptTemplateRepr {
    template: String,
    #[serde(default)]
    partial_variables: BTreeMap<String, String>,
}

impl From<PromptTemplate> for PromptTemplateRepr {
    fn from(t: PromptTemplate) -> Self {
        Self { template: t.template, partial_variables: t.partial_variables }
    }
}

impl TryFrom<PromptTemplateRepr> for PromptTemplate {
    type Error = NexuraError;

    fn try_from(repr: PromptTemplateRepr) -> Result<Self> {
        let mut t = PromptTemplate::new(repr.template)?;
        for (name, value) in repr.partial_variables {
            t = t.with_partial(name, value)?;
        }
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::values;

    #[test]
    fn infers_input_variables_in_order() {
        let t = PromptTemplate::new("{b} then {a} and {b}").unwrap();
        assert_eq!(t.input_variables(), ["b", "a"]);
    }

    #[test]
    fn no_variables_formats_literally() {
        let t = PromptTemplate::new("just {{text}}").unwrap();
        assert!(t.input_variables().is_empty());
        assert_eq!(t.format(&Values::new()).unwrap(), "just {text}");
    }

    #[test]
    fn formats_with_values() {
        let t = PromptTemplate::new("{greeting}, {name}!").unwrap();
        let out = t.format(&values([("greeting", "Hello"), ("name", "Ada")])).unwrap();
        assert_eq!(out, "Hello, Ada!");
    }

    #[test]
    fn extra_values_are_ignored() {
        let t = PromptTemplate::new("{a}").unwrap();
        assert_eq!(t.format(&values([("a", "1"), ("zzz", "2")])).unwrap(), "1");
    }

    #[test]
    fn missing_variables_are_an_error() {
        let t = PromptTemplate::new("{a} {b}").unwrap();
        let err = t.format(&values([("a", "x")])).unwrap_err();
        assert_eq!(err.code(), "VALIDATION_ERROR");
        assert!(err.to_string().contains("b"));
    }

    #[test]
    fn empty_string_value_is_still_a_value() {
        let t = PromptTemplate::new("[{a}]").unwrap();
        assert_eq!(t.format(&values([("a", "")])).unwrap(), "[]");
    }

    #[test]
    fn partial_variables_fill_in_and_leave_inputs() {
        let t = PromptTemplate::new("{lang}: {text}").unwrap().with_partial("lang", "fr").unwrap();
        assert_eq!(t.input_variables(), ["text"]);
        assert_eq!(t.partial_variables()["lang"], "fr");
        assert_eq!(t.format(&values([("text", "bonjour")])).unwrap(), "fr: bonjour");
    }

    #[test]
    fn explicit_value_overrides_partial() {
        let t = PromptTemplate::new("{lang}").unwrap().with_partial("lang", "fr").unwrap();
        assert_eq!(t.format(&values([("lang", "de")])).unwrap(), "de");
    }

    #[test]
    fn partial_for_unknown_variable_is_rejected() {
        let err = PromptTemplate::new("{a}").unwrap().with_partial("typo", "x").unwrap_err();
        assert!(err.to_string().contains("typo"));
    }

    #[test]
    fn invalid_syntax_fails_at_construction() {
        assert!(PromptTemplate::new("{a:>3}").is_err());
        assert!(PromptTemplate::new("{open").is_err());
    }

    #[test]
    fn unicode_values_and_literals() {
        let t = PromptTemplate::new("説明: {text} — {{done}}").unwrap();
        assert_eq!(t.format(&values([("text", "日本語")])).unwrap(), "説明: 日本語 — {done}");
    }

    #[test]
    fn serde_round_trip_keeps_partials_and_inputs() {
        let t = PromptTemplate::new("{lang}: {text}").unwrap().with_partial("lang", "en").unwrap();
        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json, serde_json::json!({"template": "{lang}: {text}", "partial_variables": {"lang": "en"}}));
        let back: PromptTemplate = serde_json::from_value(json).unwrap();
        assert_eq!(back, t);
        assert_eq!(back.input_variables(), ["text"]);
    }

    #[test]
    fn deserialize_rejects_invalid_template() {
        let bad = serde_json::json!({"template": "{x.y}"});
        assert!(serde_json::from_value::<PromptTemplate>(bad).is_err());
        let bad_partial = serde_json::json!({"template": "a", "partial_variables": {"zz": "1"}});
        assert!(serde_json::from_value::<PromptTemplate>(bad_partial).is_err());
    }
}
