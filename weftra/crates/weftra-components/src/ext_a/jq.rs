//! A jq subset (spec 10 [design] for `ParseJSONData`, `DataOperations` / `Operations` "JQ Expression" and
//! "Path Selection"): paths (`.`, `.a`, `."a b"`, `.a[0]`, `.[]`, `.[1:3]`, `..`, optional `?`), pipes,
//! commas, literals, array / object construction, comparisons, `and` / `or` / `not`, `//`, arithmetic
//! (`+ - * / %`) and the builtins `length keys values select map first last tostring tonumber type add
//! has join ascii_downcase ascii_upcase to_entries from_entries sort sort_by unique reverse min max
//! flatten empty split test contains startswith endswith`. Results follow jq's generator semantics:
//! an expression yields zero or more values.

use serde_json::{Map, Number, Value};

/// Maximum program length (jq programs come from flow fields).
const MAX_PROGRAM: usize = 4096;
/// Maximum number of results of one evaluation.
const MAX_RESULTS: usize = 100_000;

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Dot,
    DotDot,
    Ident(String),
    Str(String),
    Num(f64),
    LBrack,
    RBrack,
    LParen,
    RParen,
    LBrace,
    RBrace,
    Pipe,
    Comma,
    Colon,
    Semi,
    Question,
    Op(&'static str),
}

fn tokenize(src: &str) -> Result<Vec<Tok>, String> {
    if src.len() > MAX_PROGRAM {
        return Err(format!("jq program is longer than {MAX_PROGRAM} characters"));
    }
    let c: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < c.len() {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        let two: String = c[i..(i + 2).min(c.len())].iter().collect();
        match two.as_str() {
            ".." => {
                out.push(Tok::DotDot);
                i += 2;
                continue;
            }
            "==" | "!=" | "<=" | ">=" | "//" => {
                out.push(Tok::Op(match two.as_str() {
                    "==" => "==",
                    "!=" => "!=",
                    "<=" => "<=",
                    ">=" => ">=",
                    _ => "//",
                }));
                i += 2;
                continue;
            }
            _ => {}
        }
        match ch {
            '.' => out.push(Tok::Dot),
            '[' => out.push(Tok::LBrack),
            ']' => out.push(Tok::RBrack),
            '(' => out.push(Tok::LParen),
            ')' => out.push(Tok::RParen),
            '{' => out.push(Tok::LBrace),
            '}' => out.push(Tok::RBrace),
            '|' => out.push(Tok::Pipe),
            ',' => out.push(Tok::Comma),
            ':' => out.push(Tok::Colon),
            ';' => out.push(Tok::Semi),
            '?' => out.push(Tok::Question),
            '<' => out.push(Tok::Op("<")),
            '>' => out.push(Tok::Op(">")),
            '+' => out.push(Tok::Op("+")),
            '-' => out.push(Tok::Op("-")),
            '*' => out.push(Tok::Op("*")),
            '/' => out.push(Tok::Op("/")),
            '%' => out.push(Tok::Op("%")),
            '"' => {
                let mut s = String::new();
                i += 1;
                while i < c.len() && c[i] != '"' {
                    if c[i] == '\\' && i + 1 < c.len() {
                        i += 1;
                        s.push(match c[i] {
                            'n' => '\n',
                            't' => '\t',
                            'r' => '\r',
                            other => other,
                        });
                    } else {
                        s.push(c[i]);
                    }
                    i += 1;
                }
                if i >= c.len() {
                    return Err("unterminated string in jq program".into());
                }
                out.push(Tok::Str(s));
            }
            d if d.is_ascii_digit() => {
                let start = i;
                while i < c.len() && (c[i].is_ascii_digit() || c[i] == '.' && c.get(i + 1).is_some_and(char::is_ascii_digit)) {
                    i += 1;
                }
                let n: String = c[start..i].iter().collect();
                out.push(Tok::Num(n.parse().map_err(|_| format!("bad number '{n}'"))?));
                continue;
            }
            a if a.is_alphabetic() || a == '_' || a == '$' => {
                let start = i;
                while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '$') {
                    i += 1;
                }
                out.push(Tok::Ident(c[start..i].iter().collect()));
                continue;
            }
            other => return Err(format!("unexpected character '{other}' in jq program")),
        }
        i += 1;
    }
    Ok(out)
}

