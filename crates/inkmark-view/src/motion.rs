//! Caret movement over a [`Document`]: graphemes, words and lines. Offsets are
//! bytes; every result lands on a grapheme boundary.

use std::ops::Range;

use inkmark_buffer::Document;
use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete, UnicodeSegmentation};

fn line_start(doc: &Document, offset: usize) -> usize {
    doc.line_to_byte(doc.byte_to_line(offset))
}

fn line_end(doc: &Document, offset: usize) -> usize {
    doc.line_range(doc.byte_to_line(offset)).end
}

/// Bytes either side of the caret one step reads. A grapheme or a word is
/// far shorter (a longer word is crossed in steps this long), and a step in
/// a very long line reads this much, not the rest of the line.
const REACH: usize = 4096;

/// Maximum bytes `word_at` extends a truncated window edge to avoid splitting
/// a grapheme cluster.
const GRAPHEME_SNAP_LIMIT: usize = 256;

/// The char boundary at or before `offset`.
fn floor_boundary(doc: &Document, offset: usize) -> usize {
    let rope = doc.rope();
    rope.char_to_byte(rope.byte_to_char(offset))
}

fn is_grapheme_boundary(doc: &Document, pos: usize) -> bool {
    let rope = doc.rope();
    let mut cursor = GraphemeCursor::new(pos, rope.len_bytes(), true);
    let (mut chunk, mut chunk_start, _, _) = rope.chunk_at_byte(pos);
    loop {
        match cursor.is_boundary(chunk, chunk_start) {
            Ok(is_bound) => return is_bound,
            Err(GraphemeIncomplete::PreContext(n)) => {
                let (pre_chunk, pre_start, _, _) = rope.chunk_at_byte(n - 1);
                cursor.provide_context(pre_chunk, pre_start);
            }
            Err(GraphemeIncomplete::PrevChunk) => {
                let (prev_chunk, prev_start, _, _) = rope.chunk_at_byte(chunk_start - 1);
                chunk = prev_chunk;
                chunk_start = prev_start;
            }
            Err(GraphemeIncomplete::NextChunk) => {
                let (next_chunk, next_start, _, _) = rope.chunk_at_byte(chunk_start + chunk.len());
                chunk = next_chunk;
                chunk_start = next_start;
            }
            Err(GraphemeIncomplete::InvalidOffset) => return false,
        }
    }
}

fn snap_grapheme_back(doc: &Document, pos: usize, line_start: usize) -> usize {
    if pos <= line_start || is_grapheme_boundary(doc, pos) {
        return pos;
    }
    let rope = doc.rope();
    let min_pos = line_start.max(pos.saturating_sub(GRAPHEME_SNAP_LIMIT));
    let mut cursor = GraphemeCursor::new(pos, rope.len_bytes(), true);
    let (mut chunk, mut chunk_start, _, _) = rope.chunk_at_byte(pos);
    loop {
        match cursor.prev_boundary(chunk, chunk_start) {
            Ok(Some(prev)) => return if prev >= min_pos { prev } else { pos },
            Ok(None) => return pos,
            Err(GraphemeIncomplete::PreContext(n)) => {
                let (pre_chunk, pre_start, _, _) = rope.chunk_at_byte(n - 1);
                cursor.provide_context(pre_chunk, pre_start);
            }
            Err(GraphemeIncomplete::PrevChunk) => {
                if chunk_start <= min_pos {
                    return pos;
                }
                let (prev_chunk, prev_start, _, _) = rope.chunk_at_byte(chunk_start - 1);
                chunk = prev_chunk;
                chunk_start = prev_start;
            }
            Err(GraphemeIncomplete::NextChunk | GraphemeIncomplete::InvalidOffset) => return pos,
        }
    }
}

