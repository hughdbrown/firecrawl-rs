//! The `highlights` format: query-relevant passages ranked with BM25.

use std::collections::{HashMap, HashSet};

/// BM25 term-frequency saturation.
const K1: f64 = 1.2;
/// BM25 length normalization.
const B: f64 = 0.75;
/// Chunks longer than this (in chars) are split.
const MAX_CHUNK_CHARS: usize = 1200;

/// The passages of `markdown` most relevant to `query`.
///
/// The Markdown is chunked by blank-line-separated blocks (fenced code blocks stay whole; a
/// heading is joined to the block after it; blocks over 1200 chars are split at whitespace).
/// Chunks are scored with BM25 (k1 = 1.2, b = 0.75, `ln(1 + (N - df + 0.5) / (df + 0.5))` idf)
/// over lowercase alphanumeric tokens. The best chunks are taken greedily while their total
/// length (joined by `"\n\n"`) stays within `max_chars` (counted in chars), and returned in
/// document order. The single best chunk is always returned, truncated at a char boundary if
/// it alone exceeds `max_chars`. Returns an empty string when no query token occurs.
#[must_use]
pub fn highlights(markdown: &str, query: &str, max_chars: usize) -> String {
    let query_terms: HashSet<String> = tokenize(query).collect();
    if query_terms.is_empty() {
        return String::new();
    }
    let chunks = chunk(markdown);
    if chunks.is_empty() {
        return String::new();
    }
    let docs: Vec<HashMap<String, usize>> = chunks
        .iter()
        .map(|c| {
            let mut tf = HashMap::new();
            for token in tokenize(c) {
                *tf.entry(token).or_insert(0) += 1;
            }
            tf
        })
        .collect();
    let lengths: Vec<usize> = docs.iter().map(|d| d.values().sum()).collect();
    #[expect(
        clippy::cast_precision_loss,
        reason = "BM25 is computed in floating point"
    )]
    let n = docs.len() as f64;
    #[expect(
        clippy::cast_precision_loss,
        reason = "BM25 is computed in floating point"
    )]
    let avgdl = (lengths.iter().sum::<usize>() as f64 / n).max(1.0);

    let df: HashMap<&str, usize> = query_terms
        .iter()
        .map(|t| {
            (
                t.as_str(),
                docs.iter().filter(|d| d.contains_key(t)).count(),
            )
        })
        .collect();

    let mut scored: Vec<(usize, f64)> = docs
        .iter()
        .zip(&lengths)
        .enumerate()
        .map(|(i, (tf, &len))| {
            let score: f64 = query_terms
                .iter()
                .map(|term| {
                    let f = tf.get(term).copied().unwrap_or(0);
                    if f == 0 {
                        return 0.0;
                    }
                    let df = df.get(term.as_str()).copied().unwrap_or(0);
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "BM25 is computed in floating point"
                    )]
                    let (f, df, len) = (f as f64, df as f64, len as f64);
                    let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                    idf * f * (K1 + 1.0) / (f + K1 * (1.0 - B + B * len / avgdl))
                })
                .sum();
            (i, score)
        })
        .filter(|(_, score)| *score > 0.0)
        .collect();
    if scored.is_empty() {
        return String::new();
    }
    // Best first; ties keep document order.
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));

    let mut chosen: Vec<usize> = Vec::new();
    let mut used = 0usize;
    for (i, _) in &scored {
        let len = chunks[*i].chars().count();
        let cost = if chosen.is_empty() { len } else { len + 2 };
        if used + cost <= max_chars {
            chosen.push(*i);
            used += cost;
        } else if chosen.is_empty() {
            // The best chunk alone is too long: truncate it.
            return chunks[*i].chars().take(max_chars).collect();
        }
    }
    chosen.sort_unstable();
    chosen
        .iter()
        .map(|i| chunks[*i].as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn tokenize(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
}

/// Split Markdown into chunks (see [`highlights`]).
fn chunk(markdown: &str) -> Vec<String> {
    // 1. Blocks separated by blank lines, keeping fenced code together.
    let mut blocks: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut in_fence = false;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        let is_fence = trimmed.starts_with("```") || trimmed.starts_with("~~~");
        if is_fence {
            in_fence = !in_fence;
        }
        if !in_fence && !is_fence && line.trim().is_empty() {
            if !current.is_empty() {
                blocks.push(current.join("\n"));
                current.clear();
            }
            continue;
        }
        // A heading starts a block of its own.
        if !in_fence && !is_fence && trimmed.starts_with('#') && !current.is_empty() {
            blocks.push(current.join("\n"));
            current.clear();
        }
        current.push(line);
        // A heading line ends its block (it is re-joined with the next block below).
        if !in_fence && !is_fence && trimmed.starts_with('#') {
            blocks.push(current.join("\n"));
            current.clear();
        }
    }
    if !current.is_empty() {
        blocks.push(current.join("\n"));
    }

    // 2. Join each heading to the block that follows it.
    let mut joined: Vec<String> = Vec::new();
    let mut heading: Option<String> = None;
    for block in blocks {
        if block.trim_start().starts_with('#') && !block.contains('\n') {
            if let Some(h) = heading.take() {
                joined.push(h);
            }
            heading = Some(block);
            continue;
        }
        match heading.take() {
            Some(h) => joined.push(format!("{h}\n\n{block}")),
            None => joined.push(block),
        }
    }
    if let Some(h) = heading {
        joined.push(h);
    }

    // 3. Cap chunk length.
    let mut chunks = Vec::new();
    for block in joined {
        if block.chars().count() <= MAX_CHUNK_CHARS {
            chunks.push(block);
            continue;
        }
        let mut piece = String::new();
        let mut piece_len = 0usize;
        for word in block.split_inclusive(char::is_whitespace) {
            let word_len = word.chars().count();
            if piece_len + word_len > MAX_CHUNK_CHARS && !piece.trim().is_empty() {
                chunks.push(piece.trim_end().to_owned());
                piece.clear();
                piece_len = 0;
            }
            piece.push_str(word);
            piece_len += word_len;
        }
        if !piece.trim().is_empty() {
            chunks.push(piece.trim_end().to_owned());
        }
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "# Gardening\n\nTomatoes need full sun and regular watering.\n\n\
        ## Pests\n\nAphids attack tomatoes; ladybirds eat aphids.\n\n\
        Compost improves soil structure over several seasons.\n\n\
        ## Watering\n\nWater deeply but rarely; watering daily encourages shallow roots.";

    #[test]
    fn ranks_relevant_chunks_in_document_order() {
        let out = highlights(DOC, "aphids", 1000);
        assert_eq!(
            out,
            "## Pests\n\nAphids attack tomatoes; ladybirds eat aphids."
        );

        let out = highlights(DOC, "watering tomatoes", 1000);
        let first = out.find("Tomatoes need").unwrap();
        let second = out.find("Water deeply").unwrap();
        assert!(first < second, "{out}");
        assert!(!out.contains("Compost"));
    }

    #[test]
    fn respects_max_chars() {
        let out = highlights(DOC, "watering tomatoes aphids", 60);
        assert!(out.chars().count() <= 60, "{out}");
        assert!(!out.is_empty());

        let truncated = highlights(DOC, "compost", 10);
        assert_eq!(truncated, "Compost im");
        assert_eq!(highlights(DOC, "compost", 0), "");
    }

    #[test]
    fn no_overlap_is_empty() {
        assert_eq!(highlights(DOC, "zebra", 100), "");
        assert_eq!(highlights(DOC, "  ...  ", 100), "");
        assert_eq!(highlights("", "aphids", 100), "");
    }

    #[test]
    fn long_blocks_are_split() {
        let long = "word ".repeat(600) + "needle";
        let out = highlights(&long, "needle", 5000);
        assert!(out.ends_with("needle"));
        assert!(out.chars().count() <= MAX_CHUNK_CHARS);
    }
}
