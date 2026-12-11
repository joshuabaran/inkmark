//! Lightweight YAML frontmatter extractor for the live-pane metadata card.
//!
//! Keeps exact document byte ranges for every entry so clicking a row in the
//! rendered card places the caret on that key's line when the raw YAML reveals.

use std::ops::Range;

use inkmark_buffer::Document;

/// One top-level key/value pair parsed from YAML frontmatter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub key: String,
    pub value: String,
    /// Document byte range of the key token (for click-to-reveal).
    pub key_source: Range<usize>,
    /// Document byte range of the value portion (or end of the key line).
    pub value_source: Range<usize>,
}

/// Result of extracting display content from a frontmatter block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ParsedFrontmatter {
    /// Structured top-level YAML `key: value` pairs.
    Entries(Vec<Entry>),
    /// Fallback when the frontmatter has no top-level `key: value` entries
    /// (for example comments-only or non-mapping text): non-empty body lines
    /// with their document byte ranges.
    Raw(Vec<(String, Range<usize>)>),
}

/// Extracts key/value entries (or fallback raw lines) from a `BlockKind::Frontmatter`
/// block spanning `block_range` in `doc`.
pub(crate) fn parse(doc: &Document, block_range: Range<usize>) -> ParsedFrontmatter {
    let raw = doc.slice(block_range.clone()).into_owned();
    let Some((body_rel_start, body_rel_end)) = body_bounds(&raw) else {
        return ParsedFrontmatter::Raw(Vec::new());
    };
    let body_offset = block_range.start + body_rel_start;
    let body = &raw[body_rel_start..body_rel_end];
    let lines = split_lines_with_offsets(body, body_offset);

    let mut entries = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = &lines[i];
        let trimmed = line.text.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        // Only top-level (column-0) `key: ...` starts an entry.
        if line.text.starts_with([' ', '\t']) {
            i += 1;
            continue;
        }
        let Some((key, key_len, rest)) = split_key_value(line.text) else {
            i += 1;
            continue;
        };
        let key_source = line.start..line.start + key_len;
        let inline = strip_inline_comment(rest).trim();

        let (value, end_byte, next_i) = if is_block_scalar(inline) {
            let (folded, last_end, next) = collect_indented_scalar(&lines, i + 1);
            (folded, last_end.unwrap_or(line.end), next)
        } else if inline.is_empty() {
            let (collected, last_end, next) = collect_nested(&lines, i + 1);
            (collected, last_end.unwrap_or(line.end), next)
        } else {
            (format_inline_value(inline), line.end, i + 1)
        };

        let val_start = (line.start + key_len).min(end_byte);
        entries.push(Entry {
            key,
            value,
            key_source,
            value_source: val_start..end_byte,
        });
        i = next_i;
    }

    if !entries.is_empty() {
        return ParsedFrontmatter::Entries(entries);
    }

    let raw_lines = lines
        .into_iter()
        .filter(|l| !l.text.trim().is_empty())
        .map(|l| (l.text.trim_end().to_owned(), l.start..l.end))
        .collect();
    ParsedFrontmatter::Raw(raw_lines)
}

struct Line<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

/// Returns byte bounds (relative to `raw`) of the YAML body between the
/// opening `---` line and the closing `---` / `...` line.
fn body_bounds(raw: &str) -> Option<(usize, usize)> {
    let first_nl = raw.find('\n')?;
    let body_start = first_nl + 1;
    if body_start >= raw.len() {
        return None;
    }
    // The closing delimiter is on the last line of `block_range`.
    let without_trailing_nl = raw.strip_suffix('\n').unwrap_or(raw);
    let last_line_start = without_trailing_nl.rfind('\n').map_or(0, |i| i + 1);
    if last_line_start < body_start {
        return None;
    }
    Some((body_start, last_line_start))
}

fn split_lines_with_offsets<'a>(body: &'a str, base: usize) -> Vec<Line<'a>> {
    let mut out = Vec::new();
    let mut pos = 0;
    for chunk in body.split_inclusive('\n') {
        let stripped = chunk.trim_end_matches(['\r', '\n']);
        out.push(Line {
            text: stripped,
            start: base + pos,
            end: base + pos + stripped.len(),
        });
        pos += chunk.len();
    }
    out
}