fn snap_grapheme_ahead(doc: &Document, pos: usize, line_end: usize) -> usize {
    if pos >= line_end || is_grapheme_boundary(doc, pos) {
        return pos;
    }
    let rope = doc.rope();
    let max_pos = line_end.min(pos.saturating_add(GRAPHEME_SNAP_LIMIT));
    let mut cursor = GraphemeCursor::new(pos, rope.len_bytes(), true);
    let (mut chunk, mut chunk_start, _, _) = rope.chunk_at_byte(pos);
    loop {
        match cursor.next_boundary(chunk, chunk_start) {
            Ok(Some(next)) => return if next <= max_pos { next } else { pos },
            Ok(None) => return pos,
            Err(GraphemeIncomplete::PreContext(n)) => {
                let (pre_chunk, pre_start, _, _) = rope.chunk_at_byte(n - 1);
                cursor.provide_context(pre_chunk, pre_start);
            }
            Err(GraphemeIncomplete::NextChunk) => {
                let next_byte = chunk_start + chunk.len();
                if next_byte >= max_pos {
                    return pos;
                }
                let (next_chunk, next_start, _, _) = rope.chunk_at_byte(next_byte);
                chunk = next_chunk;
                chunk_start = next_start;
            }
            Err(GraphemeIncomplete::PrevChunk | GraphemeIncomplete::InvalidOffset) => return pos,
        }
    }
}

/// Where a step back from `offset` starts reading: its line's start, or
/// `REACH` bytes back.
fn reach_back(doc: &Document, offset: usize) -> usize {
    let start = line_start(doc, offset);
    if offset - start <= REACH {
        start
    } else {
        floor_boundary(doc, offset - REACH)
    }
}

/// Where a step forward from `offset` stops reading: its line's end, or
/// `REACH` bytes on.
fn reach_ahead(doc: &Document, offset: usize) -> usize {
    let end = line_end(doc, offset);
    if end - offset <= REACH {
        end
    } else {
        floor_boundary(doc, offset + REACH)
    }
}

pub fn prev_grapheme(doc: &Document, offset: usize) -> usize {
    let start = line_start(doc, offset);
    if offset == start {
        return offset.saturating_sub(1);
    }
    let from = reach_back(doc, offset);
    let text = doc.slice(from..offset);
    from + text
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(i, _)| i)
}

pub fn next_grapheme(doc: &Document, offset: usize) -> usize {
    let end = line_end(doc, offset);
    if offset == end {
        return (offset + 1).min(doc.len());
    }
    let text = doc.slice(offset..reach_ahead(doc, offset));
    offset + text.graphemes(true).next().map_or(0, str::len)
}

/// Start of the word before `offset`, skipping whitespace. Punctuation runs
/// count as words. At a line start, steps over the newline.
pub fn prev_word(doc: &Document, offset: usize) -> usize {
    let start = line_start(doc, offset);
    if offset == start {
        return prev_grapheme(doc, offset);
    }
    let from = reach_back(doc, offset);
    let text = doc.slice(from..offset);
    from + text
        .split_word_bound_indices()
        .rev()
        .find(|(_, w)| !w.trim().is_empty())
        .map_or(0, |(i, _)| i)
}

/// End of the word after `offset`, skipping whitespace. At a line end, steps
/// over the newline.
pub fn next_word(doc: &Document, offset: usize) -> usize {
    let end = line_end(doc, offset);
    if offset == end {
        return next_grapheme(doc, offset);
    }
    let text = doc.slice(offset..reach_ahead(doc, offset));
    offset
        + text
            .split_word_bound_indices()
            .find(|(_, w)| !w.trim().is_empty())
            .map_or(text.len(), |(i, w)| i + w.len())
}

/// The word (or whitespace / punctuation run) under `offset`, for double-click.
/// Reads `±REACH` bytes around `offset` on its line, snapping truncated edges
/// to grapheme boundaries within `GRAPHEME_SNAP_LIMIT` bytes. Words extending
/// beyond `REACH` from `offset` are clipped to that window.
pub fn word_at(doc: &Document, offset: usize) -> Range<usize> {
    let start = line_start(doc, offset);
    let end = line_end(doc, offset);
    let from = snap_grapheme_back(doc, reach_back(doc, offset), start);
    let to = snap_grapheme_ahead(doc, reach_ahead(doc, offset), end);
    let text = doc.slice(from..to);
    let local = offset - from;
    let mut prev = None;
    for (i, w) in text.split_word_bound_indices() {
        if local < i + w.len() {
            return from + i..from + i + w.len();
        }
        prev = Some(from + i..from + i + w.len());
    }
    // At the line end: the last word, if any.
    prev.unwrap_or(offset..offset)
}

