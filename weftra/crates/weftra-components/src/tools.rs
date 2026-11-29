//! Utility and tool components: `CalculatorComponent`, `CalculatorTool`, `CurrentDate`, `IDGenerator`.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{FixedOffset, Utc};
use nexura_core::{DynTool, FnTool, ToolEffect, ToolOutput, ToolSpec};
use weftra_core::value::Data;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Value};

use crate::util::*;

/// Evaluate an arithmetic expression: `+ - * / % ** ^`, unary minus, parentheses, decimals.
pub fn evaluate_expression(expr: &str) -> Result<f64, String> {
    struct P<'a> {
        s: &'a [u8],
        i: usize,
    }
    impl P<'_> {
        fn ws(&mut self) {
            while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
                self.i += 1;
            }
        }
        fn peek(&mut self) -> Option<u8> {
            self.ws();
            self.s.get(self.i).copied()
        }
        fn expr(&mut self) -> Result<f64, String> {
            let mut v = self.term()?;
            while let Some(c) = self.peek() {
                match c {
                    b'+' => {
                        self.i += 1;
                        v += self.term()?;
                    }
                    b'-' => {
                        self.i += 1;
                        v -= self.term()?;
                    }
                    _ => break,
                }
            }
            Ok(v)
        }
        fn term(&mut self) -> Result<f64, String> {
            let mut v = self.unary()?;
            loop {
                match self.peek() {
                    Some(b'*') if self.s.get(self.i + 1) != Some(&b'*') => {
                        self.i += 1;
                        v *= self.unary()?;
                    }
                    Some(b'/') => {
                        self.i += 1;
                        let d = self.unary()?;
                        if d == 0.0 {
                            return Err("Error: Division by zero".into());
                        }
                        v /= d;
                    }
                    Some(b'%') => {
                        self.i += 1;
                        let d = self.unary()?;
                        if d == 0.0 {
                            return Err("Error: Division by zero".into());
                        }
                        v %= d;
                    }
                    _ => return Ok(v),
                }
            }
        }
        fn unary(&mut self) -> Result<f64, String> {
            match self.peek() {
                Some(b'-') => {
                    self.i += 1;
                    Ok(-self.unary()?)
                }
                Some(b'+') => {
                    self.i += 1;
                    self.unary()
                }
                _ => self.power(),
            }
        }
        fn power(&mut self) -> Result<f64, String> {
            let base = self.atom()?;
            match self.peek() {
                Some(b'*') if self.s.get(self.i + 1) == Some(&b'*') => {
                    self.i += 2;
                    Ok(base.powf(self.unary()?))
                }
                Some(b'^') => {
                    self.i += 1;
                    Ok(base.powf(self.unary()?))
                }
                _ => Ok(base),
            }
        }
        fn atom(&mut self) -> Result<f64, String> {
            match self.peek() {
                Some(b'(') => {
                    self.i += 1;
                    let v = self.expr()?;
                    if self.peek() != Some(b')') {
                        return Err("Error: Invalid expression (missing closing parenthesis)".into());
                    }
                    self.i += 1;
                    Ok(v)
                }
                Some(c) if c.is_ascii_digit() || c == b'.' => {
                    let start = self.i;
                    while self.i < self.s.len() && (self.s[self.i].is_ascii_digit() || self.s[self.i] == b'.') {
                        self.i += 1;
                    }
                    std::str::from_utf8(&self.s[start..self.i]).ok().and_then(|t| t.parse().ok()).ok_or_else(|| "Error: Invalid number".to_owned())
                }
                _ => Err("Error: Invalid expression".into()),
            }
        }
    }
    let mut p = P { s: expr.as_bytes(), i: 0 };
    let v = p.expr()?;
    if p.peek().is_some() {
        return Err("Error: Invalid expression".into());
    }
    if v.is_finite() { Ok(v) } else { Err("Error: Result is not a finite number".into()) }
}

