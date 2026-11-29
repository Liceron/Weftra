//! PII and secret detection with redaction.
//!
//! Folding matches the Python SDK: hidden characters (zero-width, bidi, tag characters, ZWJ/ZWNJ,
//! soft hyphen) are removed, each remaining character is NFKC-normalised on its own and every
//! Unicode decimal digit becomes ASCII; spans are mapped back to the original text. The nine
//! Python kinds (`secret, card (Luhn), aadhaar (Verhoeff), pan, email, upi, ifsc, phone, ipv4`) are
//! detected by [`nexura_agents::guardrails_builtin::detect_pii`] on the folded text. Two extra kinds
//! that the Python SDK does not have are implemented here: `iban` (ISO 13616 mod-97) and `ssn` (US).
//!
//! Folding is per character (like Python): sequences that only compose across characters are not
//! normalised.

use std::sync::OnceLock;

use nexura_agents::guardrails_builtin::{detect_pii as detect_python_kinds, PII_KINDS};
use nexura_core::{NexuraError, Result};
use regex::Regex;
use serde_json::{json, Value};
use unicode_normalization::UnicodeNormalization;

/// The nine kinds shared with the Python SDK, in priority order.
pub const PYTHON_KINDS: [&str; 9] = PII_KINDS;
/// Kinds added by this crate.
pub const EXTRA_KINDS: [&str; 2] = ["iban", "ssn"];
/// Every kind detected by default.
pub const ALL_KINDS: [&str; 11] = ["secret", "card", "aadhaar", "pan", "email", "upi", "ifsc", "phone", "ipv4", "iban", "ssn"];

/// One detected item. `preview` is masked and never contains the full value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiiFinding {
    /// One of [`ALL_KINDS`].
    pub kind: String,
    /// `[start, end)` in characters of the original text.
    pub span: (usize, usize),
    /// Masked preview.
    pub preview: String,
}

impl PiiFinding {
    /// JSON evidence that is safe to log.
    pub fn to_evidence(&self) -> Value {
        json!({"kind": self.kind, "span": [self.span.0, self.span.1], "preview": self.preview})
    }
}

fn is_hidden(c: char) -> bool {
    matches!(c as u32, 0x200B | 0x2060 | 0xFEFF | 0x180E | 0x00AD | 0x202A..=0x202E | 0x2066..=0x2069 | 0x200C | 0x200D | 0xE0000..=0xE007F)
}

fn nd_regex() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\p{Nd}$").expect("static regex"))
}

fn is_nd(c: char) -> bool {
    let mut b = [0u8; 4];
    nd_regex().is_match(c.encode_utf8(&mut b))
}

/// Digit value of a Unicode decimal digit (`Nd` runs always start at a zero and span multiples of ten).
fn decimal_value(c: char) -> Option<u32> {
    if c.is_ascii_digit() {
        return c.to_digit(10);
    }
    if !is_nd(c) {
        return None;
    }
    let mut start = c as u32;
    while start > 0 && char::from_u32(start - 1).is_some_and(is_nd) {
        start -= 1;
    }
    Some((c as u32 - start) % 10)
}

/// Fold `text`; also returns, per folded char, the index of the original char (`None` when the
/// text is ASCII and nothing changed).
pub fn fold_for_pii(text: &str) -> (String, Option<Vec<usize>>) {
    if text.is_ascii() {
        return (text.to_string(), None);
    }
    let mut out = String::with_capacity(text.len());
    let mut idx = Vec::with_capacity(text.len());
    for (i, ch) in text.chars().enumerate() {
        if is_hidden(ch) {
            continue;
        }
        for c in std::iter::once(ch).nfkc() {
            match decimal_value(c) {
                Some(d) => out.push(char::from_digit(d, 10).unwrap_or(c)),
                None => out.push(c),
            }
            idx.push(i);
        }
    }
    (out, Some(idx))
}

fn mask_preview(value: &str) -> String {
    let total = value.chars().filter(|c| c.is_alphanumeric()).count();
    let mut seen = 0;
    value
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                seen += 1;
                if total > 4 && seen > total - 2 {
                    c
                } else {
                    '*'
                }
            } else {
                c
            }
        })
        .collect()
}

/// ISO 13616 mod-97 check on a compact IBAN (letters A-Z = 10..35).
pub fn iban_valid(compact: &str) -> bool {
    let c: Vec<char> = compact.chars().collect();
    if !(15..=34).contains(&c.len()) || !c.iter().all(char::is_ascii_alphanumeric) {
        return false;
    }
    if !(c[0].is_ascii_alphabetic() && c[1].is_ascii_alphabetic() && c[2].is_ascii_digit() && c[3].is_ascii_digit()) {
        return false;
    }
    let mut rem: u32 = 0;
    for ch in c[4..].iter().chain(c[..4].iter()) {
        let u = ch.to_ascii_uppercase();
        let v = if u.is_ascii_digit() { u as u32 - '0' as u32 } else { u as u32 - 'A' as u32 + 10 };
        rem = if v >= 10 { (rem * 100 + v) % 97 } else { (rem * 10 + v) % 97 };
    }
    rem == 1
}

