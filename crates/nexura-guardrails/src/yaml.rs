//! YAML policy documents (feature `yaml`, over `serde_norway`).
//!
//! A policy file is data: it never names code. Besides what JSON loading already enforces (strict keys, depth
//! and size limits), YAML loading refuses
//!
//! * anchors and aliases (`&name` / `*name`): a few hundred bytes of aliases expand to millions of values, and
//!   the Python loader refuses them too. The check is a **best-effort lexical scan, not a YAML parser** (Python walks
//!   libyaml parser events; `serde_norway` exposes none): a `&` or `*` that starts a token outside quoted scalars,
//!   comments and block scalars is an anchor or alias, so a plain scalar such as `note: use *wildcards` must be quoted.
//!   Unusual constructs the scan mis-tokenises could in principle hide an alias; the 1 MB size cap and the depth cap
//!   bound the *input*, but nothing bounds an alias expansion that evades the scan. Treat untrusted YAML accordingly
//!   (JSON has no such feature);
//! * tags (`!!python/object`, `!custom`), found by the same lexical scan;
//! * duplicate mapping keys, non-string keys and non-finite numbers.

use serde_json::{Map, Number, Value};

use crate::rules::PolicyError;

/// True when `text` contains a YAML anchor or alias outside quotes, comments and block scalars.
pub fn has_anchor_or_alias(text: &str) -> bool {
    scan_indicators(text) == Some("anchors and aliases (& and *)")
}

/// A block scalar being skipped: the indent of its header line and, once seen, of its first content line.
struct Block {
    parent: usize,
    content: Option<usize>,
}

/// The first node indicator this loader refuses (`anchors and aliases (& and *)` or `tags (!...)`) outside quoted
/// scalars, comments and block scalars. A best-effort lexical scan, not a YAML parser (see the module docs).
pub fn scan_indicators(text: &str) -> Option<&'static str> {
    let mut quote: Option<char> = None;
    let mut block: Option<Block> = None;
    for raw in text.lines() {
        let indent = raw.chars().take_while(|c| *c == ' ').count();
        if quote.is_none() {
            if let Some(b) = block.as_mut() {
                // A block scalar runs until the first non-blank line indented less than its first content line.
                let inside = raw.trim().is_empty()
                    || match b.content {
                        None if indent > b.parent => {
                            b.content = Some(indent);
                            true
                        }
                        None => false,
                        Some(c) => indent >= c,
                    };
                if inside {
                    continue;
                }
                block = None;
            }
        }
        let chars: Vec<char> = raw.chars().collect();
        let mut i = 0;
        let mut prev: Option<char> = None; // previous character (any)
        let mut last_visible: Option<char> = None; // previous non-blank character
        while i < chars.len() {
            let c = chars[i];
            if let Some(q) = quote {
                if q == '"' && c == '\\' {
                    i += 2;
                    continue;
                }
                if c == q {
                    if q == '\'' && chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    quote = None;
                }
                i += 1;
                prev = Some(c);
                last_visible = Some(c);
                continue;
            }
            let after_space = prev.is_none_or(char::is_whitespace);
            let token_start = prev.is_none_or(|p| p.is_whitespace() || matches!(p, '[' | '{' | ',' | '-' | ':'));
            // A quote opens a scalar only where a node can start: at the beginning of a line or after an indicator
            // (`:`, `-`, `?`, `,`, `[`, `{`); a quote inside plain text (`he said "hi`) is just text.
            let node_start = last_visible.is_none_or(|p| matches!(p, ':' | '-' | '?' | ',' | '[' | '{' | '!'));
            match c {
                '#' if after_space => break,
                '"' | '\'' if token_start && node_start => quote = Some(c),
                '&' | '*' if token_start && chars.get(i + 1).is_some_and(|n| !n.is_whitespace() && !matches!(n, ',' | ']' | '}')) => return Some("anchors and aliases (& and *)"),
                '!' if token_start && chars.get(i + 1).is_some_and(|n| !n.is_whitespace()) => return Some("tags (!...)"),
                '|' | '>' if token_start && node_start => {
                    let rest: String = chars[i + 1..].iter().collect();
                    let rest = rest.split('#').next().unwrap_or("").trim();
                    if rest.chars().all(|r| matches!(r, '+' | '-' | '1'..='9')) {
                        block = Some(Block { parent: indent, content: None });
                        break;
                    }
                }
                _ => {}
            }
            prev = Some(c);
            if !c.is_whitespace() {
                last_visible = Some(c);
            }
            i += 1;
        }
    }
    None
}

