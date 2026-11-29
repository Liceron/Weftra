//! Policy rule matching: `When` (stage, agent, tool, origin, toolset, effect, argument conditions).
//!
//! Every non-empty field must match (AND); within a field any pattern may match (OR). Name, origin,
//! toolset and agent patterns are case-sensitive `fnmatch` globs. Argument paths are `$.name`,
//! `$.name[0]`, `$['key']`. A missing argument fails every operator except `exists: false`.
//! Comparisons accept only finite real numbers (never booleans).

use std::cmp::Ordering;

use nexura_core::ToolEffect;
use regex::Regex;
use serde_json::{Map, Number, Value};

use crate::verdict::Stage;

/// A policy that cannot be loaded; `path` names the offending field.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct PolicyError {
    /// Human message.
    pub message: String,
    /// Field path (`rules[0].when.args`), empty when unknown.
    pub path: String,
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.path.is_empty() {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{}: {}", self.path, self.message)
        }
    }
}

impl PolicyError {
    pub(crate) fn new(message: impl Into<String>, path: impl Into<String>) -> Self {
        Self { message: message.into(), path: path.into() }
    }
}

/// Stages a policy may name.
pub const POLICY_STAGES: [Stage; 6] = [Stage::Input, Stage::ModelInput, Stage::ModelOutput, Stage::ToolInput, Stage::ToolOutput, Stage::Output];

/// Case-sensitive `fnmatch`: `*`, `?`, `[seq]`, `[!seq]`.
pub fn fnmatch(pattern: &str, text: &str) -> bool {
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => (0..=t.len()).any(|i| go(&p[1..], &t[i..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some('[') => {
                let Some(&c) = t.first() else { return false };
                let Some(close) = p.iter().skip(2).position(|x| *x == ']').map(|i| i + 2) else {
                    return c == '[' && go(&p[1..], &t[1..]);
                };
                let mut set = &p[1..close];
                let neg = set.first() == Some(&'!');
                if neg {
                    set = &set[1..];
                }
                let mut hit = false;
                let mut i = 0;
                while i < set.len() {
                    if i + 2 < set.len() && set[i + 1] == '-' {
                        hit |= set[i] <= c && c <= set[i + 2];
                        i += 3;
                    } else {
                        hit |= set[i] == c;
                        i += 1;
                    }
                }
                hit != neg && go(&p[close + 1..], &t[1..])
            }
            Some(&c) => t.first() == Some(&c) && go(&p[1..], &t[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    go(&p, &t)
}

/// What the matcher knows about a tool.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolFacts {
    /// Tool name.
    pub name: String,
    /// Origin (`mcp:<server>:<tool>`, `python:...`, `builtin:...`, `agent:...`); `None` = local.
    pub origin: Option<String>,
    /// Toolset names (from `toolset:<name>` tags).
    pub toolsets: Vec<String>,
    /// Effect class.
    pub effect: ToolEffect,
}

impl ToolFacts {
    /// Facts from a name, origin, tags and effect (`toolset:<n>` tags become toolsets).
    pub fn new(name: impl Into<String>, origin: Option<String>, tags: &[String], effect: ToolEffect) -> Self {
        let toolsets = tags.iter().filter_map(|t| t.strip_prefix("toolset:")).map(String::from).collect();
        Self { name: name.into(), origin, toolsets, effect }
    }
}

// ------------------------------------------------------------------ argument conditions

#[derive(Debug, Clone, PartialEq)]
enum Seg {
    Key(String),
    Index(usize),
}

const OPS: [&str; 11] = ["eq", "ne", "gt", "gte", "lt", "lte", "in", "not_in", "contains", "matches", "exists"];

fn parse_path(raw: &str, at: &str) -> Result<Vec<Seg>, PolicyError> {
    let err = || PolicyError::new(format!("argument path {raw:?} is not of the form $.name, $.name[0] or $['key']."), at);
    let mut text = raw.trim();
    text = text.strip_prefix('$').unwrap_or(text);
    let owned;
    if !text.is_empty() && !text.starts_with('.') && !text.starts_with('[') {
        owned = format!(".{text}");
        text = &owned;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut segs = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '.' => {
                let start = i + 1;
                let mut j = start;
                while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_' || chars[j] == '-') {
                    j += 1;
                }
                if j == start || chars[start].is_ascii_digit() || chars[start] == '-' {
                    return Err(err());
                }
                segs.push(Seg::Key(chars[start..j].iter().collect()));
                i = j;
            }
            '[' => {
                let close = chars[i..].iter().position(|c| *c == ']').map(|p| p + i).ok_or_else(err)?;
                let inner: String = chars[i + 1..close].iter().collect();
                if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit()) {
                    segs.push(Seg::Index(inner.parse().map_err(|_| err())?));
                } else if inner.len() >= 2 && ((inner.starts_with('"') && inner.ends_with('"')) || (inner.starts_with('\'') && inner.ends_with('\''))) {
                    segs.push(Seg::Key(inner[1..inner.len() - 1].to_string()));
                } else {
                    return Err(err());
                }
                i = close + 1;
            }
            _ => return Err(err()),
        }
    }
    if segs.is_empty() {
        return Err(PolicyError::new(format!("argument path {raw:?} names no argument."), at));
    }
    Ok(segs)
}

fn resolve<'a>(mut v: &'a Value, segs: &[Seg]) -> Option<&'a Value> {
    for s in segs {
        v = match (s, v) {
            (Seg::Index(i), Value::Array(a)) => a.get(*i)?,
            (Seg::Key(k), Value::Object(m)) => m.get(k)?,
            _ => return None,
        };
    }
    Some(v)
}

