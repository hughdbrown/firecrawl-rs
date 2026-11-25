//! Text ranking: tokens, Markdown chunks, BM25 and reciprocal-rank fusion.

use std::collections::{HashMap, HashSet};

/// Longest passage served whole.
pub const MAX_CHUNK_BYTES: usize = 1500;

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from", "how",
    "i", "in", "is", "it", "of", "on", "or", "that", "the", "this", "to", "was", "what", "when",
    "which", "why", "with",
];

/// Lowercase word stems. Stemming only folds a plural `s`.
pub(crate) fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .filter(|w| !STOPWORDS.contains(&w.as_str()))
        .map(|w| {
            if w.len() > 3 && w.ends_with('s') && !w.ends_with("ss") {
                w[..w.len() - 1].to_string()
            } else {
                w
            }
        })
        .collect()
}

/// BM25 score of every document for `query`, in document order.
#[must_use]
pub fn bm25(query: &str, docs: &[&str]) -> Vec<f64> {
    const K1: f64 = 1.2;
    const B: f64 = 0.75;
    let terms: HashSet<String> = tokens(query).into_iter().collect();
    let docs: Vec<Vec<String>> = docs.iter().map(|d| tokens(d)).collect();
    let n = docs.len() as f64;
    let avg = (docs.iter().map(Vec::len).sum::<usize>() as f64 / n.max(1.0)).max(1.0);
    let mut df: HashMap<&str, f64> = HashMap::new();
    let counts: Vec<HashMap<&str, f64>> = docs
        .iter()
        .map(|d| {
            let mut tf: HashMap<&str, f64> = HashMap::new();
            for t in d {
                if terms.contains(t) {
                    *tf.entry(t).or_default() += 1.0;
                }
            }
            for t in tf.keys() {
                *df.entry(t).or_default() += 1.0;
            }
            tf
        })
        .collect();
    docs.iter()
        .zip(&counts)
        .map(|(d, tf)| {
            // Sorted so that equal inputs give bit-identical sums.
            let mut parts: Vec<f64> = tf
                .iter()
                .map(|(t, f)| {
                    let df = df.get(t).copied().unwrap_or(0.0);
                    let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                    idf * f * (K1 + 1.0) / (f + K1 * (1.0 - B + B * d.len() as f64 / avg))
                })
                .collect();
            parts.sort_by(f64::total_cmp);
            parts.iter().sum()
        })
        .collect()
}

/// Reciprocal-rank fusion weight of a 0-based rank.
pub(crate) fn rrf(rank: usize) -> f64 {
    1.0 / (60.0 + rank as f64 + 1.0)
}

/// Indices of `scores`, best first; ties keep their order.
pub(crate) fn order(scores: &[f64]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..scores.len()).collect();
    idx.sort_by(|a, b| scores[*b].total_cmp(&scores[*a]));
    idx
}

/// A contiguous slice of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub text: String,
    /// Anchor of the nearest heading above, GitHub style.
    pub anchor: Option<String>,
}

/// Split Markdown at blank lines into contiguous chunks of up to [`MAX_CHUNK_BYTES`], keeping
/// code fences whole. A single longer block stays one chunk.
#[must_use]
pub fn chunk_markdown(text: &str) -> Vec<Chunk> {
    let mut blocks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut fenced = false;
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fenced = !fenced;
        }
        if t.is_empty() && !fenced {
            if !current.trim().is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
            current.clear();
        } else {
            current.push_str(line);
            current.push('\n');
        }
    }
    if !current.trim().is_empty() {
        blocks.push(current);
    }
    let mut out: Vec<Chunk> = Vec::new();
    let mut anchor: Option<String> = None;
    let mut open = false;
    for block in blocks {
        let block = block.trim_end();
        let heading = block.starts_with('#').then(|| slug(block)).flatten();
        if heading.is_some() {
            anchor = heading.clone();
        }
        let fits = out
            .last()
            .is_some_and(|c| c.text.len() + block.len() + 2 <= MAX_CHUNK_BYTES);
        if open
            && fits
            && heading.is_none()
            && let Some(last) = out.last_mut()
        {
            last.text.push_str("\n\n");
            last.text.push_str(block);
        } else {
            out.push(Chunk {
                text: block.to_string(),
                anchor: anchor.clone(),
            });
        }
        open = true;
    }
    out
}

fn slug(block: &str) -> Option<String> {
    let line = block.lines().next()?.trim_start_matches('#').trim();
    let s: String = line
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c),
            ' ' => Some('-'),
            _ => None,
        })
        .collect();
    (!s.is_empty()).then_some(s)
}

/// The longest prefix of `s` of at most `max` bytes that ends on a character boundary.
pub(crate) fn prefix(s: &str, max: usize) -> &str {
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bm25_prefers_documents_with_the_rare_terms() {
        let docs = [
            "retries on 429 responses",
            "a page about retries",
            "nothing here",
        ];
        let s = bm25("429 retries", &docs);
        assert!(s[0] > s[1] && s[1] > s[2], "{s:?}");
        assert!(s[2].abs() < f64::EPSILON);
        assert_eq!(order(&s), vec![0, 1, 2]);
    }

    #[test]
    fn plurals_and_case_match() {
        assert!(bm25("Retry", &["RETRY"])[0] > 0.0);
        assert!(bm25("timeouts", &["a timeout"])[0] > 0.0);
    }

    #[test]
    fn chunks_keep_code_whole_and_remember_their_heading() {
        let code = format!("```\n{}\n\n{}\n```", "x".repeat(900), "y".repeat(900));
        let c = chunk_markdown(&format!(
            "# Top\n\nintro\n\n## Set Up It!\n\n{code}\n\ntail"
        ));
        assert_eq!(c[0].text, "# Top\n\nintro");
        assert_eq!(c[1].anchor.as_deref(), Some("set-up-it"));
        let whole = c.iter().find(|c| c.text.contains("xxx")).unwrap();
        assert!(whole.text.contains("yyy"), "a fence must not be split");
    }

    proptest::proptest! {
        #[test]
        fn ranking_never_panics(q in ".{0,60}", d in proptest::collection::vec(".{0,200}", 0..6)) {
            let docs: Vec<&str> = d.iter().map(String::as_str).collect();
            let s = bm25(&q, &docs);
            proptest::prop_assert!(s.iter().all(|x| x.is_finite() && *x >= 0.0));
            for t in &d {
                let _ = chunk_markdown(t);
                let _ = prefix(t, 7);
            }
        }
    }
}
