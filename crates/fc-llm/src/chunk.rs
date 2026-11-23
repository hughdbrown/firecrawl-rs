//! Token estimation and chunking under `llm.max_context_tokens`.
//!
//! Chunks are contiguous slices of the input: concatenating them reproduces the text exactly,
//! and every chunk's estimated size is at most the requested budget. Splits prefer, in order:
//! blank lines (Markdown blocks), line ends, whitespace, and finally character boundaries. A
//! chunk that is already half full ends before a Markdown heading, so sections tend to stay
//! together.

/// A contiguous piece of the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk<'a> {
    /// Position in the chunk sequence, from 0.
    pub index: usize,
    /// Byte offset of the chunk's start in the input.
    pub start: usize,
    /// Byte offset one past the chunk's end.
    pub end: usize,
    /// The chunk's text.
    pub text: &'a str,
    /// Estimated tokens (see [`estimate_tokens`]).
    pub tokens: usize,
}

/// Token cost in quarter-tokens: ASCII is about four characters per token; other scripts are
/// counted at one token per character, which over-estimates and therefore errs toward smaller
/// chunks.
fn quarter_cost(c: char) -> usize {
    if c.is_ascii() { 1 } else { 4 }
}

/// Estimate how many tokens `text` occupies. No tokenizer is assumed (any OpenAI-compatible
/// model may be configured), so this is a deliberate over-estimate for non-ASCII text.
#[must_use]
pub fn estimate_tokens(text: &str) -> usize {
    quarters(text).div_ceil(4)
}

fn quarters(text: &str) -> usize {
    text.chars().map(quarter_cost).sum()
}

/// Split `text[start..end]` after every match of `is_boundary`, appending the byte ranges.
fn split_after(
    text: &str,
    start: usize,
    end: usize,
    is_boundary: impl Fn(&str, usize, char) -> bool,
    out: &mut Vec<(usize, usize)>,
) {
    let mut piece_start = start;
    for (offset, c) in text[start..end].char_indices() {
        let at = start + offset;
        let next = at + c.len_utf8();
        if next < end && is_boundary(text, at, c) {
            out.push((piece_start, next));
            piece_start = next;
        }
    }
    if piece_start < end {
        out.push((piece_start, end));
    }
}

/// Split `text[start..end]` into ranges of at most `max_tokens` on character boundaries.
fn hard_split(
    text: &str,
    start: usize,
    end: usize,
    max_tokens: usize,
    out: &mut Vec<(usize, usize)>,
) {
    let limit = max_tokens.saturating_mul(4).max(4);
    let mut piece_start = start;
    let mut cost = 0usize;
    for (offset, c) in text[start..end].char_indices() {
        let at = start + offset;
        let c_cost = quarter_cost(c);
        if cost + c_cost > limit && at > piece_start {
            out.push((piece_start, at));
            piece_start = at;
            cost = 0;
        }
        cost += c_cost;
    }
    if piece_start < end {
        out.push((piece_start, end));
    }
}

/// Break the text into pieces no larger than `max_tokens`, at the coarsest boundary that fits.
fn pieces(text: &str, max_tokens: usize) -> Vec<(usize, usize)> {
    // A blank line ends a block: split after a newline that is followed by a non-newline and
    // preceded by another newline.
    let block_end = |text: &str, at: usize, c: char| {
        c == '\n' && text[..at].ends_with('\n') && !text[at + 1..].starts_with('\n')
    };
    let line_end = |_: &str, _: usize, c: char| c == '\n';
    let space = |text: &str, at: usize, c: char| {
        c.is_whitespace() && !text[at + c.len_utf8()..].starts_with(char::is_whitespace)
    };

    let fits = |range: &(usize, usize)| estimate_tokens(&text[range.0..range.1]) <= max_tokens;
    let mut blocks = Vec::new();
    split_after(text, 0, text.len(), block_end, &mut blocks);
    let mut out = Vec::new();
    for block in blocks {
        if fits(&block) {
            out.push(block);
            continue;
        }
        let mut lines = Vec::new();
        split_after(text, block.0, block.1, line_end, &mut lines);
        for line in lines {
            if fits(&line) {
                out.push(line);
                continue;
            }
            let mut words = Vec::new();
            split_after(text, line.0, line.1, space, &mut words);
            for word in words {
                if fits(&word) {
                    out.push(word);
                } else {
                    hard_split(text, word.0, word.1, max_tokens, &mut out);
                }
            }
        }
    }
    out
}