fn cmp_numbers(a: &Number, b: &Number) -> Option<Ordering> {
    if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
        return Some(x.cmp(&y));
    }
    if let (Some(x), Some(y)) = (a.as_u64(), b.as_u64()) {
        return Some(x.cmp(&y));
    }
    let (x, y) = (a.as_f64()?, b.as_f64()?);
    if x.is_finite() && y.is_finite() {
        x.partial_cmp(&y)
    } else {
        None
    }
}

fn number(v: &Value) -> Option<&Number> {
    match v {
        Value::Number(n) if n.as_f64().is_some_and(f64::is_finite) => Some(n),
        _ => None,
    }
}

/// Python-like equality: numbers compare by value (`1 == 1.0`), bools only equal bools.
pub fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Bool(_), _) | (_, Value::Bool(_)) => false,
        (Value::Number(x), Value::Number(y)) => cmp_numbers(x, y) == Some(Ordering::Equal),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| py_eq(v, w))),
        _ => a == b,
    }
}

/// One argument test, e.g. path `$.amount` with `{"gt": 100}`.
#[derive(Debug, Clone)]
pub struct ArgCondition {
    /// Original path text.
    pub path: String,
    ops: Vec<(String, Value)>,
    segs: Vec<Seg>,
    pattern: Option<Regex>,
}

impl ArgCondition {
    /// Validate and build.
    pub fn new(path: &str, ops: &Map<String, Value>, at: &str) -> Result<Self, PolicyError> {
        if path.trim().is_empty() {
            return Err(PolicyError::new("an argument path must be a non-empty string.", at));
        }
        if ops.is_empty() {
            return Err(PolicyError::new("an argument condition needs at least one operator.", at));
        }
        let mut unknown: Vec<&str> = ops.keys().map(String::as_str).filter(|k| !OPS.contains(k)).collect();
        unknown.sort_unstable();
        if !unknown.is_empty() {
            return Err(PolicyError::new(format!("unknown operators {unknown:?}; use {OPS:?}."), at));
        }
        for op in ["gt", "gte", "lt", "lte"] {
            if ops.get(op).is_some_and(|v| number(v).is_none()) {
                return Err(PolicyError::new(format!("'{op}' needs a number."), at));
            }
        }
        for op in ["in", "not_in"] {
            if ops.get(op).is_some_and(|v| !v.is_array()) {
                return Err(PolicyError::new(format!("'{op}' needs a list."), at));
            }
        }
        if ops.get("exists").is_some_and(|v| !v.is_boolean()) {
            return Err(PolicyError::new("'exists' needs true or false.", at));
        }
        let pattern = match ops.get("matches") {
            None => None,
            Some(Value::String(s)) => Some(Regex::new(s).map_err(|e| PolicyError::new(format!("'matches' is not a valid regular expression: {e}."), at))?),
            Some(_) => return Err(PolicyError::new("'matches' needs a regular expression string.", at)),
        };
        Ok(Self { path: path.to_string(), ops: ops.iter().map(|(k, v)| (k.clone(), v.clone())).collect(), segs: parse_path(path, at)?, pattern })
    }

    /// True when every operator holds. For `restrictive` rules (everything except `allow`) a
    /// comparison on a present but non-numeric value counts as met (fail closed); for `allow` rules it is unmet.
    pub fn holds(&self, arguments: &Value, restrictive: bool) -> bool {
        let value = resolve(arguments, &self.segs);
        for (op, expected) in &self.ops {
            if op == "exists" {
                if value.is_some() != expected.as_bool().unwrap_or(false) {
                    return false;
                }
                continue;
            }
            let Some(value) = value else { return false };
            if matches!(op.as_str(), "gt" | "gte" | "lt" | "lte") && number(value).is_none() {
                if restrictive {
                    continue;
                }
                return false;
            }
            if !self.apply(op, value, expected) {
                return false;
            }
        }
        true
    }

