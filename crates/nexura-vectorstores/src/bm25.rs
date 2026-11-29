//! BM25 Okapi keyword retriever.

use std::collections::HashMap;

use async_trait::async_trait;
use nexura_core::{Document, ExecutionContext, NexuraError, Result};

use crate::retriever::Retriever;

/// Split text into lowercase alphanumeric tokens (Unicode aware). Apostrophes inside a word
/// are dropped (`don't` -> `dont`).
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            cur.extend(ch.to_lowercase());
        } else if (ch == '\'' || ch == '\u{2019}') && !cur.is_empty() {
            continue;
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// BM25 parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BM25Params {
    /// Term-frequency saturation (default 1.5).
    pub k1: f64,
    /// Length normalisation, 0..=1 (default 0.75).
    pub b: f64,
}

impl Default for BM25Params {
    fn default() -> Self {
        Self { k1: 1.5, b: 0.75 }
    }
}

/// In-memory BM25 Okapi index over documents.
///
/// Scoring: `sum_t idf(t) * tf * (k1 + 1) / (tf + k1 * (1 - b + b * len / avg_len))` with the
/// non-negative Lucene idf `ln(1 + (N - df + 0.5) / (df + 0.5))`. Only documents with a positive
/// score are returned; ties keep insertion order.
#[derive(Debug, Clone)]
pub struct BM25Retriever {
    docs: Vec<Document>,
    term_freqs: Vec<HashMap<String, u32>>,
    lens: Vec<usize>,
    doc_freq: HashMap<String, u32>,
    params: BM25Params,
    k: usize,
}

impl BM25Retriever {
    /// Build an index returning at most `k` documents per query.
    pub fn from_documents(docs: Vec<Document>, k: usize, params: BM25Params) -> Result<Self> {
        if params.k1 < 0.0 || !(0.0..=1.0).contains(&params.b) {
            return Err(NexuraError::validation("BM25 requires k1 >= 0 and 0 <= b <= 1"));
        }
        let mut r = Self { docs: Vec::new(), term_freqs: Vec::new(), lens: Vec::new(), doc_freq: HashMap::new(), params, k };
        r.add_documents(docs);
        Ok(r)
    }

    /// Build from raw texts.
    pub fn from_texts(texts: Vec<String>, k: usize, params: BM25Params) -> Result<Self> {
        Self::from_documents(texts.into_iter().map(Document::new).collect(), k, params)
    }

    /// Add documents to the index.
    pub fn add_documents(&mut self, docs: Vec<Document>) {
        for d in docs {
            let toks = tokenize(&d.page_content);
            let mut tf: HashMap<String, u32> = HashMap::new();
            for t in &toks {
                *tf.entry(t.clone()).or_insert(0) += 1;
            }
            for t in tf.keys() {
                *self.doc_freq.entry(t.clone()).or_insert(0) += 1;
            }
            self.lens.push(toks.len());
            self.term_freqs.push(tf);
            self.docs.push(d);
        }
    }

    /// Number of indexed documents.
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    /// Whether the index is empty.
    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// Scored results (best first), at most `k`.
    pub fn search_with_score(&self, query: &str) -> Vec<(Document, f64)> {
        if self.docs.is_empty() {
            return Vec::new();
        }
        let n = self.docs.len() as f64;
        let avg = (self.lens.iter().sum::<usize>() as f64 / n).max(f64::MIN_POSITIVE);
        let mut q_terms = tokenize(query);
        q_terms.sort();
        q_terms.dedup();
        let mut scored: Vec<(usize, f64)> = Vec::new();
        for (i, tf) in self.term_freqs.iter().enumerate() {
            let mut score = 0.0;
            for t in &q_terms {
                let Some(&f) = tf.get(t) else { continue };
                let df = f64::from(self.doc_freq[t]);
                let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                let f = f64::from(f);
                let norm = 1.0 - self.params.b + self.params.b * self.lens[i] as f64 / avg;
                score += idf * f * (self.params.k1 + 1.0) / (f + self.params.k1 * norm);
            }
            if score > 0.0 {
                scored.push((i, score));
            }
        }
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(&b.0)));
        scored.into_iter().take(self.k).map(|(i, s)| (self.docs[i].clone(), s)).collect()
    }
}

#[async_trait]
impl Retriever for BM25Retriever {
    async fn retrieve(&self, query: &str, ctx: &ExecutionContext) -> Result<Vec<Document>> {
        ctx.check_cancelled()?;
        Ok(self.search_with_score(query).into_iter().map(|(d, _)| d).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer() {
        assert_eq!(tokenize("Don't stop-me, ÉCOLE 42!"), vec!["dont", "stop", "me", "école", "42"]);
        assert!(tokenize("  ... ").is_empty());
    }

    #[test]
    fn exact_score_single_term() {
        // N=2, df("rust")=1: idf = ln(1 + 1.5/1.5) = ln 2. doc0 len 1 = avg 1.5? lens 1 and 2 => avg 1.5
        let r = BM25Retriever::from_texts(vec!["rust".into(), "python code".into()], 5, BM25Params::default()).unwrap();
        let res = r.search_with_score("rust");
        assert_eq!(res.len(), 1);
        let norm = 1.0 - 0.75 + 0.75 * (1.0 / 1.5);
        let expected = 2f64.ln() * 1.0 * 2.5 / (1.0 + 1.5 * norm);
        assert!((res[0].1 - expected).abs() < 1e-12, "{} vs {expected}", res[0].1);
    }

    #[test]
    fn ranking_tf_and_length_and_k() {
        let r = BM25Retriever::from_texts(
            vec![
                "apple banana".into(),
                "apple apple apple banana".into(),
                "cherry".into(),
                "apple one two three four five six seven eight".into(),
            ],
            2,
            BM25Params::default(),
        )
        .unwrap();
        let res = r.search_with_score("apple");
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].0.page_content, "apple apple apple banana");
        assert_eq!(res[1].0.page_content, "apple banana"); // shorter beats longer at equal tf
        assert!(r.search_with_score("zzz").is_empty());
        assert!(r.search_with_score("").is_empty());
    }

    #[test]
    fn b_zero_ignores_length_and_validation() {
        let r = BM25Retriever::from_texts(vec!["a x".into(), "a x y z w".into()], 5, BM25Params { k1: 1.2, b: 0.0 }).unwrap();
        let s = r.search_with_score("a");
        assert!((s[0].1 - s[1].1).abs() < 1e-12);
        assert!(BM25Retriever::from_texts(vec![], 1, BM25Params { k1: 1.0, b: 2.0 }).is_err());
        assert!(BM25Retriever::from_texts(vec![], 1, BM25Params::default()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn retriever_trait() {
        let r = BM25Retriever::from_documents(vec![Document::new("hello world").with_id("h")], 3, BM25Params::default()).unwrap();
        let d = r.retrieve("WORLD", &ExecutionContext::new()).await.unwrap();
        assert_eq!(d[0].id.as_deref(), Some("h"));
        assert_eq!(r.len(), 1);
    }
}
