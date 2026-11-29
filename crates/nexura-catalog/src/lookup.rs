//! Model key resolution, following LiteLLM's `get_model_info` candidate order (spec 06 section 5.5).
//!
//! Candidates are tried in this order and matched case-insensitively; the first row whose provider
//! is compatible wins:
//!
//! 1. `{provider}/{model}` (the model is used as is if it already starts with `{provider}/`)
//! 2. `{model}` exactly as given
//! 3. the region-free combined name (`bedrock_mantle/{region}/{id}` becomes `bedrock_mantle/{id}`)
//! 4. the split model: the part after the provider prefix, with Bedrock routing prefixes
//!    (`converse/`, `invoke/`, a region segment), cross-region prefixes (`us.`, `eu.`, ...) and ARNs removed
//! 5. `{provider}/{stripped}`, where stripped drops `@latest`, dated snapshot suffixes
//!    (`-2024-08-06`, `-20240806`, `@20240806`), Vertex/Gemini/Databricks `-001` stable suffixes and
//!    reduces a fine-tune id `ft:base:org:suffix:id` to `ft:base`
//! 6. `{stripped}` bare
//! 7. the doubled key `{provider}/{provider}/{split}` and, for Vertex, `{provider}/meta/{split}`
//!
//! When `provider` is given explicitly, a row must also be compatible with it: rows without
//! `litellm_provider` match anything; otherwise the slugs must be equal, with the relaxations
//! `vertex_ai*`, `fireworks_ai*`, `bedrock*` (family match), anything for `litellm_proxy`,
//! `github` and `nadir`, and `azure`/`openai` rows for `azure_ai`. When the provider is only
//! inferred from a `provider/` prefix in the model string, no compatibility check applies.
//!
//! Not ported: LiteLLM's rule-based "capability generalisation" for unseen model names and the
//! per-provider vendor API queries.

use crate::catalog::Catalog;
use crate::row::ModelRow;

fn normalize_provider(p: &str) -> String {
    let p = p.trim().to_lowercase();
    if p == "vertex_ai_beta" { "vertex_ai".into() } else { p }
}

fn provider_matches(requested: &str, row_provider: Option<&str>) -> bool {
    let Some(rp) = row_provider else { return true };
    let rp = rp.to_lowercase();
    if rp == requested {
        return true;
    }
    match requested {
        "litellm_proxy" | "github" | "nadir" => true,
        "azure_ai" => rp == "azure" || rp == "openai",
        r if r.starts_with("vertex_ai") => rp.starts_with("vertex_ai"),
        r if r.starts_with("fireworks_ai") => rp.starts_with("fireworks_ai"),
        r if r.starts_with("bedrock") => rp.starts_with("bedrock"),
        _ => false,
    }
}

fn looks_like_region(seg: &str) -> bool {
    seg.contains('-') && seg.bytes().any(|b| b.is_ascii_digit()) && !seg.contains('.')
}

fn strip_bedrock(rest: &str) -> String {
    let mut s = rest;
    if s.starts_with("arn:") {
        if let Some(i) = s.rfind('/') {
            s = &s[i + 1..];
        }
    }
    while let Some((head, tail)) = s.split_once('/') {
        if matches!(head, "converse" | "invoke" | "converse_like") || looks_like_region(head) {
            s = tail;
        } else {
            break;
        }
    }
    for p in ["us-gov.", "global.", "apac.", "us.", "eu.", "ap.", "au.", "jp.", "ca.", "us-gov-west-1."] {
        if let Some(t) = s.strip_prefix(p) {
            if t.contains('.') {
                return t.to_string();
            }
        }
    }
    s.to_string()
}

fn is_date8(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit())
}

fn strip_snapshot(model: &str, provider: Option<&str>) -> String {
    let mut s = model.to_string();
    if s.starts_with("ft:") {
        let mut parts = s.splitn(3, ':');
        if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
            return format!("{a}:{b}");
        }
    }
    if let Some(t) = s.strip_suffix("@latest") {
        s = t.to_string();
    }
    if let Some((head, tail)) = s.rsplit_once('@') {
        if is_date8(tail) {
            s = head.to_string();
        }
    }
    let b = s.as_bytes();
    // -YYYY-MM-DD
    if s.len() > 11 {
        let t = &s[s.len() - 11..];
        let tb = t.as_bytes();
        if tb[0] == b'-' && tb[5] == b'-' && tb[8] == b'-' && [1usize, 2, 3, 4, 6, 7, 9, 10].iter().all(|&i| tb[i].is_ascii_digit()) {
            return s[..s.len() - 11].to_string();
        }
    }
    // -YYYYMMDD
    if b.len() > 9 && b[b.len() - 9] == b'-' && is_date8(&s[s.len() - 8..]) {
        return s[..s.len() - 9].to_string();
    }
    let vertexish = provider.is_some_and(|p| p.starts_with("vertex_ai") || p == "gemini" || p == "databricks");
    if vertexish && s.len() > 4 && s.ends_with(|c: char| c.is_ascii_digit()) {
        let t = &s[s.len() - 4..];
        if t.starts_with('-') && t[1..].bytes().all(|b| b.is_ascii_digit()) {
            return s[..s.len() - 4].to_string();
        }
    }
    s
}