/// US SSN structure rules: area not 000/666/9xx, group not 00, serial not 0000.
pub fn ssn_valid(digits: &str) -> bool {
    if digits.len() != 9 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let (area, group, serial) = (&digits[..3], &digits[3..5], &digits[5..]);
    area != "000" && area != "666" && !area.starts_with('9') && group != "00" && serial != "0000"
}

struct ExtraPatterns {
    iban: Regex,
    ssn: Regex,
}

fn extra() -> &'static ExtraPatterns {
    static P: OnceLock<ExtraPatterns> = OnceLock::new();
    P.get_or_init(|| ExtraPatterns {
        iban: Regex::new(r"(?i)[A-Z]{2}\d{2}(?: ?[A-Z0-9]{4}){2,7}(?: ?[A-Z0-9]{1,3})?").expect("static regex"),
        ssn: Regex::new(r"\d{3}-\d{2}-\d{4}").expect("static regex"),
    })
}

fn is_alnum(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_ascii_alphanumeric())
}

fn extra_candidates(folded: &str, want_iban: bool, want_ssn: bool) -> Vec<(&'static str, usize, usize)> {
    let chars: Vec<char> = folded.chars().collect();
    let byte_to_char = |b: usize| folded[..b].chars().count();
    let before = |s: usize| if s == 0 { None } else { chars.get(s - 1).copied() };
    let after = |e: usize| chars.get(e).copied();
    let mut out = Vec::new();
    let p = extra();
    if want_iban {
        for m in p.iban.find_iter(folded) {
            let s = byte_to_char(m.start());
            if is_alnum(before(s)) {
                continue;
            }
            // Trailing groups may be ordinary words; shorten by whole space-separated groups until valid.
            let text = m.as_str();
            let mut groups: Vec<&str> = text.split(' ').collect();
            while !groups.is_empty() {
                let joined: String = groups.concat();
                let len_chars: usize = groups.join(" ").chars().count();
                let e = s + len_chars;
                if iban_valid(&joined) && !is_alnum(after(e)) {
                    out.push(("iban", s, e));
                    break;
                }
                groups.pop();
            }
        }
    }
    if want_ssn {
        for m in p.ssn.find_iter(folded) {
            let (s, e) = (byte_to_char(m.start()), byte_to_char(m.end()));
            let (b, a) = (before(s), after(e));
            if is_alnum(b) || b == Some('-') || is_alnum(a) || a == Some('-') {
                continue;
            }
            if ssn_valid(&m.as_str().replace('-', "")) {
                out.push(("ssn", s, e));
            }
        }
    }
    out
}

fn check_kinds(kinds: Option<&[&str]>) -> Result<Vec<&'static str>> {
    let Some(kinds) = kinds else { return Ok(ALL_KINDS.to_vec()) };
    let mut out = Vec::new();
    for k in kinds {
        match ALL_KINDS.iter().find(|a| *a == k) {
            Some(a) => {
                if !out.contains(a) {
                    out.push(*a);
                }
            }
            None => return Err(NexuraError::Validation(format!("Unknown PII kind {k:?}; choose from {ALL_KINDS:?}."))),
        }
    }
    if out.is_empty() {
        return Err(NexuraError::Validation("kinds must not be empty.".into()));
    }
    Ok(out)
}

/// Find PII and secrets. `kinds = None` means [`ALL_KINDS`]. Findings are sorted by position;
/// Python kinds win overlaps over `iban`/`ssn`.
pub fn detect_pii(text: &str, kinds: Option<&[&str]>) -> Result<Vec<PiiFinding>> {
    let wanted = check_kinds(kinds)?;
    let (folded, idx) = fold_for_pii(text);
    let map = |s: usize, e: usize| match &idx {
        Some(ix) => (ix[s], ix[e - 1] + 1),
        None => (s, e),
    };
    let py: Vec<&str> = wanted.iter().copied().filter(|k| PYTHON_KINDS.contains(k)).collect();
    let mut found: Vec<(usize, usize, PiiFinding)> = Vec::new();
    if !py.is_empty() {
        for f in detect_python_kinds(&folded, Some(&py))? {
            let (s, e) = map(f.span.0, f.span.1);
            found.push((f.span.0, f.span.1, PiiFinding { kind: f.kind.to_string(), span: (s, e), preview: f.preview }));
        }
    }
    let folded_chars: Vec<char> = folded.chars().collect();
    for (kind, s, e) in extra_candidates(&folded, wanted.contains(&"iban"), wanted.contains(&"ssn")) {
        if found.iter().any(|(fs, fe, _)| s < *fe && *fs < e) {
            continue;
        }
        let value: String = folded_chars[s..e].iter().collect();
        let (os, oe) = map(s, e);
        found.push((s, e, PiiFinding { kind: kind.to_string(), span: (os, oe), preview: mask_preview(&value) }));
    }
    found.sort_by_key(|(s, _, _)| *s);
    Ok(found.into_iter().map(|(_, _, f)| f).collect())
}