/// Splits a top-level YAML mapping line `key: value` into `(key, key_byte_len, rest_after_colon)`.
fn split_key_value(line: &str) -> Option<(String, usize, &str)> {
    if line.starts_with('-') || line.starts_with('#') {
        return None;
    }
    let bytes = line.as_bytes();
    let (key, colon_idx) = if bytes.first() == Some(&b'"') || bytes.first() == Some(&b'\'') {
        let quote = bytes[0];
        let mut idx = 1;
        let mut escaped = false;
        while idx < bytes.len() {
            if escaped {
                escaped = false;
            } else if quote == b'"' && bytes[idx] == b'\\' {
                escaped = true;
            } else if bytes[idx] == quote {
                break;
            }
            idx += 1;
        }
        if idx >= bytes.len() {
            return None;
        }
        let after_quote = idx + 1;
        let rest_ws = line[after_quote..].trim_start_matches([' ', '\t']);
        if !rest_ws.starts_with(':') {
            return None;
        }
        let colon = line.len() - rest_ws.len();
        (line[1..idx].to_owned(), colon)
    } else {
        let mut colon = None;
        for (idx, b) in bytes.iter().enumerate() {
            if *b == b':' {
                let next = bytes.get(idx + 1).copied();
                if matches!(next, None | Some(b' ' | b'\t')) {
                    colon = Some(idx);
                    break;
                }
            }
        }
        let colon = colon?;
        let key = line[..colon].trim_end();
        if key.is_empty() {
            return None;
        }
        (key.to_owned(), colon)
    };
    let rest = &line[colon_idx + 1..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((key, colon_idx, rest))
}

fn is_block_scalar(inline: &str) -> bool {
    let Some(first) = inline.as_bytes().first().copied() else {
        return false;
    };
    if first != b'|' && first != b'>' {
        return false;
    }
    inline[1..]
        .bytes()
        .all(|b| matches!(b, b'-' | b'+' | b'0'..=b'9'))
}

fn collect_indented_scalar(lines: &[Line<'_>], start: usize) -> (String, Option<usize>, usize) {
    let mut parts = Vec::new();
    let mut last_end = None;
    let mut i = start;
    while i < lines.len() {
        let line = &lines[i];
        if line.text.trim().is_empty() {
            i += 1;
            continue;
        }
        if !line.text.starts_with([' ', '\t']) {
            break;
        }
        parts.push(line.text.trim());
        last_end = Some(line.end);
        i += 1;
    }
    (parts.join(" "), last_end, i)
}

fn collect_nested(lines: &[Line<'_>], start: usize) -> (String, Option<usize>, usize) {
    let mut items = Vec::new();
    let mut last_end = None;
    let mut i = start;
    while i < lines.len() {
        let line = &lines[i];
        let trimmed = line.text.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        let indented = line.text.starts_with([' ', '\t']);
        let is_seq_item = trimmed == "-" || trimmed.starts_with("- ");
        if !indented && !is_seq_item {
            break;
        }
        if trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            let cleaned = unquote(strip_inline_comment(item).trim());
            if !cleaned.is_empty() {
                items.push(cleaned);
            }
        } else if trimmed != "-" {
            let cleaned = strip_inline_comment(trimmed).trim();
            if !cleaned.is_empty() {
                items.push(cleaned.to_owned());
            }
        }
        last_end = Some(line.end);
        i += 1;
    }
    (items.join(", "), last_end, i)
}

fn format_inline_value(inline: &str) -> String {
    if let Some(inner) = inline.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let items: Vec<String> = split_flow_items(inner)
            .into_iter()
            .map(|s| unquote(s.trim()))
            .filter(|s| !s.is_empty())
            .collect();
        return items.join(", ");
    }
    unquote(inline)
}

fn split_flow_items(inner: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let bytes = inner.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if q == b'"' && b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b',' => {
                    out.push(&inner[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
    }
    out.push(&inner[start..]);
    out
}

/// Strips a trailing `# comment` when preceded by whitespace and outside quotes.
fn strip_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if q == b'"' && b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => {
                    return &s[..i];
                }
                _ => {}
            }
        }
    }
    s
}

fn unquote(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return s[1..s.len() - 1].to_owned();
    }
    s.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use inkmark_parse::{BlockKind, GfmParser, MarkdownParser};

    fn parse_first(src: &str) -> ParsedFrontmatter {
        let doc = Document::from_text(src);
        let parsed = GfmParser.parse(src);
        let fm = parsed
            .blocks
            .iter()
            .find(|b| b.kind == BlockKind::Frontmatter)
            .expect("frontmatter block");
        parse(&doc, fm.range)
    }

    #[test]
    fn parses_skill_and_mdc_frontmatter_with_source_ranges() {
        let src = "\
---
name: poteto-mode
description: >
  Concise, detailed responses
  and verified work.
globs:
  - \"crates/**/*.rs\"
  - \"Cargo.toml\"
tags: [rust, \"egui, wgpu\", markdown]
alwaysApply: false # comment
---

# Heading
";
        let ParsedFrontmatter::Entries(entries) = parse_first(src) else {
            panic!("expected structured entries");
        };
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].key, "name");
        assert_eq!(entries[0].value, "poteto-mode");
        assert_eq!(&src[entries[0].key_source.clone()], "name");

        assert_eq!(entries[1].key, "description");
        assert_eq!(
            entries[1].value,
            "Concise, detailed responses and verified work."
        );

        assert_eq!(entries[2].key, "globs");
        assert_eq!(entries[2].value, "crates/**/*.rs, Cargo.toml");

        assert_eq!(entries[3].key, "tags");
        assert_eq!(entries[3].value, "rust, egui, wgpu, markdown");

        assert_eq!(entries[4].key, "alwaysApply");
        assert_eq!(entries[4].value, "false");
    }

    #[test]
    fn preserves_colons_inside_urls_and_falls_back_for_non_mappings() {
        let src = "---\nurl: https://example.com/a:b\n---\n";
        let ParsedFrontmatter::Entries(entries) = parse_first(src) else {
            panic!("expected entries");
        };
        assert_eq!(entries[0].key, "url");
        assert_eq!(entries[0].value, "https://example.com/a:b");

        let plain = "---\njust plain text\n---\n";
        let ParsedFrontmatter::Raw(lines) = parse_first(plain) else {
            panic!("expected raw fallback");
        };
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, "just plain text");
        assert_eq!(&plain[lines[0].1.clone()], "just plain text");
    }
}
