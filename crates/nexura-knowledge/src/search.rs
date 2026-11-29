//! Hybrid search primitives: query terms, weighted RRF fusion (ports of Python `hybrid.py`),
//! highlights, snippets and hit construction.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use nexura_core::{Filter, VectorRecord};
use nexura_vectorstores::weighted_rrf;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::model::{Citation, SearchHit};

/// Longest query prefix considered (code points).
pub const MAX_QUERY_CHARS: usize = 2000;
/// Longest single term (code points).
pub const MAX_TERM_LEN: usize = 256;
/// Most distinct terms used.
pub const MAX_QUERY_TERMS: usize = 32;
/// Snippet window (code points).
pub const SNIPPET_CHARS: usize = 500;
/// Default RRF damping constant.
pub const DEFAULT_RRF_K: u32 = 60;
/// Default cosine floor of the vector ranker.
pub const DEFAULT_MIN_VECTOR_SCORE: f64 = 0.05;
/// Maximum highlights per hit.
pub const MAX_HIGHLIGHTS: usize = 20;

/// A hybrid search request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchRequest {
    /// Workspace id.
    pub workspace_id: String,
    /// Collection id.
    pub collection_id: String,
    /// Free-text query.
    pub query: String,
    /// Hits to return, clamped to `1..=max_top_k` (default 5).
    pub top_k: usize,
    /// RRF weight of the vector ranker (default 1.0; 0 disables it).
    pub vector_weight: f64,
    /// RRF weight of the keyword ranker (default 1.0; 0 disables it).
    pub keyword_weight: f64,
    /// RRF damping constant (default 60).
    pub rrf_k: u32,
    /// Vector scores must be strictly above this (default 0.05).
    pub min_vector_score: f64,
    /// Drop hits whose normalised fused score is below this (default 0).
    pub min_score: f64,
    /// Metadata filter over chunk metadata (system fields such as `document_id`, `title`,
    /// `chunk_index`; caller metadata under `metadata.<key>`).
    #[serde(default)]
    pub filter: Option<Filter>,
}

impl SearchRequest {
    /// Request with the Python defaults.
    pub fn new(workspace_id: impl Into<String>, collection_id: impl Into<String>, query: impl Into<String>) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            collection_id: collection_id.into(),
            query: query.into(),
            top_k: 5,
            vector_weight: 1.0,
            keyword_weight: 1.0,
            rrf_k: DEFAULT_RRF_K,
            min_vector_score: DEFAULT_MIN_VECTOR_SCORE,
            min_score: 0.0,
            filter: None,
        }
    }

    /// Set `top_k`.
    pub fn with_top_k(mut self, k: usize) -> Self {
        self.top_k = k;
        self
    }

    /// Set the two RRF weights.
    pub fn with_weights(mut self, vector: f64, keyword: f64) -> Self {
        self.vector_weight = vector;
        self.keyword_weight = keyword;
        self
    }

    /// Set a metadata filter.
    pub fn with_filter(mut self, filter: Filter) -> Self {
        self.filter = Some(filter);
        self
    }

    /// Set the minimum normalised fused score.
    pub fn with_min_score(mut self, min_score: f64) -> Self {
        self.min_score = min_score;
        self
    }
}

/// Safe lowercase search terms: runs of word characters or Devanagari, first 2000 chars of the
/// query, at most 256 chars per term, distinct, at most 32 terms. No FTS syntax survives.
pub fn extract_query_terms(query: &str) -> Vec<String> {
    let head: String = query.chars().take(MAX_QUERY_CHARS).collect();
    let mut out: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let mut cur = String::new();
    let mut flush = |cur: &mut String, out: &mut Vec<String>| {
        if cur.is_empty() {
            return;
        }
        let term: String = cur.to_lowercase().chars().take(MAX_TERM_LEN).collect();
        cur.clear();
        if !term.is_empty() && seen.insert(term.clone()) {
            out.push(term);
        }
    };
    for ch in head.chars() {
        let word = ch.is_alphanumeric() || ch == '_' || ('\u{0900}'..='\u{097F}').contains(&ch) || is_mark(ch);
        if word {
            cur.push(ch);
        } else {
            flush(&mut cur, &mut out);
        }
        if out.len() >= MAX_QUERY_TERMS {
            return out;
        }
    }
    flush(&mut cur, &mut out);
    out.truncate(MAX_QUERY_TERMS);
    out
}