/// Split `text` into chunks of at most `max_tokens` estimated tokens each (`max_tokens` below 1
/// is treated as 1). Empty or whitespace-only text yields no chunks.
#[must_use]
pub fn chunk_text(text: &str, max_tokens: usize) -> Vec<Chunk<'_>> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let max_tokens = max_tokens.max(1);
    let mut chunks: Vec<Chunk<'_>> = Vec::new();
    // The open chunk: start, end, and its size in quarter-tokens. Sizes are summed in
    // quarter-tokens so a chunk's estimate is exact, not a sum of per-piece round-ups.
    let mut current: Option<(usize, usize, usize)> = None;
    fn close<'a>(text: &'a str, range: (usize, usize, usize), chunks: &mut Vec<Chunk<'a>>) {
        chunks.push(Chunk {
            index: chunks.len(),
            start: range.0,
            end: range.1,
            text: &text[range.0..range.1],
            tokens: range.2.div_ceil(4),
        });
    }
    for (start, end) in pieces(text, max_tokens) {
        let piece = &text[start..end];
        let quarters = quarters(piece);
        current = Some(match current {
            None => (start, end, quarters),
            Some(open) => {
                let joined = open.2 + quarters;
                let at_heading = piece.starts_with('#') && open.2.div_ceil(4) >= max_tokens / 2;
                if joined.div_ceil(4) > max_tokens || at_heading {
                    close(text, open, &mut chunks);
                    (start, end, quarters)
                } else {
                    (open.0, end, joined)
                }
            }
        });
    }
    if let Some(open) = current {
        close(text, open, &mut chunks);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_covers(text: &str, chunks: &[Chunk<'_>], max: usize) {
        let joined: String = chunks.iter().map(|c| c.text).collect();
        assert_eq!(joined, text, "chunks must reproduce the input");
        let mut expected_start = 0;
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.index, i);
            assert_eq!(chunk.start, expected_start);
            assert_eq!(chunk.text, &text[chunk.start..chunk.end]);
            assert_eq!(chunk.tokens, estimate_tokens(chunk.text));
            assert!(
                chunk.tokens <= max,
                "chunk {i} has {} > {max}",
                chunk.tokens
            );
            expected_start = chunk.end;
        }
        assert_eq!(expected_start, text.len());
    }

    #[test]
    fn estimates_ascii_and_non_ascii() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("日本語"), 3);
    }

    #[test]
    fn short_text_is_one_chunk_and_blank_text_is_none() {
        let chunks = chunk_text("# Title\n\nBody.", 100);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "# Title\n\nBody.");
        assert!(chunk_text("", 100).is_empty());
        assert!(chunk_text(" \n\t\n", 100).is_empty());
    }

    #[test]
    fn splits_on_blank_lines_before_anything_else() {
        let text = "alpha alpha alpha alpha\n\nbeta beta beta beta\n\ngamma gamma gamma gamma";
        let chunks = chunk_text(text, 8);
        assert_covers(text, &chunks, 8);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].text, "alpha alpha alpha alpha\n\n");
        assert_eq!(chunks[1].text, "beta beta beta beta\n\n");
    }

    #[test]
    fn a_heading_starts_a_new_chunk_once_the_current_one_is_half_full() {
        let text = "intro line one\n\nintro line two\n\n# Section\n\nbody";
        let chunks = chunk_text(text, 12);
        assert_covers(text, &chunks, 12);
        assert!(chunks.iter().any(|c| c.text.starts_with("# Section")));
    }

    #[test]
    fn falls_back_to_lines_words_and_characters() {
        let line_text = "one two three\nfour five six\nseven eight nine\n";
        assert_covers(line_text, &chunk_text(line_text, 5), 5);

        let long_line = "word ".repeat(200);
        let chunks = chunk_text(&long_line, 10);
        assert_covers(&long_line, &chunks, 10);
        assert!(chunks.iter().all(|c| !c.text.starts_with(' ')));

        let unbroken = "x".repeat(1000);
        let chunks = chunk_text(&unbroken, 7);
        assert_covers(&unbroken, &chunks, 7);
        assert_eq!(chunks.len(), 1000usize.div_ceil(28));
    }

    #[test]
    fn multibyte_text_never_splits_inside_a_character() {
        let text = "日本語のテキスト。".repeat(40);
        let chunks = chunk_text(&text, 5);
        assert_covers(&text, &chunks, 5);
        let mixed = "naïve café — “quoted” 😀\n\n".repeat(30);
        assert_covers(&mixed, &chunk_text(&mixed, 3), 3);
        // A budget below one token still makes progress.
        assert_covers("日本", &chunk_text("日本", 0), 1);
    }
}