/// The ordered candidate keys for a lookup, and the provider to enforce (explicit providers only).
pub(crate) fn candidates(model: &str, provider: Option<&str>) -> (Vec<String>, Option<String>) {
    let explicit = provider.filter(|p| !p.trim().is_empty()).map(normalize_provider);
    let (prov, rest, combined): (Option<String>, &str, String) = match &explicit {
        Some(p) => {
            let family = ["bedrock", "vertex_ai", "fireworks_ai"].into_iter().find(|f| p.starts_with(f));
            let raw = provider.map(|r| r.trim().to_lowercase());
            let mut rest = model;
            for pre in [Some(p.as_str()), raw.as_deref(), family].into_iter().flatten() {
                let pre = format!("{pre}/");
                if model.len() > pre.len() && model[..pre.len()].eq_ignore_ascii_case(&pre) {
                    rest = &model[pre.len()..];
                    break;
                }
            }
            (Some(p.clone()), rest, format!("{p}/{rest}"))
        }
        None => match model.split_once('/') {
            Some((p, r)) => (Some(normalize_provider(p)), r, model.to_string()),
            None => (None, model, model.to_string()),
        },
    };
    let prov_s = prov.as_deref();
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    push(combined);
    push(model.to_string());
    if prov_s == Some("bedrock_mantle") {
        if let Some((seg, tail)) = rest.split_once('/') {
            if looks_like_region(seg) {
                push(format!("bedrock_mantle/{tail}"));
            }
        }
    }
    let split = if prov_s.is_some_and(|p| p.starts_with("bedrock")) { strip_bedrock(rest) } else { rest.to_string() };
    push(split.clone());
    let stripped = strip_snapshot(&split, prov_s);
    if let Some(p) = prov_s {
        push(format!("{p}/{stripped}"));
    }
    push(stripped.clone());
    if let Some((_, base)) = stripped.split_once("ft:") {
        push(base.to_string());
    }
    if let Some(p) = prov_s {
        push(format!("{p}/{p}/{split}"));
        if p.starts_with("vertex_ai") {
            push(format!("{p}/meta/{split}"));
        }
    }
    (out, explicit)
}

/// Resolve `model` against `catalog`; see the module docs for the order.
pub(crate) fn resolve<'a>(catalog: &'a Catalog, model: &str, provider: Option<&str>) -> Option<(&'a str, &'a ModelRow)> {
    let (cands, enforce) = candidates(model, provider);
    for c in cands {
        let found = match &enforce {
            Some(p) => catalog.get_key_where(&c, |r| provider_matches(p, r.litellm_provider.as_deref())),
            None => catalog.get_key(&c),
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips() {
        assert_eq!(strip_snapshot("gpt-4o-2024-08-06", None), "gpt-4o");
        assert_eq!(strip_snapshot("claude-3-5-sonnet-20241022", None), "claude-3-5-sonnet");
        assert_eq!(strip_snapshot("gemini-1.5-pro-001", Some("vertex_ai")), "gemini-1.5-pro");
        assert_eq!(strip_snapshot("gemini-1.5-pro-001", Some("openai")), "gemini-1.5-pro-001");
        assert_eq!(strip_snapshot("ft:gpt-3.5-turbo:org:sfx:id", None), "ft:gpt-3.5-turbo");
        assert_eq!(strip_snapshot("claude-3@20240229", None), "claude-3");
        assert_eq!(strip_snapshot("m@latest", None), "m");
    }

    #[test]
    fn bedrock_prefixes() {
        assert_eq!(strip_bedrock("us.anthropic.claude-3-sonnet-20240229-v1:0"), "anthropic.claude-3-sonnet-20240229-v1:0");
        assert_eq!(strip_bedrock("invoke/us-west-2/anthropic.claude-v2"), "anthropic.claude-v2");
        assert_eq!(strip_bedrock("arn:aws:bedrock:us-east-1:123:foundation-model/amazon.titan-embed-text-v1"), "amazon.titan-embed-text-v1");
        assert_eq!(strip_bedrock("amazon.titan"), "amazon.titan");
    }
}