fn to_json(v: serde_norway::Value, path: &str) -> Result<Value, PolicyError> {
    use serde_norway::Value as Y;
    Ok(match v {
        Y::Null => Value::Null,
        Y::Bool(b) => Value::Bool(b),
        Y::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Number(i.into())
            } else if let Some(u) = n.as_u64() {
                Value::Number(u.into())
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                Value::Number(Number::from_f64(f).ok_or_else(|| PolicyError::new("numbers must be finite.", path))?)
            }
        }
        Y::String(s) => Value::String(s),
        Y::Sequence(items) => Value::Array(items.into_iter().enumerate().map(|(i, x)| to_json(x, &format!("{path}[{i}]"))).collect::<Result<_, _>>()?),
        Y::Mapping(m) => {
            let mut out = Map::new();
            for (k, x) in m {
                let Y::String(key) = k else { return Err(PolicyError::new("keys must be strings.", path)) };
                let at = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
                if out.insert(key.clone(), to_json(x, &at)?).is_some() {
                    return Err(PolicyError::new(format!("duplicate key {key:?}."), path));
                }
            }
            Value::Object(out)
        }
        Y::Tagged(_) => return Err(PolicyError::new("YAML tags (!...) are not allowed.", path)),
    })
}

/// Parse a YAML policy document into the JSON value the policy loader validates.
pub fn parse_yaml(text: &str) -> Result<Value, PolicyError> {
    if let Some(what) = scan_indicators(text) {
        return Err(PolicyError::new(format!("YAML {what} are not allowed; quote a value that merely contains them."), ""));
    }
    let parsed: serde_norway::Value = serde_norway::from_str(text).map_err(|e| {
        let at = e.location().map(|l| format!(" at line {} column {}", l.line(), l.column())).unwrap_or_default();
        if e.to_string().contains("duplicate") {
            return PolicyError::new(format!("duplicate key{at}."), "");
        }
        PolicyError::new(format!("not valid YAML{at}."), "")
    })?;
    to_json(parsed, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchors_and_aliases_are_found_only_where_they_mean_something() {
        for bad in ["a: &x 1\nb: *x", "k: [*a, b]", "- &anchor\n  v: 1", "m:\n  <<: *base", "x: &a v"] {
            assert!(has_anchor_or_alias(bad), "{bad}");
        }
        // false-negative regressions: a quote inside plain text, and sibling keys after a block scalar
        for bad in [
            "version: 1\nname: he said \"hi\nrules:\n  - id: a\n    action: &x block\n    on_error: *x\n",
            "version: 1\nrules:\n  - id: |-\n      r1\n    action: &x block\n    on_error: *x\n",
            "a: |\n  text\nb: &x 1\nc: *x",
            "a: 'it''s'\nb: &x 1",
            "a: [\"x\", &y 1, *y]",
        ] {
            assert!(has_anchor_or_alias(bad), "{bad}");
        }
        for ok in [
            "a: |\n    &inside\n    *still inside\n\n    more\nb: 1",
            "title: R&D and a*b",
            "q: \"use *star and &amp\"",
            "q: 'it''s *fine* &co'",
            "n: 1 # &comment *alias",
            "mask: '*'",
            "text: |\n  &not an anchor\n  *nor this\nnext: 1",
            "t: a & b",
            "t: a * b",
            "list: [a, '*b']",
        ] {
            assert!(!has_anchor_or_alias(ok), "{ok}");
        }
    }

    #[test]
    fn documents_convert_with_strict_keys() {
        assert_eq!(parse_yaml("version: 1\nname: p\nrules: []\nx: {a: [1, 2.5, true, null]}").unwrap(), serde_json::json!({"version": 1, "name": "p", "rules": [], "x": {"a": [1, 2.5, true, null]}}));
        assert!(parse_yaml("a: 1\na: 2").unwrap_err().message.contains("duplicate"));
        assert!(parse_yaml("1: a").unwrap_err().message.contains("keys must be strings"));
        assert!(parse_yaml("a: !!python/object:os.system x").unwrap_err().message.contains("tags"));
        assert!(parse_yaml("a: !custom x").unwrap_err().message.contains("tags"));
        assert!(parse_yaml("a: \"!not a tag\"\nb: 'x !y'\nc: wow!").is_ok());
        assert!(parse_yaml("a: .nan").unwrap_err().message.contains("finite"));
        assert!(parse_yaml("a: [").unwrap_err().message.contains("not valid YAML"));
        assert!(parse_yaml("a: &x 1\nb: *x").unwrap_err().message.contains("anchors"));
    }
}