fn is_mark(ch: char) -> bool {
    // Combining marks inside words (accents, Indic signs outside the Devanagari block).
    matches!(ch as u32, 0x0300..=0x036F | 0x0980..=0x0DFF | 0x200C | 0x200D)
}

/// FTS5 `MATCH` expression: every term double-quoted (inner quotes doubled), joined by `OR`.
pub fn fts_expression(terms: &[String]) -> String {
    terms.iter().map(|t| format!("\"{}\"", t.replace('"', "\"\""))).collect::<Vec<_>>().join(" OR ")
}

/// Result of [`fuse_rankings`].
#[derive(Debug, Clone, PartialEq)]
pub struct Fused {
    /// Chunk ids in result order, at most `top_k`.
    pub ordered: Vec<String>,
    /// Normalised fused score per surviving id.
    pub scores: HashMap<String, f64>,
}

/// Weighted RRF fusion of the two rankings, exactly as Python `fuse_rankings`.
///
/// `fused[id] = sum(weight_r / (rrf_k + rank_r))` with 1-based ranks, divided by the best
/// achievable score (rank 1 in every enabled ranker) and capped at 1. Ids below `min_score`
/// are dropped. Ties: found by both rankers first, then keyword rank, then vector score
/// (descending), then chunk id.
#[allow(clippy::too_many_arguments)]
pub fn fuse_rankings(
    vector_ids: &[String],
    vector_scores: &HashMap<String, f64>,
    keyword_ids: &[String],
    vector_weight: f64,
    keyword_weight: f64,
    rrf_k: u32,
    min_score: f64,
    top_k: usize,
) -> Fused {
    let mut fused = weighted_rrf(&[(vector_ids.to_vec(), vector_weight), (keyword_ids.to_vec(), keyword_weight)], rrf_k);
    let k1 = f64::from(rrf_k) + 1.0;
    let best = (if vector_weight > 0.0 { vector_weight } else { 0.0 }) / k1 + (if keyword_weight > 0.0 { keyword_weight } else { 0.0 }) / k1;
    if best > 0.0 {
        for v in fused.values_mut() {
            *v = (*v / best).min(1.0);
        }
    }
    fused.retain(|_, v| *v >= min_score);
    let keyword_rank: HashMap<&str, usize> = keyword_ids.iter().enumerate().map(|(i, c)| (c.as_str(), i)).collect();
    let kw_len = keyword_rank.len();
    let mut ids: Vec<String> = fused.keys().cloned().collect();
    let found = |c: &str| usize::from(keyword_rank.contains_key(c)) + usize::from(vector_scores.contains_key(c));
    ids.sort_by(|a, b| {
        fused[b]
            .partial_cmp(&fused[a])
            .unwrap_or(Ordering::Equal)
            .then_with(|| found(b).cmp(&found(a)))
            .then_with(|| keyword_rank.get(a.as_str()).copied().unwrap_or(kw_len).cmp(&keyword_rank.get(b.as_str()).copied().unwrap_or(kw_len)))
            .then_with(|| {
                let va = vector_scores.get(a).copied().unwrap_or(0.0);
                let vb = vector_scores.get(b).copied().unwrap_or(0.0);
                vb.partial_cmp(&va).unwrap_or(Ordering::Equal)
            })
            .then_with(|| a.cmp(b))
    });
    ids.truncate(top_k);
    Fused { ordered: ids, scores: fused }
}