/// A parsed jq expression.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Expr {
    Identity,
    Recurse,
    Literal(Value),
    Field(Box<Expr>, String, bool),
    Index(Box<Expr>, Box<Expr>, bool),
    Slice(Box<Expr>, Option<Box<Expr>>, Option<Box<Expr>>, bool),
    Iterate(Box<Expr>, bool),
    Pipe(Box<Expr>, Box<Expr>),
    Comma(Box<Expr>, Box<Expr>),
    Binary(&'static str, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Alt(Box<Expr>, Box<Expr>),
    Neg(Box<Expr>),
    Array(Option<Box<Expr>>),
    Object(Vec<(Expr, Expr)>),
    Call(String, Vec<Expr>),
    Try(Box<Expr>),
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }
    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        self.pos += 1;
        t
    }
    fn expect(&mut self, t: &Tok) -> Result<(), String> {
        match self.next() {
            Some(ref x) if x == t => Ok(()),
            other => Err(format!("expected {t:?} in jq program, found {other:?}")),
        }
    }
    fn pipe(&mut self) -> Result<Expr, String> {
        let mut l = self.comma()?;
        while self.peek() == Some(&Tok::Pipe) {
            self.pos += 1;
            let r = self.comma()?;
            l = Expr::Pipe(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn comma(&mut self) -> Result<Expr, String> {
        let mut l = self.alt()?;
        while self.peek() == Some(&Tok::Comma) {
            self.pos += 1;
            let r = self.alt()?;
            l = Expr::Comma(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn alt(&mut self) -> Result<Expr, String> {
        let mut l = self.or()?;
        while self.peek() == Some(&Tok::Op("//")) {
            self.pos += 1;
            let r = self.or()?;
            l = Expr::Alt(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn or(&mut self) -> Result<Expr, String> {
        let mut l = self.and()?;
        while matches!(self.peek(), Some(Tok::Ident(s)) if s == "or") {
            self.pos += 1;
            let r = self.and()?;
            l = Expr::Or(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn and(&mut self) -> Result<Expr, String> {
        let mut l = self.cmp()?;
        while matches!(self.peek(), Some(Tok::Ident(s)) if s == "and") {
            self.pos += 1;
            let r = self.cmp()?;
            l = Expr::And(Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn cmp(&mut self) -> Result<Expr, String> {
        let l = self.additive()?;
        if let Some(Tok::Op(op @ ("==" | "!=" | "<" | "<=" | ">" | ">="))) = self.peek().cloned() {
            self.pos += 1;
            let r = self.additive()?;
            return Ok(Expr::Binary(op, Box::new(l), Box::new(r)));
        }
        Ok(l)
    }
    fn additive(&mut self) -> Result<Expr, String> {
        let mut l = self.multiplicative()?;
        while let Some(Tok::Op(op @ ("+" | "-"))) = self.peek().cloned() {
            self.pos += 1;
            let r = self.multiplicative()?;
            l = Expr::Binary(op, Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn multiplicative(&mut self) -> Result<Expr, String> {
        let mut l = self.unary()?;
        while let Some(Tok::Op(op @ ("*" | "/" | "%"))) = self.peek().cloned() {
            self.pos += 1;
            let r = self.unary()?;
            l = Expr::Binary(op, Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn unary(&mut self) -> Result<Expr, String> {
        if self.peek() == Some(&Tok::Op("-")) {
            self.pos += 1;
            return Ok(Expr::Neg(Box::new(self.postfix()?)));
        }
        self.postfix()
    }
    fn optional(&mut self) -> bool {
        if self.peek() == Some(&Tok::Question) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    /// Suffixes after a term: `.name`, `."name"`, `[...]`, `?`.
    fn suffixes(&mut self, mut e: Expr) -> Result<Expr, String> {
        loop {
            match self.peek() {
                Some(Tok::Dot) => match self.toks.get(self.pos + 1) {
                    Some(Tok::Ident(name)) => {
                        let name = name.clone();
                        self.pos += 2;
                        let opt = self.optional();
                        e = Expr::Field(Box::new(e), name, opt);
                    }
                    Some(Tok::Str(name)) => {
                        let name = name.clone();
                        self.pos += 2;
                        let opt = self.optional();
                        e = Expr::Field(Box::new(e), name, opt);
                    }
                    Some(Tok::LBrack) => {
                        self.pos += 1;
                    }
                    _ => return Ok(e),
                },
                Some(Tok::LBrack) => {
                    self.pos += 1;
                    if self.peek() == Some(&Tok::RBrack) {
                        self.pos += 1;
                        let opt = self.optional();
                        e = Expr::Iterate(Box::new(e), opt);
                        continue;
                    }
                    if self.peek() == Some(&Tok::Colon) {
                        self.pos += 1;
                        let hi = self.pipe()?;
                        self.expect(&Tok::RBrack)?;
                        let opt = self.optional();
                        e = Expr::Slice(Box::new(e), None, Some(Box::new(hi)), opt);
                        continue;
                    }
                    let idx = self.pipe()?;
                    if self.peek() == Some(&Tok::Colon) {
                        self.pos += 1;
                        let hi = if self.peek() == Some(&Tok::RBrack) { None } else { Some(Box::new(self.pipe()?)) };
                        self.expect(&Tok::RBrack)?;
                        let opt = self.optional();
                        e = Expr::Slice(Box::new(e), Some(Box::new(idx)), hi, opt);
                        continue;
                    }
                    self.expect(&Tok::RBrack)?;
                    let opt = self.optional();
                    e = Expr::Index(Box::new(e), Box::new(idx), opt);
                }
                Some(Tok::Question) => {
                    self.pos += 1;
                    e = Expr::Try(Box::new(e));
                }
                _ => return Ok(e),
            }
        }
    }
    fn postfix(&mut self) -> Result<Expr, String> {
        let base = self.primary()?;
        self.suffixes(base)
    }
    fn primary(&mut self) -> Result<Expr, String> {
        match self.next() {
            Some(Tok::DotDot) => Ok(Expr::Recurse),
            Some(Tok::Dot) => match self.peek().cloned() {
                Some(Tok::Ident(name)) => {
                    self.pos += 1;
                    let opt = self.optional();
                    Ok(Expr::Field(Box::new(Expr::Identity), name, opt))
                }
                Some(Tok::Str(name)) => {
                    self.pos += 1;
                    let opt = self.optional();
                    Ok(Expr::Field(Box::new(Expr::Identity), name, opt))
                }
                _ => Ok(Expr::Identity),
            },
            Some(Tok::Num(n)) => Ok(Expr::Literal(num(n))),
            Some(Tok::Str(s)) => Ok(Expr::Literal(Value::String(s))),
            Some(Tok::LParen) => {
                let e = self.pipe()?;
                self.expect(&Tok::RParen)?;
                Ok(e)
            }
            Some(Tok::LBrack) => {
                if self.peek() == Some(&Tok::RBrack) {
                    self.pos += 1;
                    return Ok(Expr::Array(None));
                }
                let e = self.pipe()?;
                self.expect(&Tok::RBrack)?;
                Ok(Expr::Array(Some(Box::new(e))))
            }
            Some(Tok::LBrace) => {
                let mut entries = Vec::new();
                while self.peek() != Some(&Tok::RBrace) {
                    let key = match self.next() {
                        Some(Tok::Ident(k)) => Expr::Literal(Value::String(k)),
                        Some(Tok::Str(k)) => Expr::Literal(Value::String(k)),
                        Some(Tok::LParen) => {
                            let e = self.pipe()?;
                            self.expect(&Tok::RParen)?;
                            e
                        }
                        other => return Err(format!("bad object key in jq program: {other:?}")),
                    };
                    let value = if self.peek() == Some(&Tok::Colon) {
                        self.pos += 1;
                        self.alt()?
                    } else {
                        match &key {
                            Expr::Literal(Value::String(k)) => Expr::Field(Box::new(Expr::Identity), k.clone(), false),
                            _ => return Err("object shorthand needs a plain key".into()),
                        }
                    };
                    entries.push((key, value));
                    if self.peek() == Some(&Tok::Comma) {
                        self.pos += 1;
                    }
                }
                self.pos += 1;
                Ok(Expr::Object(entries))
            }
            Some(Tok::Ident(name)) => match name.as_str() {
                "true" => Ok(Expr::Literal(Value::Bool(true))),
                "false" => Ok(Expr::Literal(Value::Bool(false))),
                "null" => Ok(Expr::Literal(Value::Null)),
                _ => {
                    let mut args = Vec::new();
                    if self.peek() == Some(&Tok::LParen) {
                        self.pos += 1;
                        loop {
                            args.push(self.pipe()?);
                            match self.next() {
                                Some(Tok::Semi) => continue,
                                Some(Tok::RParen) => break,
                                other => return Err(format!("expected ';' or ')' in jq program, found {other:?}")),
                            }
                        }
                    }
                    Ok(Expr::Call(name, args))
                }
            },
            other => Err(format!("unexpected token in jq program: {other:?}")),
        }
    }
}

fn num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        Value::Number(Number::from(n as i64))
    } else {
        Number::from_f64(n).map(Value::Number).unwrap_or(Value::Null)
    }
}

/// Parse a jq program.
pub(crate) fn parse(src: &str) -> Result<Expr, String> {
    let toks = tokenize(src)?;
    if toks.is_empty() {
        return Ok(Expr::Identity);
    }
    let mut p = Parser { toks, pos: 0 };
    let e = p.pipe()?;
    if p.pos < p.toks.len() {
        return Err(format!("unexpected trailing input in jq program at token {}", p.pos));
    }
    Ok(e)
}

/// Run `program` on `input`, returning every result.
pub(crate) fn run(program: &str, input: &Value) -> Result<Vec<Value>, String> {
    let e = parse(program)?;
    let mut out = Vec::new();
    eval(&e, input, &mut out)?;
    Ok(out)
}

fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Bool(false))
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn order(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Bool(false) => 1,
        Value::Bool(true) => 2,
        Value::Number(_) => 3,
        Value::String(_) => 4,
        Value::Array(_) => 5,
        Value::Object(_) => 6,
    }
}

/// jq's total order.
pub(crate) fn compare(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64().unwrap_or(0.0).partial_cmp(&y.as_f64().unwrap_or(0.0)).unwrap_or(Ordering::Equal),
        (Value::String(x), Value::String(y)) => x.cmp(y),
        (Value::Array(x), Value::Array(y)) => {
            for (p, q) in x.iter().zip(y.iter()) {
                let o = compare(p, q);
                if o != Ordering::Equal {
                    return o;
                }
            }
            x.len().cmp(&y.len())
        }
        (Value::Object(x), Value::Object(y)) => {
            let mut kx: Vec<&String> = x.keys().collect();
            let mut ky: Vec<&String> = y.keys().collect();
            kx.sort();
            ky.sort();
            match kx.cmp(&ky) {
                Ordering::Equal => {
                    for k in kx {
                        let o = compare(&x[k], &y[k]);
                        if o != Ordering::Equal {
                            return o;
                        }
                    }
                    Ordering::Equal
                }
                o => o,
            }
        }
        _ => order(a).cmp(&order(b)),
    }
}

fn push(out: &mut Vec<Value>, v: Value) -> Result<(), String> {
    if out.len() >= MAX_RESULTS {
        return Err("jq program produced too many results".into());
    }
    out.push(v);
    Ok(())
}

fn eval_all(e: &Expr, input: &Value) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    eval(e, input, &mut out)?;
    Ok(out)
}

fn index_value(base: &Value, idx: &Value) -> Result<Value, String> {
    match (base, idx) {
        (Value::Null, _) => Ok(Value::Null),
        (Value::Object(m), Value::String(k)) => Ok(m.get(k).cloned().unwrap_or(Value::Null)),
        (Value::Array(a), Value::Number(n)) => {
            let i = n.as_f64().unwrap_or(0.0) as i64;
            let i = if i < 0 { a.len() as i64 + i } else { i };
            Ok(if i >= 0 { a.get(i as usize).cloned().unwrap_or(Value::Null) } else { Value::Null })
        }
        (b, i) => Err(format!("Cannot index {} with {}", type_name(b), type_name(i))),
    }
}

fn arith(op: &str, a: &Value, b: &Value) -> Result<Value, String> {
    match (op, a, b) {
        ("+", Value::Null, x) | ("+", x, Value::Null) => Ok(x.clone()),
        (_, Value::Number(x), Value::Number(y)) => {
            let (x, y) = (x.as_f64().unwrap_or(0.0), y.as_f64().unwrap_or(0.0));
            Ok(match op {
                "+" => num(x + y),
                "-" => num(x - y),
                "*" => num(x * y),
                "/" => {
                    if y == 0.0 {
                        return Err("division by zero".into());
                    }
                    num(x / y)
                }
                _ => {
                    if y == 0.0 {
                        return Err("modulo by zero".into());
                    }
                    num((x as i64 % y as i64) as f64)
                }
            })
        }
        ("+", Value::String(x), Value::String(y)) => Ok(Value::String(format!("{x}{y}"))),
        ("+", Value::Array(x), Value::Array(y)) => Ok(Value::Array(x.iter().chain(y.iter()).cloned().collect())),
        ("+", Value::Object(x), Value::Object(y)) => {
            let mut m = x.clone();
            for (k, v) in y {
                m.insert(k.clone(), v.clone());
            }
            Ok(Value::Object(m))
        }
        ("-", Value::Array(x), Value::Array(y)) => Ok(Value::Array(x.iter().filter(|v| !y.contains(v)).cloned().collect())),
        ("/", Value::String(x), Value::String(y)) => Ok(Value::Array(x.split(y.as_str()).map(|s| Value::String(s.to_owned())).collect())),
        _ => Err(format!("{} ({}) and {} ({}) cannot be combined with '{op}'", type_name(a), a, type_name(b), b)),
    }
}

fn recurse(v: &Value, out: &mut Vec<Value>) -> Result<(), String> {
    push(out, v.clone())?;
    match v {
        Value::Array(a) => a.iter().try_for_each(|x| recurse(x, out)),
        Value::Object(m) => m.values().try_for_each(|x| recurse(x, out)),
        _ => Ok(()),
    }
}

fn eval(e: &Expr, input: &Value, out: &mut Vec<Value>) -> Result<(), String> {
    match e {
        Expr::Identity => push(out, input.clone()),
        Expr::Recurse => recurse(input, out),
        Expr::Literal(v) => push(out, v.clone()),
        Expr::Field(base, name, opt) => {
            for b in eval_all(base, input)? {
                match index_value(&b, &Value::String(name.clone())) {
                    Ok(v) => push(out, v)?,
                    Err(_) if *opt => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        }
        Expr::Index(base, idx, opt) => {
            for b in eval_all(base, input)? {
                for i in eval_all(idx, input)? {
                    match index_value(&b, &i) {
                        Ok(v) => push(out, v)?,
                        Err(_) if *opt => {}
                        Err(err) => return Err(err),
                    }
                }
            }
            Ok(())
        }
        Expr::Slice(base, lo, hi, opt) => {
            for b in eval_all(base, input)? {
                let len = match &b {
                    Value::Array(a) => a.len(),
                    Value::String(s) => s.chars().count(),
                    Value::Null => {
                        push(out, Value::Null)?;
                        continue;
                    }
                    other => {
                        if *opt {
                            continue;
                        }
                        return Err(format!("Cannot slice {}", type_name(other)));
                    }
                } as i64;
                let bound = |x: &Option<Box<Expr>>, d: i64| -> Result<i64, String> {
                    match x {
                        None => Ok(d),
                        Some(x) => {
                            let v = eval_all(x, input)?.into_iter().next().unwrap_or(Value::Null);
                            let n = v.as_f64().map(|f| f as i64).unwrap_or(d);
                            Ok(if n < 0 { (len + n).max(0) } else { n.min(len) })
                        }
                    }
                };
                let (l, h) = (bound(lo, 0)?, bound(hi, len)?);
                let (l, h) = (l as usize, (h.max(l)) as usize);
                push(
                    out,
                    match &b {
                        Value::Array(a) => Value::Array(a[l..h].to_vec()),
                        Value::String(s) => Value::String(s.chars().skip(l).take(h - l).collect()),
                        _ => Value::Null,
                    },
                )?;
            }
            Ok(())
        }
        Expr::Iterate(base, opt) => {
            for b in eval_all(base, input)? {
                match b {
                    Value::Array(a) => a.into_iter().try_for_each(|x| push(out, x))?,
                    Value::Object(m) => m.into_iter().try_for_each(|(_, x)| push(out, x))?,
                    other => {
                        if !*opt {
                            return Err(format!("Cannot iterate over {}", type_name(&other)));
                        }
                    }
                }
            }
            Ok(())
        }
        Expr::Pipe(l, r) => {
            for v in eval_all(l, input)? {
                eval(r, &v, out)?;
            }
            Ok(())
        }
        Expr::Comma(l, r) => {
            eval(l, input, out)?;
            eval(r, input, out)
        }
        Expr::Binary(op, l, r) => {
            for b in eval_all(r, input)? {
                for a in eval_all(l, input)? {
                    let v = match *op {
                        "==" => Value::Bool(compare(&a, &b).is_eq()),
                        "!=" => Value::Bool(!compare(&a, &b).is_eq()),
                        "<" => Value::Bool(compare(&a, &b).is_lt()),
                        "<=" => Value::Bool(compare(&a, &b).is_le()),
                        ">" => Value::Bool(compare(&a, &b).is_gt()),
                        ">=" => Value::Bool(compare(&a, &b).is_ge()),
                        o => arith(o, &a, &b)?,
                    };
                    push(out, v)?;
                }
            }
            Ok(())
        }
        Expr::And(l, r) => {
            for a in eval_all(l, input)? {
                if !truthy(&a) {
                    push(out, Value::Bool(false))?;
                    continue;
                }
                for b in eval_all(r, input)? {
                    push(out, Value::Bool(truthy(&b)))?;
                }
            }
            Ok(())
        }
        Expr::Or(l, r) => {
            for a in eval_all(l, input)? {
                if truthy(&a) {
                    push(out, Value::Bool(true))?;
                    continue;
                }
                for b in eval_all(r, input)? {
                    push(out, Value::Bool(truthy(&b)))?;
                }
            }
            Ok(())
        }
        Expr::Alt(l, r) => {
            let left: Vec<Value> = eval_all(l, input).unwrap_or_default().into_iter().filter(truthy).collect();
            if left.is_empty() {
                eval(r, input, out)
            } else {
                left.into_iter().try_for_each(|v| push(out, v))
            }
        }
        Expr::Neg(x) => {
            for v in eval_all(x, input)? {
                push(out, arith("-", &num(0.0), &v)?)?;
            }
            Ok(())
        }
        Expr::Array(x) => {
            let items = match x {
                Some(x) => eval_all(x, input)?,
                None => vec![],
            };
            push(out, Value::Array(items))
        }
        Expr::Object(entries) => {
            let mut acc: Vec<Map<String, Value>> = vec![Map::new()];
            for (k, v) in entries {
                let keys = eval_all(k, input)?;
                let vals = eval_all(v, input)?;
                let mut next = Vec::new();
                for m in &acc {
                    for key in &keys {
                        let Value::String(key) = key else { return Err("object keys must be strings".into()) };
                        for val in &vals {
                            let mut m2 = m.clone();
                            m2.insert(key.clone(), val.clone());
                            next.push(m2);
                        }
                    }
                }
                acc = next;
            }
            acc.into_iter().try_for_each(|m| push(out, Value::Object(m)))
        }
        Expr::Try(x) => {
            if let Ok(vs) = eval_all(x, input) {
                vs.into_iter().try_for_each(|v| push(out, v))?;
            }
            Ok(())
        }
        Expr::Call(name, args) => call(name, args, input, out),
    }
}

fn one(args: &[Expr], i: usize, input: &Value) -> Result<Value, String> {
    let e = args.get(i).ok_or_else(|| "missing argument".to_owned())?;
    Ok(eval_all(e, input)?.into_iter().next().unwrap_or(Value::Null))
}

fn as_str<'a>(v: &'a Value, f: &str) -> Result<&'a str, String> {
    v.as_str().ok_or_else(|| format!("{f}: {} is not a string", type_name(v)))
}

fn call(name: &str, args: &[Expr], input: &Value, out: &mut Vec<Value>) -> Result<(), String> {
    let arr = |f: &str| -> Result<&Vec<Value>, String> { input.as_array().ok_or_else(|| format!("{f}: {} is not an array", type_name(input))) };
    let v = match (name, args.len()) {
        ("empty", 0) => return Ok(()),
        ("not", 0) => Value::Bool(!truthy(input)),
        ("length", 0) => match input {
            Value::Null => num(0.0),
            Value::Bool(_) => return Err("boolean has no length".into()),
            Value::Number(n) => num(n.as_f64().unwrap_or(0.0).abs()),
            Value::String(s) => num(s.chars().count() as f64),
            Value::Array(a) => num(a.len() as f64),
            Value::Object(m) => num(m.len() as f64),
        },
        ("keys", 0) => match input {
            Value::Object(m) => {
                let mut k: Vec<&String> = m.keys().collect();
                k.sort();
                Value::Array(k.into_iter().map(|s| Value::String(s.clone())).collect())
            }
            Value::Array(a) => Value::Array((0..a.len()).map(|i| num(i as f64)).collect()),
            other => return Err(format!("{} has no keys", type_name(other))),
        },
        ("values", 0) => match input {
            Value::Object(m) => Value::Array(m.values().cloned().collect()),
            Value::Array(a) => Value::Array(a.clone()),
            other => return Err(format!("{} has no values", type_name(other))),
        },
        ("type", 0) => Value::String(type_name(input).into()),
        ("tostring", 0) => Value::String(match input {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }),
        ("tonumber", 0) => match input {
            Value::Number(_) => input.clone(),
            Value::String(s) => num(s.trim().parse::<f64>().map_err(|_| format!("Cannot parse '{s}' as a number"))?),
            other => return Err(format!("{} cannot be parsed as a number", type_name(other))),
        },
        ("first", 0) => arr("first")?.first().cloned().unwrap_or(Value::Null),
        ("last", 0) => arr("last")?.last().cloned().unwrap_or(Value::Null),
        ("first", 1) => {
            if let Some(v) = eval_all(&args[0], input)?.into_iter().next() {
                push(out, v)?;
            }
            return Ok(());
        }
        ("reverse", 0) => match input {
            Value::String(s) => Value::String(s.chars().rev().collect()),
            Value::Null => Value::Array(vec![]),
            _ => Value::Array(arr("reverse")?.iter().rev().cloned().collect()),
        },
        ("sort", 0) => {
            let mut a = arr("sort")?.clone();
            a.sort_by(compare);
            Value::Array(a)
        }
        ("sort_by", 1) => {
            let mut keyed: Vec<(Value, Value)> = arr("sort_by")?.iter().map(|x| Ok((Value::Array(eval_all(&args[0], x)?), x.clone()))).collect::<Result<_, String>>()?;
            keyed.sort_by(|a, b| compare(&a.0, &b.0));
            Value::Array(keyed.into_iter().map(|(_, v)| v).collect())
        }
        ("unique", 0) => {
            let mut a = arr("unique")?.clone();
            a.sort_by(compare);
            a.dedup_by(|x, y| compare(x, y).is_eq());
            Value::Array(a)
        }
        ("min", 0) => arr("min")?.iter().min_by(|a, b| compare(a, b)).cloned().unwrap_or(Value::Null),
        ("max", 0) => arr("max")?.iter().max_by(|a, b| compare(a, b)).cloned().unwrap_or(Value::Null),
        ("add", 0) => {
            let a = match input {
                Value::Object(m) => m.values().cloned().collect(),
                _ => arr("add")?.clone(),
            };
            let mut acc = Value::Null;
            for x in &a {
                acc = arith("+", &acc, x)?;
            }
            acc
        }
        ("flatten", 0) => {
            fn flat(a: &[Value], out: &mut Vec<Value>) {
                for x in a {
                    match x {
                        Value::Array(i) => flat(i, out),
                        other => out.push(other.clone()),
                    }
                }
            }
            let mut o = Vec::new();
            flat(arr("flatten")?, &mut o);
            Value::Array(o)
        }
        ("select", 1) => {
            for c in eval_all(&args[0], input)? {
                if truthy(&c) {
                    push(out, input.clone())?;
                }
            }
            return Ok(());
        }
        ("map", 1) => {
            let mut o = Vec::new();
            let items: Vec<Value> = match input {
                Value::Object(m) => m.values().cloned().collect(),
                _ => arr("map")?.clone(),
            };
            for x in &items {
                eval(&args[0], x, &mut o)?;
            }
            Value::Array(o)
        }
        ("has", 1) => {
            let k = one(args, 0, input)?;
            match (input, &k) {
                (Value::Object(m), Value::String(s)) => Value::Bool(m.contains_key(s)),
                (Value::Array(a), Value::Number(n)) => Value::Bool((n.as_f64().unwrap_or(-1.0) as usize) < a.len()),
                _ => return Err(format!("Cannot check whether {} has a {} key", type_name(input), type_name(&k))),
            }
        }
        ("join", 1) => {
            let sep = one(args, 0, input)?;
            let sep = as_str(&sep, "join")?;
            let parts: Vec<String> = arr("join")?
                .iter()
                .map(|x| match x {
                    Value::Null => String::new(),
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect();
            Value::String(parts.join(sep))
        }
        ("split", 1) => {
            let sep = one(args, 0, input)?;
            Value::Array(as_str(input, "split")?.split(as_str(&sep, "split")?).map(|s| Value::String(s.to_owned())).collect())
        }
        ("ascii_downcase", 0) => Value::String(as_str(input, "ascii_downcase")?.to_ascii_lowercase()),
        ("ascii_upcase", 0) => Value::String(as_str(input, "ascii_upcase")?.to_ascii_uppercase()),
        ("startswith", 1) => Value::Bool(as_str(input, "startswith")?.starts_with(as_str(&one(args, 0, input)?, "startswith")?)),
        ("endswith", 1) => Value::Bool(as_str(input, "endswith")?.ends_with(as_str(&one(args, 0, input)?, "endswith")?)),
        ("test", 1) => {
            let re = regex::Regex::new(as_str(&one(args, 0, input)?, "test")?).map_err(|e| format!("test: {e}"))?;
            Value::Bool(re.is_match(as_str(input, "test")?))
        }
        ("contains", 1) => {
            fn contains(a: &Value, b: &Value) -> bool {
                match (a, b) {
                    (Value::String(x), Value::String(y)) => x.contains(y.as_str()),
                    (Value::Array(x), Value::Array(y)) => y.iter().all(|yv| x.iter().any(|xv| contains(xv, yv))),
                    (Value::Object(x), Value::Object(y)) => y.iter().all(|(k, yv)| x.get(k).is_some_and(|xv| contains(xv, yv))),
                    (x, y) => x == y,
                }
            }
            Value::Bool(contains(input, &one(args, 0, input)?))
        }
        ("to_entries", 0) => match input {
            Value::Object(m) => Value::Array(m.iter().map(|(k, v)| serde_json::json!({"key": k, "value": v})).collect()),
            other => return Err(format!("{} has no entries", type_name(other))),
        },
        ("from_entries", 0) => {
            let mut m = Map::new();
            for e in arr("from_entries")? {
                let k = e.get("key").or_else(|| e.get("name")).or_else(|| e.get("k")).cloned().unwrap_or(Value::Null);
                let k = match k {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                m.insert(k, e.get("value").or_else(|| e.get("v")).cloned().unwrap_or(Value::Null));
            }
            Value::Object(m)
        }
        _ => return Err(format!("{name}/{} is not defined", args.len())),
    };
    push(out, v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn q(p: &str, v: Value) -> Vec<Value> {
        run(p, &v).unwrap_or_else(|e| panic!("{p}: {e}"))
    }

    #[test]
    fn paths_and_iteration() {
        let doc = json!({"a": {"b": [1, 2, 3]}, "name": "x", "items": [{"id": 1, "t": "a"}, {"id": 2, "t": "b"}]});
        assert_eq!(q(".", doc.clone()), vec![doc.clone()]);
        assert_eq!(q(".a.b[1]", doc.clone()), vec![json!(2)]);
        assert_eq!(q(".a.b[-1]", doc.clone()), vec![json!(3)]);
        assert_eq!(q(".a.b[1:]", doc.clone()), vec![json!([2, 3])]);
        assert_eq!(q(".items[].id", doc.clone()), vec![json!(1), json!(2)]);
        assert_eq!(q(".items[] | select(.id > 1) | .t", doc.clone()), vec![json!("b")]);
        assert_eq!(q("[.items[] | .id * 10]", doc.clone()), vec![json!([10, 20])]);
        assert_eq!(q(".missing", doc.clone()), vec![Value::Null]);
        assert_eq!(q(".name, .a.b[0]", doc.clone()), vec![json!("x"), json!(1)]);
        assert_eq!(q("{n: .name, first: .items[0].id}", doc.clone()), vec![json!({"n": "x", "first": 1})]);
        assert_eq!(q(".items | map(.t) | join(\",\")", doc.clone()), vec![json!("a,b")]);
        assert_eq!(q(".items | length", doc.clone()), vec![json!(2)]);
        assert_eq!(q("keys", doc.clone()), vec![json!(["a", "items", "name"])]);
        assert_eq!(q(".x // \"dflt\"", doc.clone()), vec![json!("dflt")]);
        assert_eq!(q(".[\"name\"]", doc.clone()), vec![json!("x")]);
        assert_eq!(q(".\"name\"", doc.clone()), vec![json!("x")]);
        assert_eq!(q(".name.x?", doc.clone()), Vec::<Value>::new());
        assert!(run(".name.x", &doc).is_err());
        assert!(run(".[", &doc).is_err());
        assert!(run("nope(1)", &doc).is_err());
    }

    #[test]
    fn builtins() {
        assert_eq!(q("[3,1,2] | sort", json!(null)), vec![json!([1, 2, 3])]);
        assert_eq!(q("[1,1,2] | unique", json!(null)), vec![json!([1, 2])]);
        assert_eq!(q("[1,2] | add", json!(null)), vec![json!(3)]);
        assert_eq!(q("to_entries | from_entries", json!({"a": 1})), vec![json!({"a": 1})]);
        assert_eq!(q(".s | ascii_upcase", json!({"s": "ab"})), vec![json!("AB")]);
        assert_eq!(q(".s | test(\"^a\")", json!({"s": "ab"})), vec![json!(true)]);
        assert_eq!(q(".[] | select(.ok and (.n >= 2))", json!([{"ok": true, "n": 1}, {"ok": true, "n": 2}])), vec![json!({"ok": true, "n": 2})]);
        assert_eq!(q("[..] | length", json!({"a": [1]})), vec![json!(3)]);
        assert_eq!(q("[.[] | tostring]", json!([1, "a"])), vec![json!(["1", "a"])]);
        assert_eq!(q("sort_by(.n) | map(.n)", json!([{"n": 2}, {"n": 1}])), vec![json!([1, 2])]);
    }
}