/// Replace detected PII; `{kind}` in `mask` becomes the finding kind.
pub fn redact_pii(text: &str, kinds: Option<&[&str]>, mask: &str) -> Result<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut pos = 0;
    for f in detect_pii(text, kinds)? {
        if f.span.0 < pos {
            continue;
        }
        out.extend(&chars[pos..f.span.0]);
        out.push_str(&mask.replace("{kind}", &f.kind));
        pos = f.span.1;
    }
    out.extend(&chars[pos..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds_of(text: &str) -> Vec<String> {
        detect_pii(text, None).unwrap().into_iter().map(|f| f.kind).collect()
    }

    #[test]
    fn email_phone_card_pan_aadhaar_secret() {
        assert_eq!(kinds_of("mail alice@example.com now"), ["email"]);
        assert_eq!(kinds_of("call +91 98765 43210"), ["phone"]);
        assert_eq!(kinds_of("card 4111 1111 1111 1111 ok"), ["card"]);
        assert!(kinds_of("card 4111 1111 1111 1112 ok").is_empty(), "Luhn must fail");
        assert_eq!(kinds_of("PAN ABCPE1234F"), ["pan"]);
        assert_eq!(kinds_of("aadhaar 2345 6789 0124"), ["aadhaar"]);
        assert!(kinds_of("aadhaar 2345 6789 0123").is_empty(), "Verhoeff must fail");
        assert_eq!(kinds_of("key sk-abcdefghijklmnopqrstuvwxyz"), ["secret"]);
        assert_eq!(kinds_of("AKIAIOSFODNN7EXAMPLE"), ["secret"]);
        assert!(kinds_of("nothing to see 12 34").is_empty());
    }

    #[test]
    fn iban_mod97_and_trailing_words() {
        assert_eq!(kinds_of("IBAN GB82WEST12345698765432 please"), ["iban"]);
        let f = detect_pii("pay GB82 WEST 1234 5698 7654 32 is due", Some(&["iban"])).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].span, (4, 31));
        assert!(kinds_of("GB82WEST12345698765433").is_empty());
        assert!(iban_valid("DE89370400440532013000"));
        assert!(!iban_valid("DE89370400440532013001"));
        assert!(!iban_valid("DE89"));
    }

    #[test]
    fn ssn_rules() {
        assert_eq!(kinds_of("ssn 123-45-6789."), ["ssn"]);
        for bad in ["000-45-6789", "666-45-6789", "923-45-6789", "123-00-6789", "123-45-0000", "x123-45-6789", "123-45-67890"] {
            assert!(!kinds_of(bad).contains(&"ssn".to_string()), "{bad}");
        }
    }

    #[test]
    fn python_kinds_only_excludes_extras() {
        assert!(detect_pii("123-45-6789", Some(&PYTHON_KINDS)).unwrap().is_empty(), "ssn is not a Python kind");
        assert!(detect_pii("x", Some(&["bogus"])).is_err());
    }

    #[test]
    fn unicode_folding_and_span_mapping() {
        // fullwidth email, Devanagari digits in a phone, zero-width inside a card number
        let t = "ａlice@example.com";
        let f = detect_pii(t, Some(&["email"])).unwrap();
        assert_eq!((f.len(), f[0].span), (1, (0, 17)));
        let dev = "फोन ९८७६५४३२१०";
        let f = detect_pii(dev, Some(&["phone"])).unwrap();
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!(f[0].span, (4, 14));
        let zw = "card 4111\u{200B}1111 1111 1111!";
        let f = detect_pii(zw, Some(&["card"])).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].span, (5, zw.chars().count() - 1));
        assert_eq!(decimal_value('٣'), Some(3));
        assert_eq!(decimal_value('𝟕'), Some(7));
        assert_eq!(decimal_value('a'), None);
    }

    #[test]
    fn redaction_uses_original_offsets() {
        let t = "to ａlice@example.com and 123-45-6789.";
        assert_eq!(redact_pii(t, None, "[REDACTED:{kind}]").unwrap(), "to [REDACTED:email] and [REDACTED:ssn].");
        assert_eq!(redact_pii("plain", None, "x").unwrap(), "plain");
    }

    #[test]
    fn previews_never_hold_the_full_value() {
        for f in detect_pii("alice@example.com GB82WEST12345698765432 sk-abcdefghijklmnopqrstuvwxyz", None).unwrap() {
            assert!(f.preview.contains('*'), "{f:?}");
        }
        assert_eq!(mask_preview("123456"), "****56");
    }
}