/// The whole line containing `offset`, including its newline, for triple-click.
pub fn line_at(doc: &Document, offset: usize) -> Range<usize> {
    let range = doc.line_range(doc.byte_to_line(offset));
    range.start..(range.end + 1).min(doc.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphemes_step_over_clusters_and_newlines() {
        // "e\u{301}" is one grapheme of 3 bytes; 🇯🇵 is one of 8.
        let doc = Document::from_text("ae\u{301}🇯🇵\nb");
        assert_eq!(next_grapheme(&doc, 0), 1);
        assert_eq!(next_grapheme(&doc, 1), 4);
        assert_eq!(next_grapheme(&doc, 4), 12);
        assert_eq!(next_grapheme(&doc, 12), 13);
        assert_eq!(prev_grapheme(&doc, 13), 12);
        assert_eq!(prev_grapheme(&doc, 12), 4);
        assert_eq!(prev_grapheme(&doc, 4), 1);
        assert_eq!(prev_grapheme(&doc, 0), 0);
        assert_eq!(next_grapheme(&doc, doc.len()), doc.len());
    }

    #[test]
    fn words_skip_whitespace_and_cross_lines() {
        let doc = Document::from_text("hello, big  world\nnext");
        assert_eq!(next_word(&doc, 0), 5);
        assert_eq!(next_word(&doc, 5), 6);
        assert_eq!(next_word(&doc, 6), 10);
        assert_eq!(next_word(&doc, 10), 17);
        assert_eq!(next_word(&doc, 17), 18);
        assert_eq!(prev_word(&doc, 17), 12);
        assert_eq!(prev_word(&doc, 12), 7);
        assert_eq!(prev_word(&doc, 7), 5);
        assert_eq!(prev_word(&doc, 18), 17);
    }

    #[test]
    fn word_and_line_selection() {
        let doc = Document::from_text("one two\nthree");
        assert_eq!(word_at(&doc, 5), 4..7);
        assert_eq!(word_at(&doc, 3), 3..4);
        assert_eq!(word_at(&doc, 7), 4..7);
        assert_eq!(line_at(&doc, 2), 0..8);
        assert_eq!(line_at(&doc, 10), 8..13);
        let empty = Document::from_text("");
        assert_eq!(word_at(&empty, 0), 0..0);
    }

    #[test]
    fn word_at_long_line_positions() {
        let mut text = String::from("alpha ");
        text.push_str(&"x ".repeat(REACH));
        let mid = text.len();
        text.push_str("middle ");
        text.push_str(&"y ".repeat(REACH));
        let end = text.len();
        text.push_str("omega");
        assert!(text.len() > 4 * REACH);

        let doc = Document::from_text(&text);
        assert_eq!(word_at(&doc, 2), 0..5);
        assert_eq!(word_at(&doc, mid + 3), mid..mid + 6);
        assert_eq!(word_at(&doc, end + 2), end..doc.len());
        assert_eq!(word_at(&doc, doc.len()), end..doc.len());
    }

    #[test]
    fn word_at_multibyte_straddling_reach_boundaries() {
        let mut text = "a".repeat(10);
        text.push('€');
        text.push_str(&" ".repeat(REACH - 4));
        let word_start = text.len();
        text.push_str("target");
        text.push_str(&" ".repeat(REACH - 5));
        text.push('😀');
        text.push_str(" tail");

        let doc = Document::from_text(&text);
        let offset = word_start + 2;
        assert!(!doc.is_char_boundary(offset - REACH));
        assert!(!doc.is_char_boundary(offset + REACH));
        assert_eq!(word_at(&doc, offset), word_start..word_start + 6);
    }

    #[test]
    fn word_at_unbroken_word_longer_than_window() {
        let text = "a".repeat(3 * REACH);
        let doc = Document::from_text(&text);
        let offset = text.len() / 2;
        let range = word_at(&doc, offset);
        assert_eq!(range, offset - REACH..offset + REACH);
        assert!(is_grapheme_boundary(&doc, range.start));
        assert!(is_grapheme_boundary(&doc, range.end));
    }

    #[test]
    fn word_at_mid_codepoint_offset_on_long_line() {
        let mut text = "x ".repeat(REACH + 10);
        let word_start = text.len();
        let word = "한글";
        text.push_str(word);
        text.push(' ');
        text.push_str(&"y ".repeat(REACH + 10));
        assert!(text.len() > 4 * REACH);

        let doc = Document::from_text(&text);
        let offset = word_start + 1;
        assert!(!doc.is_char_boundary(offset));
        let range = word_at(&doc, offset);
        assert!(is_grapheme_boundary(&doc, range.start));
        assert!(is_grapheme_boundary(&doc, range.end));
        assert_eq!(range, word_start..word_start + word.len());
    }

    #[test]
    fn word_at_flag_probe_preserves_pair_alignment() {
        let text = "🇯🇵".repeat(1200);
        let doc = Document::from_text(&text);
        let first = word_at(&doc, 5600);
        assert_eq!(first, 5600..5608);
        let second = word_at(&doc, 5607);
        assert_eq!(second, 5600..5608);
        assert!(is_grapheme_boundary(&doc, second.start));
        assert!(is_grapheme_boundary(&doc, second.end));
    }

    #[test]
    fn word_at_flag_run_after_skin_tone_modifier() {
        let mut text = "🇯🇵".repeat(600);
        text.push('\u{1F3FB}');
        text.push_str(&"🇯🇵".repeat(600));
        let doc = Document::from_text(&text);
        let caret = 4800 + 4 + 8 * 80;
        let range = word_at(&doc, caret);
        assert_eq!(range, caret..caret + 8);
        assert!(is_grapheme_boundary(&doc, range.start));
        assert!(is_grapheme_boundary(&doc, range.end));
    }

    #[test]
    fn word_at_grapheme_straddling_reach_edges() {
        let offset = 100usize;
        let mut right = "a".repeat(offset + REACH - 1);
        right.push('e');
        right.push('\u{0301}');
        right.push_str(&"z".repeat(80));
        let doc = Document::from_text(&right);
        let range = word_at(&doc, offset);
        assert_eq!(range, 0..offset + REACH + 2);
        assert!(is_grapheme_boundary(&doc, range.start));
        assert!(is_grapheme_boundary(&doc, range.end));

        let mut left = "a".repeat(80);
        let e_pos = left.len();
        left.push('e');
        left.push('\u{0301}');
        left.push_str(&"z".repeat(REACH + 200));
        let doc = Document::from_text(&left);
        let caret = e_pos + 1 + REACH;
        assert!(!is_grapheme_boundary(&doc, caret - REACH));
        let range = word_at(&doc, caret);
        assert_eq!(range.start, e_pos);
        assert!(is_grapheme_boundary(&doc, range.start));
        assert!(is_grapheme_boundary(&doc, range.end));
    }

    #[test]
    fn word_at_word_ending_at_exact_reach() {
        let offset = REACH + 200;
        let mut text = "a".repeat(offset + REACH);
        text.push_str(" tail");
        let doc = Document::from_text(&text);
        assert_eq!(word_at(&doc, offset), offset - REACH..offset + REACH);
    }

    #[test]
    fn word_at_oversized_combining_cluster_respects_snap_cap() {
        let marks = "\u{0301}".repeat(3000);
        let text = format!("a{marks}b");
        let doc = Document::from_text(&text);
        let offset = 1 + 2200 * 2;
        let range = word_at(&doc, offset);
        assert!(doc.is_char_boundary(range.start));
        assert!(doc.is_char_boundary(range.end));
        assert!(range.contains(&offset));
        assert_eq!(range.start, offset - REACH);
    }
}