    fn apply(&self, op: &str, value: &Value, expected: &Value) -> bool {
        match op {
            "eq" => py_eq(value, expected),
            "ne" => !py_eq(value, expected),
            "gt" | "gte" | "lt" | "lte" => {
                let (Some(l), Some(r)) = (number(value), number(expected)) else { return false };
                let Some(o) = cmp_numbers(l, r) else { return false };
                match op {
                    "gt" => o == Ordering::Greater,
                    "gte" => o != Ordering::Less,
                    "lt" => o == Ordering::Less,
                    _ => o != Ordering::Greater,
                }
            }
            "in" => expected.as_array().is_some_and(|a| a.iter().any(|e| py_eq(value, e))),
            "not_in" => !expected.as_array().is_some_and(|a| a.iter().any(|e| py_eq(value, e))),
            "contains" => match value {
                Value::String(s) => expected.as_str().is_some_and(|e| s.contains(e)),
                Value::Array(a) => a.iter().any(|i| py_eq(i, expected)),
                _ => false,
            },
            "matches" => matches!(value, Value::String(s) if self.pattern.as_ref().is_some_and(|p| p.is_match(s))),
            _ => false,
        }
    }

    /// JSON summary.
    pub fn describe(&self) -> Value {
        Value::Object(self.ops.iter().cloned().collect())
    }
}

// ------------------------------------------------------------------ When

/// What a rule matches.
#[derive(Debug, Clone, Default)]
pub struct When {
    /// Stages (empty = all six).
    pub stage: Vec<Stage>,
    /// Tool name globs.
    pub tools: Vec<String>,
    /// Origin globs.
    pub origin: Vec<String>,
    /// Toolset globs.
    pub toolset: Vec<String>,
    /// Effect classes (`read` already mapped to `pure`).
    pub effect: Vec<ToolEffect>,
    /// Agent name globs.
    pub agents: Vec<String>,
    /// Argument conditions.
    pub args: Vec<ArgCondition>,
}

const LOCAL_ORIGINS: [&str; 4] = ["python:", "builtin:", "agent:", "rust:"];

impl When {
    /// True when the rule filters on tool facts (so it only matches tool stages).
    pub fn filters_tools(&self) -> bool {
        !(self.tools.is_empty() && self.origin.is_empty() && self.toolset.is_empty() && self.effect.is_empty() && self.args.is_empty())
    }