/// Case-insensitive spans (code points) of the terms in `text`, longest term first, at most `limit`.
pub fn highlights(text: &str, terms: &[String], limit: usize) -> Vec<(usize, usize)> {
    if terms.is_empty() {
        return Vec::new();
    }
    let mut sorted: Vec<&String> = terms.iter().collect();
    sorted.sort_by_key(|t| std::cmp::Reverse(t.chars().count()));
    let pattern = sorted.iter().map(|t| regex::escape(t)).collect::<Vec<_>>().join("|");
    let Ok(re): Result<Regex, _> = RegexBuilder::new(&pattern).case_insensitive(true).build() else {
        return Vec::new();
    };
    re.find_iter(text)
        .take(limit)
        .map(|m| (text[..m.start()].chars().count(), text[..m.end()].chars().count()))
        .collect()
}

/// Convert a code-point index of `text` to a UTF-16 code-unit offset.
pub fn utf16_offset(chars: &[char], index: usize) -> usize {
    index + chars[..index.min(chars.len())].iter().filter(|c| (**c as u32) > 0xFFFF).count()
}

/// Window of at most [`SNIPPET_CHARS`] around the first match with spans re-based to it.
pub fn make_snippet(text: &str, spans: &[(usize, usize)]) -> (String, Vec<(usize, usize)>) {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= SNIPPET_CHARS {
        return (text.to_string(), spans.to_vec());
    }
    let start = spans.first().map_or(0, |s| s.0.saturating_sub(80));
    let end = (start + SNIPPET_CHARS).min(chars.len());
    let rebased = spans.iter().filter(|(s, e)| *s >= start && *e <= end).map(|(s, e)| (s - start, e - start)).collect();
    (chars[start..end].iter().collect(), rebased)
}

/// A chunk joined with its document, as read back from the vector store record.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkRow {
    /// Chunk id.
    pub chunk_id: String,
    /// Document id.
    pub document_id: String,
    /// Chunk position.
    pub chunk_index: usize,
    /// Chunk text.
    pub text: String,
    /// Start offset.
    pub start_char: usize,
    /// End offset.
    pub end_char: usize,
    /// Document title.
    pub title: String,
    /// Source URI.
    pub source_uri: Option<String>,
    /// First page when known.
    pub page_start: Option<u32>,
    /// Last page when known.
    pub page_end: Option<u32>,
    /// Full record metadata.
    pub metadata: Map<String, Value>,
}

impl ChunkRow {
    /// Decode a knowledge-base vector record.
    pub fn from_record(r: &VectorRecord) -> Self {
        let m = &r.metadata;
        let s = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_string);
        let n = |k: &str| m.get(k).and_then(Value::as_u64);
        Self {
            chunk_id: r.id.clone(),
            document_id: s("document_id").unwrap_or_default(),
            chunk_index: n("chunk_index").unwrap_or(0) as usize,
            text: r.text.clone().unwrap_or_default(),
            start_char: n("start_char").unwrap_or(0) as usize,
            end_char: n("end_char").unwrap_or(0) as usize,
            title: s("title").unwrap_or_default(),
            source_uri: s("source_uri"),
            page_start: n("page_start").map(|v| v as u32),
            page_end: n("page_end").map(|v| v as u32),
            metadata: m.clone(),
        }
    }
}