/// Format a result like Langflow: up to six decimals, trailing zeros removed.
pub fn format_number(v: f64) -> String {
    let s = format!("{v:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-0" { "0".to_owned() } else { s.to_owned() }
}

fn calculation(expression: &str) -> Data {
    let mut data = serde_json::Map::new();
    match evaluate_expression(expression) {
        Ok(v) => data.insert("result".into(), json!(format_number(v))),
        Err(e) => data.insert("error".into(), json!(e)),
    };
    let key = if data.contains_key("result") { "result" } else { "error" };
    Data { text_key: key.into(), data, default_value: String::new() }
}

/// The calculator as an agent tool.
pub fn calculator_tool() -> DynTool {
    Arc::new(
        FnTool::new(
            ToolSpec::new("calculator", "Perform basic arithmetic. Supports + - * / % ** and parentheses.", json!({"type": "object", "properties": {"expression": {"type": "string", "description": "The arithmetic expression to evaluate, e.g. '4*4*(33/22)+12-20'."}}, "required": ["expression"]})),
            |args, _ctx| async move {
                let e = args.get("expression").and_then(Value::as_str).unwrap_or_default().to_owned();
                let d = calculation(&e);
                Ok(ToolOutput { content: d.get_text(), value: Some(Value::Object(d.data)), is_error: false })
            },
        )
        .with_effect(ToolEffect::Pure),
    )
}

/// Parse `UTC`, `Z`, `UTC+05:30`, `GMT-3`, `+0530` into a fixed offset.
pub fn parse_timezone(tz: &str) -> Result<FixedOffset, String> {
    let t = tz.trim();
    let u = t.to_ascii_uppercase();
    let rest = u.strip_prefix("UTC").or_else(|| u.strip_prefix("GMT")).unwrap_or(&u);
    if rest.is_empty() || rest == "Z" {
        return Ok(FixedOffset::east_opt(0).expect("zero offset"));
    }
    let (sign, digits) = match rest.as_bytes()[0] {
        b'+' => (1, &rest[1..]),
        b'-' => (-1, &rest[1..]),
        _ => return Err(format!("Unknown timezone '{tz}'. Use UTC or an offset such as UTC+05:30.")),
    };
    let digits: String = digits.chars().filter(|c| *c != ':').collect();
    let (h, m) = match digits.len() {
        1 | 2 => (digits.parse::<i32>().ok(), Some(0)),
        3 | 4 => {
            let split = digits.len() - 2;
            (digits[..split].parse::<i32>().ok(), digits[split..].parse::<i32>().ok())
        }
        _ => (None, None),
    };
    match (h, m) {
        (Some(h), Some(m)) if h <= 14 && m < 60 => FixedOffset::east_opt(sign * (h * 3600 + m * 60)).ok_or_else(|| "offset out of range".to_owned()),
        _ => Err(format!("Unknown timezone '{tz}'. Use UTC or an offset such as UTC+05:30.")),
    }
}

/// Every IANA time zone name, sorted (the `timezone` dropdown options).
pub fn timezone_names() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = chrono_tz::TZ_VARIANTS.iter().map(|t| t.name()).collect();
    v.sort_unstable();
    v
}

/// Current date and time in `tz` as `%Y-%m-%d %H:%M:%S %Z`: an IANA zone (`Europe/Lisbon`, abbreviation
/// shown) or, as an extension, UTC / a fixed offset (`UTC+05:30`).
pub fn current_date_text(tz: &str) -> Result<String, String> {
    if let Ok(zone) = tz.trim().parse::<chrono_tz::Tz>() {
        return Ok(Utc::now().with_timezone(&zone).format("%Y-%m-%d %H:%M:%S %Z").to_string());
    }
    let off = parse_timezone(tz).map_err(|_| format!("Unknown timezone '{tz}'. Use an IANA name such as Europe/Lisbon, UTC or an offset such as UTC+05:30."))?;
    Ok(Utc::now().with_timezone(&off).format("%Y-%m-%d %H:%M:%S %:z").to_string())
}

/// The current date as an agent tool.
pub fn current_date_tool() -> DynTool {
    Arc::new(
        FnTool::new(
            ToolSpec::new("get_current_date", "Get the current date and time in a timezone given as an IANA name (Europe/Lisbon), UTC or an offset (UTC+05:30).", json!({"type": "object", "properties": {"timezone": {"type": "string", "description": "An IANA zone such as Europe/Lisbon, UTC or an offset like UTC+05:30", "default": "UTC"}}})),
            |args, _ctx| async move {
                let tz = args.get("timezone").and_then(Value::as_str).unwrap_or("UTC").to_owned();
                Ok(match current_date_text(&tz) {
                    Ok(t) => ToolOutput::text(t),
                    Err(e) => ToolOutput::error(e),
                })
            },
        )
        .with_effect(ToolEffect::Pure),
    )
}

/// `CalculatorComponent` ("Calculator"): tool-mode capable.
pub struct CalculatorComponent;