    /// Does this match? For an `allow` rule (`allow_rule`), `tools` patterns without an `origin`
    /// filter admit only local tools, so an allowlist entry `lookup` never admits an MCP tool of that name.
    pub fn matches(&self, stage: Stage, agent: Option<&str>, tool: Option<&ToolFacts>, arguments: Option<&Value>, allow_rule: bool, ignore_args: bool) -> bool {
        if !self.stage.is_empty() && !self.stage.contains(&stage) {
            return false;
        }
        if !self.agents.is_empty() && !self.agents.iter().any(|p| fnmatch(p, agent.unwrap_or(""))) {
            return false;
        }
        if !self.filters_tools() {
            return true;
        }
        let Some(tool) = tool else { return false };
        let origin = tool.origin.as_deref();
        if !self.tools.is_empty() {
            if !self.tools.iter().any(|p| fnmatch(p, &tool.name)) {
                return false;
            }
            let local = origin.is_none_or(|o| o == "handoff" || LOCAL_ORIGINS.iter().any(|l| o.starts_with(l)));
            if allow_rule && self.origin.is_empty() && !local {
                return false;
            }
        }
        if !self.origin.is_empty() && !origin.is_some_and(|o| self.origin.iter().any(|p| fnmatch(p, o))) {
            return false;
        }
        if !self.toolset.is_empty() && !tool.toolsets.iter().any(|n| self.toolset.iter().any(|p| fnmatch(p, n))) {
            return false;
        }
        if !self.effect.is_empty() && !self.effect.contains(&tool.effect) {
            return false;
        }
        ignore_args || self.args.iter().all(|c| c.holds(arguments.unwrap_or(&Value::Null), !allow_rule))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn cond(path: &str, ops: Value) -> ArgCondition {
        ArgCondition::new(path, ops.as_object().unwrap(), "t").unwrap()
    }

    #[test]
    fn fnmatch_semantics() {
        assert!(fnmatch("get_*", "get_user") && fnmatch("a?c", "abc") && fnmatch("[a-c]x", "bx") && fnmatch("[!a-c]x", "dx"));
        assert!(!fnmatch("get_*", "Get_user") && !fnmatch("a?c", "ac") && !fnmatch("[a-c]x", "dx") && !fnmatch("abc", "ab"));
        assert!(fnmatch("*", "") && fnmatch("mcp:*:search", "mcp:srv:search") && fnmatch("a[", "a["));
    }

    #[test]
    fn paths_and_operators() {
        let args = json!({"amount": 150, "to": {"iban": "DE00"}, "items": [{"sku": "a"}, 2], "flag": true, "note": "hello world", "x-y": 1});
        assert!(cond("$.amount", json!({"gt": 100, "lte": 150})).holds(&args, true));
        assert!(cond("$.to.iban", json!({"matches": "^DE"})).holds(&args, true));
        assert!(cond("$.items[0].sku", json!({"eq": "a"})).holds(&args, true));
        assert!(cond("$['x-y']", json!({"eq": 1.0})).holds(&args, true), "1 == 1.0");
        assert!(cond("amount", json!({"in": [1, 150]})).holds(&args, true));
        assert!(cond("$.note", json!({"contains": "lo wo"})).holds(&args, true));
        assert!(cond("$.items", json!({"contains": 2})).holds(&args, true));
        assert!(cond("$.flag", json!({"eq": true, "ne": false})).holds(&args, true));
        assert!(!cond("$.flag", json!({"eq": 1})).holds(&args, true), "bool is not a number");
        assert!(cond("$.nope", json!({"exists": false})).holds(&args, true));
        assert!(cond("$.amount", json!({"exists": true})).holds(&args, true));
        // a missing argument fails every operator except exists:false
        for op in [json!({"eq": 1}), json!({"ne": 1}), json!({"not_in": [1]}), json!({"gt": 1}), json!({"exists": true})] {
            assert!(!cond("$.nope", op).holds(&args, true));
        }
    }

    #[test]
    fn non_numeric_comparison_fails_closed_for_restrictive_rules_only() {
        let args = json!({"amount": "lots", "n": null, "b": true});
        let c = cond("$.amount", json!({"gt": 100}));
        assert!(c.holds(&args, true) && !c.holds(&args, false));
        assert!(cond("$.n", json!({"lt": 1})).holds(&args, true));
        assert!(cond("$.b", json!({"gt": 0})).holds(&args, true));
        // a present numeric value is compared normally even for restrictive rules
        assert!(!cond("$.a", json!({"gt": 100})).holds(&json!({"a": 5}), true));
    }

    #[test]
    fn big_integers_compare_exactly() {
        let c = cond("$.n", json!({"gt": 9007199254740992u64}));
        assert!(c.holds(&json!({"n": 9007199254740993u64}), true));
        assert!(!c.holds(&json!({"n": 9007199254740992u64}), true));
    }

    #[test]
    fn condition_validation() {
        let bad = |p: &str, ops: Value| ArgCondition::new(p, ops.as_object().unwrap(), "at").is_err();
        assert!(bad("", json!({"eq": 1})) && bad("$.a", json!({})) && bad("$.a", json!({"foo": 1})));
        assert!(bad("$.a", json!({"gt": "x"})) && bad("$.a", json!({"in": 1})) && bad("$.a", json!({"exists": "yes"})));
        assert!(bad("$.a", json!({"matches": "("})) && bad("$.a", json!({"matches": 1})));
        assert!(bad("$", json!({"eq": 1})) && bad("$.a[x]", json!({"eq": 1})) && bad("$..a", json!({"eq": 1})));
    }

    #[test]
    fn when_matching() {
        let tool = ToolFacts::new("send_email", Some("mcp:mail:send_email".into()), &["toolset:comms".into()], ToolEffect::NonIdempotent);
        let w = When { stage: vec![Stage::ToolInput], tools: vec!["send_*".into()], toolset: vec!["comm*".into()], effect: vec![ToolEffect::NonIdempotent], ..Default::default() };
        assert!(w.matches(Stage::ToolInput, None, Some(&tool), None, false, false));
        assert!(!w.matches(Stage::ToolOutput, None, Some(&tool), None, false, false));
        assert!(!w.matches(Stage::ToolInput, None, None, None, false, false));
        // allowlist entries by name never admit non-local tools unless an origin is named
        assert!(!w.matches(Stage::ToolInput, None, Some(&tool), None, true, false));
        let local = ToolFacts::new("send_email", None, &[], ToolEffect::NonIdempotent);
        assert!(When { tools: vec!["send_email".into()], ..Default::default() }.matches(Stage::ToolInput, None, Some(&local), None, true, false));
        let with_origin = When { tools: vec!["send_email".into()], origin: vec!["mcp:mail:*".into()], ..Default::default() };
        assert!(with_origin.matches(Stage::ToolInput, None, Some(&tool), None, true, false));
        // agents and stage filters apply to non-tool stages too
        let a = When { stage: vec![Stage::Input], agents: vec!["support-*".into()], ..Default::default() };
        assert!(a.matches(Stage::Input, Some("support-bot"), None, None, false, false));
        assert!(!a.matches(Stage::Input, Some("sales"), None, None, false, false));
        assert!(!a.matches(Stage::Input, None, None, None, false, false));
    }
}
