//! Maximal marginal relevance selection.

use nexura_core::{DistanceMetric, NexuraError, Result};

/// Select `k` indices from `candidates` by maximal marginal relevance.
///
/// Each step picks the unselected candidate maximizing
/// `lambda * sim(query, c) - (1 - lambda) * max_{s in selected} sim(c, s)` with cosine similarity.
/// `lambda = 1` is pure relevance, `lambda = 0` is pure diversity. The first pick is always the
/// candidate most similar to the query. Ties break toward the lower index.
pub fn maximal_marginal_relevance(query: &[f32], candidates: &[Vec<f32>], lambda: f32, k: usize) -> Result<Vec<usize>> {
    if !(0.0..=1.0).contains(&lambda) {
        return Err(NexuraError::validation("lambda_mult must be within [0, 1]"));
    }
    let k = k.min(candidates.len());
    if k == 0 {
        return Ok(Vec::new());
    }
    let cos = |a: &[f32], b: &[f32]| DistanceMetric::Cosine.score(a, b);
    let query_sim: Vec<f32> = candidates.iter().map(|c| cos(query, c)).collect();
    let mut selected: Vec<usize> = Vec::with_capacity(k);
    // max similarity of each candidate to anything already selected
    let mut redundancy = vec![f32::NEG_INFINITY; candidates.len()];
    let mut taken = vec![false; candidates.len()];
    while selected.len() < k {
        let mut best: Option<(usize, f32)> = None;
        for i in 0..candidates.len() {
            if taken[i] {
                continue;
            }
            let score = if selected.is_empty() {
                query_sim[i]
            } else {
                lambda * query_sim[i] - (1.0 - lambda) * redundancy[i]
            };
            if best.is_none_or(|(_, b)| score > b) {
                best = Some((i, score));
            }
        }
        let (pick, _) = best.expect("a candidate remains");
        taken[pick] = true;
        selected.push(pick);
        for i in 0..candidates.len() {
            if !taken[i] {
                let s = cos(&candidates[i], &candidates[pick]);
                if s > redundancy[i] {
                    redundancy[i] = s;
                }
            }
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lambda_one_is_pure_relevance_lambda_zero_diversifies() {
        let q = [1.0, 0.0];
        let c = vec![vec![1.0, 0.0], vec![0.99, 0.01], vec![0.5, 0.5], vec![0.0, 1.0]];
        assert_eq!(maximal_marginal_relevance(&q, &c, 1.0, 3).unwrap(), vec![0, 1, 2]);
        // lambda 0.3: the near-duplicate (1) is penalised; the orthogonal one wins second
        let r = maximal_marginal_relevance(&q, &c, 0.3, 3).unwrap();
        assert_eq!(r[0], 0);
        assert_eq!(r[1], 3);
    }

    #[test]
    fn bounds() {
        assert!(maximal_marginal_relevance(&[1.0], &[vec![1.0]], 1.5, 1).is_err());
        assert!(maximal_marginal_relevance(&[1.0], &[], 0.5, 3).unwrap().is_empty());
        assert_eq!(maximal_marginal_relevance(&[1.0], &[vec![1.0]], 0.5, 9).unwrap(), vec![0]);
        assert!(maximal_marginal_relevance(&[1.0], &[vec![1.0]], 0.5, 0).unwrap().is_empty());
    }
}