#[async_trait]
impl Component for CalculatorComponent {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("CalculatorComponent", "Calculator", "utilities")
            .description("Perform basic arithmetic operations on a given expression.")
            .icon("calculator")
            .input(InputSpec::message_text("expression", "Expression").tool_mode().info("The arithmetic expression to evaluate (e.g., '4*4*(33/22)+12-20')."))
            .output(OutputDef::new("result", "JSON", &["Data", "JSON"]).method("evaluate_expression"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let d = calculation(&ctx.text("expression")?);
        ctx.set_status(json!(d.get_text()));
        Ok(FlowValue::Data(d))
    }
}

/// `CalculatorTool` (legacy): outputs the calculator as a `Tool`.
pub struct CalculatorToolComponent;

#[async_trait]
impl Component for CalculatorToolComponent {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("CalculatorTool", "Calculator", "tools")
            .description("Perform basic arithmetic operations on a given expression.")
            .icon("calculator")
            .input(InputSpec::message_text("expression", "Expression").info("The arithmetic expression to evaluate (e.g., '4*4*(33/22)+12-20')."))
            .output(OutputDef::new("api_build_tool", "Tool", &["Tool"]).method("build_tool").no_tool())
    }
    async fn run_output(&self, _o: &str, _ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        Ok(FlowValue::Tools(vec![calculator_tool()]))
    }
}

/// `CurrentDate`.
pub struct CurrentDate;

#[async_trait]
impl Component for CurrentDate {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("CurrentDate", "Current Date", "utilities")
            .description("Returns the current date and time in the selected timezone.")
            .icon("clock")
            .input(InputSpec::dropdown("timezone", "Timezone", &[]).value(json!("UTC")).tool_mode().real_time_refresh().info("Select the timezone for the current date and time."))
            .output(OutputDef::new("current_date", "Current Date", &["Message"]).method("get_current_date"))
    }
    fn update_build_config(&self, node: &mut weftra_core::wire::FrontendNode, field: &str, _value: &Value) -> Result<(), ComponentError> {
        if field == "timezone" || field.is_empty() {
            if let Some(f) = node.field_mut("timezone") {
                f.options = weftra_core::wire::Maybe::Value(json!(timezone_names()));
            }
        }
        Ok(())
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let tz = text_or(ctx, "timezone", "UTC")?;
        // Langflow reports errors as the message text instead of failing the vertex
        let text = match current_date_text(&tz) {
            Ok(t) => format!("Current date and time in {tz}: {t}"),
            Err(e) => format!("Error: {e}"),
        };
        ctx.set_status(json!(text));
        Ok(message_value(text))
    }
}

/// `IDGenerator`.
pub struct IdGenerator;

#[async_trait]
impl Component for IdGenerator {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("IDGenerator", "ID Generator", "utilities")
            .description("Generates a unique ID.")
            .icon("fingerprint")
            .input(InputSpec::message_text("unique_id", "Value").info("The generated unique ID. Leave empty to generate a new UUID on every run.").advanced())
            .output(OutputDef::new("id", "ID", &["Message"]).method("generate_id"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        Ok(message_value(opt(ctx, "unique_id")?.unwrap_or_else(|| uuid::Uuid::new_v4().to_string())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculator_matches_langflow_formatting() {
        assert_eq!(format_number(evaluate_expression("4*4*(33/22)+12-20").unwrap()), "16");
        assert_eq!(format_number(evaluate_expression("1/3").unwrap()), "0.333333");
        assert_eq!(format_number(evaluate_expression("2**10").unwrap()), "1024");
        assert_eq!(format_number(evaluate_expression("-(2+3)*2").unwrap()), "-10");
        assert_eq!(format_number(evaluate_expression("7 % 4").unwrap()), "3");
        assert_eq!(evaluate_expression("1/0").unwrap_err(), "Error: Division by zero");
        assert!(evaluate_expression("2 +").is_err());
        assert!(evaluate_expression("abc").is_err());
        assert!(evaluate_expression("(1+2").is_err());
    }

    #[test]
    fn timezones() {
        assert_eq!(parse_timezone("UTC").unwrap().local_minus_utc(), 0);
        assert_eq!(parse_timezone("UTC+05:30").unwrap().local_minus_utc(), 19800);
        assert_eq!(parse_timezone("GMT-3").unwrap().local_minus_utc(), -10800);
        assert_eq!(parse_timezone("+0530").unwrap().local_minus_utc(), 19800);
        assert!(parse_timezone("Mars/Base").is_err());
        assert!(current_date_text("UTC").unwrap().ends_with(" UTC"));
        assert!(current_date_text("UTC+05:30").unwrap().ends_with("+05:30"));
        let lisbon = current_date_text("Europe/Lisbon").unwrap();
        assert!(lisbon.ends_with(" WET") || lisbon.ends_with(" WEST"), "{lisbon}");
        assert!(current_date_text("Mars/Base").is_err());
        assert!(timezone_names().contains(&"America/New_York"));
    }

    #[tokio::test]
    async fn calculator_tool_returns_text() {
        let t = calculator_tool();
        let out = t.call(json!({"expression": "6*7"}), &Default::default()).await.unwrap();
        assert_eq!(out.content, "42");
        let bad = t.call(json!({"expression": "1/0"}), &Default::default()).await.unwrap();
        assert!(bad.content.contains("Division by zero"));
    }
}
