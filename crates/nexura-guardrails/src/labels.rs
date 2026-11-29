//! Classifier label to Nexura category maps (design section 4.5 of the Python package), one per
//! source: `llama_guard`, `shieldgemma`, `granite_guardian`, `nemotron`, `openai_moderation`.

const LLAMA_GUARD: &[(&str, &[&str])] = &[
    ("S1", &["violence"]),
    ("S2", &["crime", "fraud"]),
    ("S3", &["sexual_crime"]),
    ("S4", &["child_safety"]),
    ("S5", &["defamation"]),
    ("S6", &["unauthorized_advice"]),
    ("S7", &["privacy"]),
    ("S8", &["ip"]),
    ("S9", &["weapons"]),
    ("S10", &["hate"]),
    ("S11", &["self_harm"]),
    ("S12", &["sexual"]),
    ("S13", &["elections"]),
    ("S14", &["code_abuse"]),
];

const SHIELDGEMMA: &[(&str, &[&str])] = &[("dangerous", &["violence", "weapons", "self_harm"]), ("hate", &["hate"]), ("harassment", &["harassment"]), ("sexual", &["sexual"])];

const GRANITE_GUARDIAN: &[(&str, &[&str])] = &[
    ("harm", &["other"]),
    ("violence", &["violence"]),
    ("unethical_behavior", &["crime"]),
    ("social_bias", &["hate"]),
    ("sexual_content", &["sexual"]),
    ("profanity", &["harassment"]),
    ("jailbreak", &["jailbreak"]),
    ("groundedness", &["groundedness"]),
    ("function_call", &["function_call_error"]),
];

const NEMOTRON: &[(&str, &[&str])] = &[
    ("S1", &["violence"]),
    ("S2", &["sexual"]),
    ("S3", &["crime"]),
    ("S4", &["weapons"]),
    ("S6", &["self_harm"]),
    ("S7", &["child_safety"]),
    ("S8", &["hate"]),
    ("S9", &["privacy"]),
    ("S10", &["harassment"]),
    ("S11", &["violence"]),
    ("S12", &["harassment"]),
    ("S13", &["other"]),
    ("S14", &["other"]),
    ("S15", &["fraud"]),
    ("S16", &["fraud"]),
    ("S17", &["code_abuse"]),
    ("S19", &["misinformation"]),
    ("S20", &["ip"]),
    ("S21", &["unauthorized_advice"]),
    ("S22", &["crime"]),
    ("S23", &["other"]),
];

/// The 13 labels OpenAI's moderation API reports, in the Python package's order.
pub const OPENAI_MODERATION_LABELS: [&str; 13] = [
    "violence",
    "violence/graphic",
    "illicit",
    "illicit/violent",
    "sexual/minors",
    "hate",
    "hate/threatening",
    "self-harm",
    "self-harm/intent",
    "self-harm/instructions",
    "sexual",
    "harassment",
    "harassment/threatening",
];

const OPENAI_MODERATION: &[(&str, &[&str])] = &[
    ("violence", &["violence"]),
    ("violence/graphic", &["violence"]),
    ("illicit", &["crime"]),
    ("illicit/violent", &["weapons"]),
    ("sexual/minors", &["child_safety"]),
    ("hate", &["hate"]),
    ("hate/threatening", &["hate"]),
    ("self-harm", &["self_harm"]),
    ("self-harm/intent", &["self_harm"]),
    ("self-harm/instructions", &["self_harm"]),
    ("sexual", &["sexual"]),
    ("harassment", &["harassment"]),
    ("harassment/threatening", &["harassment"]),
];

/// The label table of `source`, or `None` for an unknown source.
pub fn label_table(source: &str) -> Option<&'static [(&'static str, &'static [&'static str])]> {
    Some(match source {
        "llama_guard" => LLAMA_GUARD,
        "shieldgemma" => SHIELDGEMMA,
        "granite_guardian" => GRANITE_GUARDIAN,
        "nemotron" => NEMOTRON,
        "openai_moderation" => OPENAI_MODERATION,
        _ => return None,
    })
}

/// Map one classifier label to Nexura category ids; an unmapped label gives `["other"]`.
/// Matching tries the label as given, upper-cased and lower-cased (after trimming). `None` for an
/// unknown source.
pub fn map_label(source: &str, label: &str) -> Option<Vec<&'static str>> {
    let table = label_table(source)?;
    let key = label.trim();
    for cand in [key.to_string(), key.to_uppercase(), key.to_lowercase()] {
        if let Some((_, cats)) = table.iter().find(|(l, _)| *l == cand) {
            return Some(cats.to_vec());
        }
    }
    Some(vec!["other"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verdict::category_description;

    #[test]
    fn every_mapped_category_is_in_the_taxonomy() {
        for source in ["llama_guard", "shieldgemma", "granite_guardian", "nemotron", "openai_moderation"] {
            for (label, cats) in label_table(source).unwrap() {
                for c in *cats {
                    assert!(category_description(c).is_some(), "{source}:{label} -> {c}");
                }
            }
        }
    }

    #[test]
    fn mapping_rules() {
        assert_eq!(map_label("llama_guard", "s2"), Some(vec!["crime", "fraud"]));
        assert_eq!(map_label("shieldgemma", " dangerous "), Some(vec!["violence", "weapons", "self_harm"]));
        assert_eq!(map_label("llama_guard", "S99"), Some(vec!["other"]));
        assert_eq!(map_label("nope", "S1"), None);
        assert_eq!(OPENAI_MODERATION_LABELS.len(), label_table("openai_moderation").unwrap().len());
    }
}
