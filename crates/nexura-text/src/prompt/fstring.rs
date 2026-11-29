//! Parsing and rendering of f-string style templates with plain `{name}` fields.

use nexura_core::{NexuraError, Result};

/// One piece of a parsed template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Segment {
    Literal(String),
    Field(String),
}

/// Split a template into literal text and variable fields.
pub(crate) fn parse(template: &str) -> Result<Vec<Segment>> {
    let mut segments = Vec::new();
    let mut literal = String::new();
    let mut chars = template.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                literal.push('{');
            }
            '{' => {
                let mut name = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some('{') => {
                            return Err(NexuraError::validation(format!(
                                "unexpected '{{' inside field '{{{name}'; escape literal braces as '{{{{'"
                            )));
                        }
                        Some(ch) => name.push(ch),
                        None => {
                            return Err(NexuraError::validation(format!(
                                "unclosed field '{{{name}' in template (use '{{{{' for a literal '{{')"
                            )));
                        }
                    }
                }
                validate_name(&name)?;
                if !literal.is_empty() {
                    segments.push(Segment::Literal(std::mem::take(&mut literal)));
                }
                segments.push(Segment::Field(name));
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                literal.push('}');
            }
            '}' => {
                return Err(NexuraError::validation(
                    "single '}' in template (use '}}' for a literal '}')",
                ));
            }
            other => literal.push(other),
        }
    }
    if !literal.is_empty() {
        segments.push(Segment::Literal(literal));
    }
    Ok(segments)
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(NexuraError::validation(
            "empty field '{}' is not allowed; positional fields are not supported",
        ));
    }
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_alphabetic() || c == '_');
    if !first_ok || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Err(NexuraError::validation(format!(
            "unsupported field '{{{name}}}': only plain variable names are allowed (no format specs, attributes or indexes)"
        )));
    }
    Ok(())
}

/// Variable names in order of first appearance, without duplicates.
pub(crate) fn field_names(segments: &[Segment]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for seg in segments {
        if let Segment::Field(name) = seg {
            if !names.iter().any(|n| n == name) {
                names.push(name.clone());
            }
        }
    }
    names
}

/// Render the template, looking each field up with `lookup`. All missing fields are reported
/// together.
pub(crate) fn render<'a>(segments: &[Segment], lookup: impl Fn(&str) -> Option<&'a str>) -> Result<String> {
    let mut out = String::new();
    let mut missing: Vec<&str> = Vec::new();
    for seg in segments {
        match seg {
            Segment::Literal(text) => out.push_str(text),
            Segment::Field(name) => match lookup(name) {
                Some(value) => out.push_str(value),
                None => {
                    if !missing.contains(&name.as_str()) {
                        missing.push(name);
                    }
                }
            },
        }
    }
    if missing.is_empty() {
        Ok(out)
    } else {
        Err(NexuraError::validation(format!("missing value for template variable(s): {}", missing.join(", "))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(s: &str) -> Segment {
        Segment::Literal(s.into())
    }
    fn field(s: &str) -> Segment {
        Segment::Field(s.into())
    }

    #[test]
    fn parses_fields_and_literals() {
        assert_eq!(parse("Hi {name}!").unwrap(), vec![lit("Hi "), field("name"), lit("!")]);
    }

    #[test]
    fn doubled_braces_are_literals() {
        assert_eq!(parse("{{x}} {y}").unwrap(), vec![lit("{x} "), field("y")]);
        assert_eq!(parse("a}}b").unwrap(), vec![lit("a}b")]);
    }

    #[test]
    fn adjacent_fields_and_empty_template() {
        assert_eq!(parse("{a}{b}").unwrap(), vec![field("a"), field("b")]);
        assert!(parse("").unwrap().is_empty());
    }

    #[test]
    fn unicode_literals_and_names() {
        assert_eq!(parse("こんにちは {名前}").unwrap(), vec![lit("こんにちは "), field("名前")]);
    }

    #[test]
    fn rejects_unclosed_and_stray_braces() {
        assert!(parse("oops {name").is_err());
        assert!(parse("oops }").is_err());
        assert!(parse("{a {b}}").is_err());
    }

    #[test]
    fn rejects_unsupported_fields() {
        assert!(parse("{}").is_err());
        assert!(parse("{0}").is_err());
        assert!(parse("{x:>10}").is_err());
        assert!(parse("{x.y}").is_err());
        assert!(parse("{x[0]}").is_err());
        assert!(parse("{x!r}").is_err());
        assert!(parse("{ x}").is_err());
        assert!(parse("{_ok_1}").is_ok());
    }

    #[test]
    fn field_names_are_unique_in_order() {
        let segs = parse("{b} {a} {b} {c}").unwrap();
        assert_eq!(field_names(&segs), vec!["b", "a", "c"]);
    }

    #[test]
    fn render_reports_all_missing_fields() {
        let segs = parse("{a}-{b}-{a}-{c}").unwrap();
        let err = render(&segs, |n| if n == "b" { Some("B") } else { None }).unwrap_err();
        assert_eq!(err.code(), "VALIDATION_ERROR");
        let msg = err.to_string();
        assert!(msg.contains("a, c"), "{msg}");
    }

    #[test]
    fn render_substitutes_values() {
        let segs = parse("{a}{{x}}{b}").unwrap();
        let out = render(&segs, |n| match n {
            "a" => Some("1"),
            "b" => Some("2"),
            _ => None,
        })
        .unwrap();
        assert_eq!(out, "1{x}2");
    }
}