/// Build hits in `fused.ordered` order; ids without a row are skipped. `citation_id` is the
/// 1-based position among the ordered ids (as in Python).
pub fn build_hits(
    fused: &Fused,
    rows: &[ChunkRow],
    terms: &[String],
    vector_ids: &[String],
    keyword_ids: &[String],
    vector_scores: &HashMap<String, f64>,
) -> Vec<SearchHit> {
    let by_id: HashMap<&str, &ChunkRow> = rows.iter().map(|r| (r.chunk_id.as_str(), r)).collect();
    let mut hits = Vec::new();
    for (position, cid) in fused.ordered.iter().enumerate() {
        let Some(r) = by_id.get(cid.as_str()) else { continue };
        let spans = highlights(&r.text, terms, MAX_HIGHLIGHTS);
        let (snippet, rebased) = make_snippet(&r.text, &spans);
        let snip_chars: Vec<char> = snippet.chars().collect();
        let u16_spans = rebased.iter().map(|(s, e)| (utf16_offset(&snip_chars, *s), utf16_offset(&snip_chars, *e))).collect();
        let v_rank = vector_ids.iter().position(|c| c == cid).map(|i| i + 1);
        let k_rank = keyword_ids.iter().position(|c| c == cid).map(|i| i + 1);
        let mut matched = Vec::new();
        if v_rank.is_some() {
            matched.push("vector".to_string());
        }
        if k_rank.is_some() {
            matched.push("keyword".to_string());
        }
        hits.push(SearchHit {
            chunk_id: cid.clone(),
            document_id: r.document_id.clone(),
            title: r.title.clone(),
            chunk_index: r.chunk_index,
            text: r.text.clone(),
            snippet,
            highlights: u16_spans,
            highlights_cp: rebased,
            score: fused.scores[cid],
            vector_rank: v_rank,
            keyword_rank: k_rank,
            vector_score: vector_scores.get(cid).copied(),
            matched_by: matched,
            metadata: r.metadata.clone(),
            citation: Citation {
                citation_id: format!("[{}]", position + 1),
                document_id: r.document_id.clone(),
                title: r.title.clone(),
                chunk_index: r.chunk_index,
                chunk_id: cid.clone(),
                start_char: r.start_char,
                end_char: r.end_char,
                source_uri: r.source_uri.clone(),
                page_start: r.page_start,
                page_end: r.page_end,
            },
        });
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn scores(v: &[(&str, f64)]) -> HashMap<String, f64> {
        v.iter().map(|(k, s)| (k.to_string(), *s)).collect()
    }

    #[test]
    fn terms_are_lowercase_distinct_and_bounded() {
        assert_eq!(extract_query_terms("Hello, WORLD! hello foo_bar \"quoted\" OR x*"), ["hello", "world", "foo_bar", "quoted", "or", "x"]);
        assert!(extract_query_terms("  ,,, ").is_empty());
        assert_eq!(extract_query_terms("नमस्ते दुनिया"), ["नमस्ते", "दुनिया"]);
        let many: String = (0..100).map(|i| format!("t{i} ")).collect();
        assert_eq!(extract_query_terms(&many).len(), 32);
        let long = "a".repeat(300);
        assert_eq!(extract_query_terms(&long)[0].chars().count(), 256);
        let tail = format!("{}zzz", "a ".repeat(1000));
        assert_eq!(extract_query_terms(&tail), ["a"]); // "zzz" is beyond 2000 chars
    }

    #[test]
    fn fts_expression_quotes_terms() {
        assert_eq!(fts_expression(&ids(&["a", "b"])), "\"a\" OR \"b\"");
        assert_eq!(fts_expression(&ids(&["a\"b"])), "\"a\"\"b\"");
    }

    #[test]
    fn rrf_parity_both_rankers_hand_computed() {
        // vector: A,B,C   keyword: B,D     weights 1/1, k=60
        // A = 1/61                 = 0.016393442622950821
        // B = 1/62 + 1/61          = 0.032522474881015
        // C = 1/63                 = 0.015873015873015872
        // D = 1/62                 = 0.016129032258064516
        // best = 2/61 = 0.03278688524590164
        let vs = scores(&[("A", 0.9), ("B", 0.8), ("C", 0.7)]);
        let f = fuse_rankings(&ids(&["A", "B", "C"]), &vs, &ids(&["B", "D"]), 1.0, 1.0, 60, 0.0, 10);
        let best = 2.0 / 61.0;
        let expect = |x: f64| x / best;
        assert_eq!(f.ordered, ["B", "A", "D", "C"]);
        assert!((f.scores["B"] - expect(1.0 / 62.0 + 1.0 / 61.0)).abs() < 1e-12);
        assert!((f.scores["B"] - 0.991935483870968).abs() < 1e-12);
        assert!((f.scores["A"] - 0.5).abs() < 1e-12);
        assert!((f.scores["D"] - 0.491935483870968).abs() < 1e-12);
        assert!((f.scores["C"] - 0.484126984126984).abs() < 1e-12);
    }

    #[test]
    fn rrf_top_rank_in_every_ranker_scores_one() {
        let vs = scores(&[("A", 0.5)]);
        let f = fuse_rankings(&ids(&["A"]), &vs, &ids(&["A"]), 1.0, 1.0, 60, 0.0, 5);
        assert!((f.scores["A"] - 1.0).abs() < 1e-12);
        // weights 0.7 / 0.3: best = 1.0/61; A only in vector => 0.7/61 / (1.0/61) = 0.7
        let f = fuse_rankings(&ids(&["A"]), &vs, &[], 0.7, 0.3, 60, 0.0, 5);
        assert!((f.scores["A"] - 0.7).abs() < 1e-12);
        // keyword disabled (weight 0): best = 1/61 only, keyword contributes nothing
        let f = fuse_rankings(&ids(&["A"]), &vs, &ids(&["B"]), 1.0, 0.0, 60, 0.0, 5);
        assert!((f.scores["A"] - 1.0).abs() < 1e-12);
        assert_eq!(f.scores["B"], 0.0);
        // different rrf_k: 1/(10+2) over 2/(10+1)
        let f = fuse_rankings(&ids(&["X", "A"]), &scores(&[("X", 0.9), ("A", 0.5)]), &[], 1.0, 1.0, 10, 0.0, 5);
        assert!((f.scores["A"] - (1.0 / 12.0) / (2.0 / 11.0)).abs() < 1e-12);
    }

    #[test]
    fn rrf_min_score_and_top_k() {
        let vs = scores(&[("A", 0.9), ("B", 0.8), ("C", 0.7)]);
        let f = fuse_rankings(&ids(&["A", "B", "C"]), &vs, &ids(&["B", "D"]), 1.0, 1.0, 60, 0.49, 10);
        assert_eq!(f.ordered, ["B", "A", "D"]); // C = 0.484 dropped
        assert!(!f.scores.contains_key("C"));
        let f = fuse_rankings(&ids(&["A", "B", "C"]), &vs, &ids(&["B", "D"]), 1.0, 1.0, 60, 0.0, 2);
        assert_eq!(f.ordered, ["B", "A"]);
    }

    #[test]
    fn rrf_tie_breaks() {
        // vector: V1; keyword: K1. Same fused score (rank 1 each, weights equal, 1/61 each).
        // Both found by one ranker -> keyword rank (K1 has rank 0, V1 gets len=1) -> K1 first.
        let vs = scores(&[("V1", 0.9)]);
        let f = fuse_rankings(&ids(&["V1"]), &vs, &ids(&["K1"]), 1.0, 1.0, 60, 0.0, 5);
        assert_eq!(f.ordered, ["K1", "V1"]);
        // two vector-only chunks at different ranks never tie, but equal scores via zero weights:
        // keyword disabled and vector weight 0 -> best = 0, raw fused = 0 for all; then ties go
        // by found count (equal), keyword rank (equal), vector score desc, chunk id.
        let vs = scores(&[("b", 0.5), ("a", 0.5), ("c", 0.9)]);
        let f = fuse_rankings(&ids(&["b", "a", "c"]), &vs, &[], 0.0, 0.0, 60, 0.0, 5);
        assert_eq!(f.ordered, ["c", "a", "b"]);
        // found by both beats found by one when fused equal: construct with equal ranks
        // vector: [X, Y]  keyword: [Y]  -> Y = 1/62+1/61, X = 1/61; not equal, sanity only
        let vs = scores(&[("X", 0.9), ("Y", 0.8)]);
        let f = fuse_rankings(&ids(&["X", "Y"]), &vs, &ids(&["Y"]), 1.0, 1.0, 60, 0.0, 5);
        assert_eq!(f.ordered, ["Y", "X"]);
        // exact tie: weight asymmetry makes vector rank1 (w=1)/(61) vs keyword rank1(w=1)/61 only
        // when ids differ; same score, one ranker each, keyword rank beats vector-only.
        let f = fuse_rankings(&ids(&["Z"]), &scores(&[("Z", 0.99)]), &ids(&["A"]), 1.0, 1.0, 60, 0.0, 5);
        assert_eq!(f.ordered, ["A", "Z"]);
        // equal keyword rank sentinel, equal vector score -> chunk id
        let f = fuse_rankings(&ids(&["q", "p"]), &scores(&[("q", 0.5), ("p", 0.5)]), &[], 0.0, 0.0, 60, 0.0, 5);
        assert_eq!(f.ordered, ["p", "q"]);
    }

    #[test]
    fn highlights_snippets_and_utf16() {
        let text = "The Quick brown fox; the QUICK one";
        let spans = highlights(text, &ids(&["quick", "the"]), 20);
        assert_eq!(spans, vec![(0, 3), (4, 9), (21, 24), (25, 30)]);
        assert!(highlights(text, &[], 20).is_empty());
        assert_eq!(highlights(text, &ids(&["the"]), 1).len(), 1);
        // regex metacharacters are escaped
        assert_eq!(highlights("a.b axb", &ids(&["a.b"]), 20), vec![(0, 3)]);

        // short text: whole text, spans untouched
        let (snip, rebased) = make_snippet("hello world", &[(6, 11)]);
        assert_eq!((snip.as_str(), rebased), ("hello world", vec![(6, 11)]));
        // long text: window starts 80 before the first match, 500 chars long, spans rebased
        let long = format!("{}needle{}", "x".repeat(300), "y".repeat(600));
        let spans = highlights(&long, &ids(&["needle"]), 20);
        let (snip, rebased) = make_snippet(&long, &spans);
        assert_eq!(snip.chars().count(), 500);
        assert_eq!(rebased, vec![(80, 86)]);
        // match at the very start: window begins at 0
        let (_, r) = make_snippet(&format!("needle{}", "z".repeat(600)), &[(0, 6)]);
        assert_eq!(r, vec![(0, 6)]);
        // UTF-16: an astral char before the match counts as two units
        let chars: Vec<char> = "😀ab".chars().collect();
        assert_eq!(utf16_offset(&chars, 1), 2);
        assert_eq!(utf16_offset(&chars, 3), 4);
    }

    #[test]
    fn build_hits_cites_and_reports_ranks() {
        let mk = |id: &str, text: &str| {
            let mut m = Map::new();
            m.insert("document_id".into(), "doc1".into());
            m.insert("title".into(), "Guide".into());
            m.insert("chunk_index".into(), 3.into());
            m.insert("start_char".into(), 10.into());
            m.insert("end_char".into(), 40.into());
            m.insert("source_uri".into(), "file:///g.md".into());
            m.insert("page_start".into(), 2.into());
            m.insert("page_end".into(), 3.into());
            ChunkRow::from_record(&VectorRecord::new(id, vec![1.0]).with_text(text).with_metadata(m))
        };
        let rows = vec![mk("c1", "alpha beta"), mk("c2", "gamma 😀 beta")];
        let vs = scores(&[("c2", 0.8)]);
        let fused = fuse_rankings(&ids(&["c2"]), &vs, &ids(&["c1", "c2"]), 1.0, 1.0, 60, 0.0, 5);
        let hits = build_hits(&fused, &rows, &ids(&["beta"]), &ids(&["c2"]), &ids(&["c1", "c2"]), &vs);
        assert_eq!(hits[0].chunk_id, "c2");
        assert_eq!(hits[0].matched_by, ["vector", "keyword"]);
        assert_eq!((hits[0].vector_rank, hits[0].keyword_rank), (Some(1), Some(2)));
        assert_eq!(hits[0].highlights_cp, vec![(8, 12)]);
        assert_eq!(hits[0].highlights, vec![(9, 13)]); // emoji shifts UTF-16 by one
        assert_eq!(hits[0].citation.citation_id, "[1]");
        assert_eq!(hits[1].citation.citation_id, "[2]");
        let c = &hits[1].citation;
        assert_eq!((c.start_char, c.end_char, c.chunk_index), (10, 40, 3));
        assert_eq!((c.page_start, c.page_end), (Some(2), Some(3)));
        assert_eq!(c.source_uri.as_deref(), Some("file:///g.md"));
        assert_eq!(hits[1].vector_score, None);
        assert_eq!(hits[1].matched_by, ["keyword"]);
    }
}
