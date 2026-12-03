//! `$...$` and `$$...$$` in ordinary text. The source bytes stay as typed.
//! Delimiters become syntax and the body is marked so the live pane can
//! draw a formula there. Code, code blocks, and HTML are left alone.
//! A backslash is already an escape, so `\(...\)` and `\[...\]` are not
//! formulas.

use std::ops::Range;

use crate::map::{SourceMap, Span, SpanKind, Style, Syntax};

struct Formula {
    open: Range<usize>,
    body: Range<usize>,
    close: Range<usize>,
}

pub(crate) fn mark(src: &str, map: &mut SourceMap) {
    let spans: Vec<Span> = map.iter().collect();
    let formulas = find(src, &spans);
    if formulas.is_empty() {
        return;
    }
    let mut out = Vec::with_capacity(spans.len() + formulas.len() * 2);
    let mut fi = 0;
    for span in spans {
        while fi < formulas.len() && formulas[fi].close.end <= span.range.start {
            fi += 1;
        }
        if fi >= formulas.len() || formulas[fi].open.start >= span.range.end {
            out.push(span);
        } else {
            out.extend(cut_span(span, &formulas[fi..]));
        }
    }
    *map = SourceMap::from_spans(out);
}

fn allowed(span: &Span) -> bool {
    !span.style.contains(Style::CODE)
        && !span.style.contains(Style::CODE_BLOCK)
        && !span.style.contains(Style::HTML)
}

/// The `$` at `i` is the character an escape produced, so it is not an opener.
fn escaped_before(src: &str, spans: &[Span], si: usize, i: usize) -> bool {
    if i == 0 || src.as_bytes()[i - 1] != b'\\' {
        return false;
    }
    let at = i - 1;
    let span = if spans[si].range.start <= at {
        &spans[si]
    } else if si > 0 {
        &spans[si - 1]
    } else {
        return false;
    };
    span.range.start <= at
        && at < span.range.end
        && matches!(span.kind, SpanKind::Syntax(Syntax::Escape))
}

fn span_index(spans: &[Span], mut si: usize, i: usize) -> Option<usize> {
    while si < spans.len() && spans[si].range.end <= i {
        si += 1;
    }
    (si < spans.len() && spans[si].range.start <= i && i < spans[si].range.end).then_some(si)
}

fn covers_only_allowed(spans: &[Span], range: Range<usize>, hint: usize) -> Result<(), usize> {
    let mut at = range.start;
    for span in spans.iter().skip(hint) {
        if span.range.end <= range.start {
            continue;
        }
        if span.range.start >= range.end {
            break;
        }
        if span.range.start > at {
            return Err(span.range.start);
        }
        if !allowed(span) {
            return Err(span.range.end);
        }
        // A syntax span has to sit wholly inside the formula. Splitting one
        // would leave a delimiter on each side of the cut.
        if matches!(span.kind, SpanKind::Syntax(_)) {
            if span.range.start < range.start {
                return Err(span.range.end);
            }
            if span.range.end > range.end {
                return Err(range.end.saturating_sub(1));
            }
        }
        at = at.max(span.range.end);
        if at >= range.end {
            return Ok(());
        }
    }
    if at >= range.end {
        Ok(())
    } else {
        Err(range.end)
    }
}

/// Emphasis, strong, strike, and link runs must sit wholly inside the
/// formula, or the formula wholly inside them. `*a $b* c$` does neither.
fn nested_styles(spans: &[Span], range: &Range<usize>, hint: usize) -> Result<(), usize> {
    const FLAGS: [Style; 6] = [
        Style::EMPHASIS,
        Style::STRONG,
        Style::STRIKE,
        Style::LINK,
        Style::IMAGE,
        Style::FOOTNOTE,
    ];
    let mut start = hint.min(spans.len());
    while start < spans.len() && spans[start].range.end <= range.start {
        start += 1;
    }
    for flag in FLAGS {
        let mut i = start;
        while i < spans.len() && spans[i].range.start < range.end {
            if !spans[i].style.contains(flag) {
                i += 1;
                continue;
            }
            // Walk only within `range` plus at most one boundary span on each
            // side, avoiding O(S) scans across huge surrounding runs.
            let mut a = i;
            while a > 0 && spans[a].range.start > range.start && spans[a - 1].style.contains(flag) {
                a -= 1;
            }
            let extends_left = spans[a].range.start < range.start
                || (spans[a].range.start == range.start
                    && a > 0
                    && spans[a - 1].style.contains(flag));

            let mut b = i;
            while b + 1 < spans.len()
                && spans[b].range.end < range.end
                && spans[b + 1].style.contains(flag)
            {
                b += 1;
            }
            let extends_right = spans[b].range.end > range.end
                || (spans[b].range.end == range.end
                    && b + 1 < spans.len()
                    && spans[b + 1].style.contains(flag));

            let inside = !extends_left && !extends_right;
            let around = (extends_left || spans[a].range.start == range.start)
                && (extends_right || spans[b].range.end == range.end);
            if !inside && !around {
                let skip_until = if extends_left {
                    spans[b].range.end
                } else {
                    spans[a].range.start
                };
                return Err(skip_until);
            }
            i = b + 1;
        }
    }
    Ok(())
}

fn can_mark(spans: &[Span], range: Range<usize>, hint: usize) -> Result<(), usize> {
    covers_only_allowed(spans, range.clone(), hint)?;
    nested_styles(spans, &range, hint)
}

#[derive(Default)]
struct InlineCache {
    /// Cached scan covers openers `i < end`.
    end: usize,
    /// First non-skipped `$` on this line after `i`, if any, as `(j, sj)`.
    closer: Option<(usize, usize)>,
    /// No opener `i < fail_until` can form a valid formula closing at `closer`.
    fail_until: usize,
}

fn find(src: &str, spans: &[Span]) -> Vec<Formula> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut si = 0;
    let mut i = 0;
    let mut inline_cache = InlineCache::default();
    let mut display_no_closer_until = 0;
    while i < bytes.len() {
        while si < spans.len() && spans[si].range.end <= i {
            si += 1;
        }
        if si >= spans.len() || spans[si].range.start > i {
            break;
        }
        let span = &spans[si];
        if !allowed(span) {
            i = span.range.end;
            continue;
        }
        if !matches!(span.kind, SpanKind::Text)
            || bytes[i] != b'$'
            || escaped_before(src, spans, si, i)
        {
            i += 1;
            continue;
        }
        let display = i + 1 < bytes.len() && bytes[i + 1] == b'$';
        let formula = if display {
            display_at(src, spans, si, i, &mut display_no_closer_until)
        } else {
            inline_at(src, spans, si, i, &mut inline_cache)
        };
        if let Some(formula) = formula {
            i = formula.close.end;
            out.push(formula);
        } else {
            i += 1;
        }
    }
    out
}

fn display_at(
    src: &str,
    spans: &[Span],
    si: usize,
    i: usize,
    no_closer_until: &mut usize,
) -> Option<Formula> {
    if i < *no_closer_until {
        return None;
    }
    let bytes = src.as_bytes();
    let mut j = i + 2;
    let mut sj = si;
    while j + 1 < bytes.len() {
        if bytes[j] == b'\n' && bytes[j + 1] == b'\n' {
            *no_closer_until = j;
            return None;
        }
        if bytes[j] == b'$' && bytes[j + 1] == b'$' {
            sj = span_index(spans, sj, j)?;
            if escaped_before(src, spans, sj, j) {
                j += 1;
                continue;
            }
            let body = i + 2..j;
            let whole = i..j + 2;
            if body_has_text(src, body.clone()) && can_mark(spans, whole, si).is_ok() {
                return Some(Formula {
                    open: i..i + 2,
                    body,
                    close: j..j + 2,
                });
            }
            return None;
        }
        j += 1;
    }
    *no_closer_until = bytes.len();
    None
}

fn inline_at(
    src: &str,
    spans: &[Span],
    si: usize,
    i: usize,
    cache: &mut InlineCache,
) -> Option<Formula> {
    let bytes = src.as_bytes();
    let after = src[i + 1..].chars().next()?;
    if after.is_whitespace() {
        return None;
    }
    if i >= cache.end {
        let mut j = i + 1;
        let mut sj = si;
        let mut found = None;
        let mut scanned_end = bytes.len();
        while j < bytes.len() {
            if bytes[j] == b'\n' {
                scanned_end = j;
                break;
            }
            if bytes[j] == b'$' {
                let Some(next_sj) = span_index(spans, sj, j) else {
                    scanned_end = j;
                    break;
                };
                sj = next_sj;
                if escaped_before(src, spans, sj, j) {
                    j += 1;
                    continue;
                }
                // `$5-$10`: a closer with a digit after it is a price, not math.
                // Keep scanning so `$5-$10$` can still close on the last `$`.
                if j + 1 < bytes.len() && bytes[j + 1].is_ascii_digit() {
                    j += 1;
                    continue;
                }
                scanned_end = j;
                found = Some((j, sj));
                break;
            }
            j += 1;
        }
        *cache = InlineCache {
            end: scanned_end,
            closer: found,
            fail_until: 0,
        };
    }

    let (j, _) = cache.closer?;
    if i < cache.fail_until {
        return None;
    }
    let preceded_by_space = src[..j]
        .chars()
        .next_back()
        .is_some_and(char::is_whitespace);
    let doubled = j + 1 < bytes.len() && bytes[j + 1] == b'$';
    if preceded_by_space || doubled {
        cache.fail_until = j;
        return None;
    }
    if j <= i + 1 {
        return None;
    }
    match can_mark(spans, i..j + 1, si) {
        Ok(()) => Some(Formula {
            open: i..i + 1,
            body: i + 1..j,
            close: j..j + 1,
        }),
        Err(skip_until) => {
            cache.fail_until = cache.fail_until.max(skip_until.min(j));
            None
        }
    }
}

fn body_has_text(src: &str, body: Range<usize>) -> bool {
    src[body].chars().any(|c| !c.is_whitespace())
}

enum Part {
    Keep,
    Body,
    Delim,
}

fn cut_span(span: Span, formulas: &[Formula]) -> Vec<Span> {
    let mut out = Vec::new();
    let mut at = span.range.start;
    let end = span.range.end;
    for formula in formulas {
        if formula.close.end <= at {
            continue;
        }
        if formula.open.start >= end {
            break;
        }
        if at < formula.open.start {
            let to = formula.open.start.min(end);
            out.push(piece(&span, at..to, Part::Keep));
            at = to;
        }
        for (region, part) in [
            (formula.open.clone(), Part::Delim),
            (formula.body.clone(), Part::Body),
            (formula.close.clone(), Part::Delim),
        ] {
            let a = region.start.max(at);
            let b = region.end.min(end);
            if a < b {
                out.push(piece(&span, a..b, part));
                at = b;
            }
        }
        if at >= end {
            break;
        }
    }
    if at < end {
        out.push(piece(&span, at..end, Part::Keep));
    }
    out
}

fn piece(span: &Span, range: Range<usize>, part: Part) -> Span {
    let mut style = span.style;
    let kind = match part {
        Part::Keep => span.kind.clone(),
        Part::Body => {
            style.insert(Style::MATH);
            span.kind.clone()
        }
        Part::Delim => {
            style.insert(Style::MATH);
            SpanKind::Syntax(Syntax::Delimiter)
        }
    };
    Span {
        range,
        kind,
        style,
        heading: span.heading,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GfmParser, MarkdownParser, SpanKind, Style};

    fn marked(src: &str) -> Vec<Span> {
        GfmParser
            .parse(src)
            .map
            .iter()
            .filter(|s| s.style.contains(Style::MATH))
            .collect()
    }

    #[test]
    fn inline_and_display_keep_their_bytes() {
        let src = "Energy $E=mc^2$ today.\n\n$$\\frac{1}{2}$$\n";
        let spans = marked(src);
        assert_eq!(spans.len(), 6);
        assert!(matches!(spans[0].kind, SpanKind::Syntax(_)));
        assert_eq!(&src[spans[1].range.clone()], "E=mc^2");
        assert!(!spans[1].style.contains(Style::CODE));
        assert!(matches!(spans[3].kind, SpanKind::Syntax(_)));
        assert_eq!(&src[spans[3].range.clone()], "$$");
        assert_eq!(&src[spans[4].range.clone()], "\\frac{1}{2}");
        let again = GfmParser.parse(src);
        again.map.validate(src.len()).unwrap();
        let plain: Vec<_> = again
            .map
            .iter()
            .filter(|s| !s.style.contains(Style::MATH))
            .map(|s| src[s.range.clone()].to_owned())
            .collect();
        assert!(plain.iter().any(|s| s.contains("Energy")));
        assert!(plain.iter().any(|s| s.contains("today")));
    }

    #[test]
    fn a_display_formula_may_break_a_line() {
        let src = "$$\n\\frac{1}{2}\n$$\n";
        let spans = marked(src);
        assert!(spans.len() >= 3);
        assert_eq!(&src[spans[0].range.clone()], "$$");
        assert!(spans.iter().any(|s| src[s.range.clone()].contains("frac")));
        GfmParser.parse(src).map.validate(src.len()).unwrap();
    }

    #[test]
    fn code_escapes_and_currency_stay_text() {
        for src in [
            "use `$x$` here\n",
            "cost is \\$5 today\n",
            "pay $5 and $10 now\n",
            "costs $5-$10 today\n",
            "$20/$30\n",
            "about $1$2\n",
            "hello $.;'there\n",
            "$$\n\n$$\n",
            "```\n$x$\n```\n",
            "\\(a\\) and \\[b\\]\n",
        ] {
            assert!(marked(src).is_empty(), "marked {src:?}");
            GfmParser.parse(src).map.validate(src.len()).unwrap();
        }
    }

    fn joined(src: &str) -> String {
        marked(src)
            .iter()
            .map(|s| src[s.range.clone()].to_owned())
            .collect()
    }

    #[test]
    fn a_sum_of_prices_is_still_a_formula() {
        let src = "total $5-$10$\n";
        assert_eq!(joined(src), "$5-$10$");
        GfmParser.parse(src).map.validate(src.len()).unwrap();
    }

    #[test]
    fn a_formula_does_not_cross_emphasis_or_a_link() {
        for src in ["*a $b* c$\n", "a *$b* c$\n", "[a $b](u) c$\n"] {
            assert!(marked(src).is_empty(), "marked {src:?}");
            GfmParser.parse(src).map.validate(src.len()).unwrap();
        }
        assert_eq!(joined("a *$b$* c\n"), "$b$");
        assert_eq!(joined("$a *b* c$\n"), "$a *b* c$");
        assert_eq!(joined("[a $b$](u)\n"), "$b$");
        for src in ["a *$b$* c\n", "$a *b* c$\n", "[a $b$](u)\n"] {
            GfmParser.parse(src).map.validate(src.len()).unwrap();
        }
    }

    #[test]
    fn failed_openers_do_not_hide_later_formulas() {
        assert_eq!(joined("$$ not closed\n$x$\n"), "$x$");
        assert_eq!(joined("$$x$\n"), "$x$");
        assert_eq!(joined("pay $5 and $x$\n"), "$x$");
        assert_eq!(joined("$5 and $$x$$\n"), "$$x$$");
        assert_eq!(joined("*a $1$1* $b$\n"), "$b$");
        assert_eq!(joined("*a $1$1$*\n"), "$1$1$");
    }

    #[test]
    fn pathological_math_inputs_stay_linear() {
        // CRO-198: previously O(N^3) (~5.3e9 iterations for 2000 repeats).
        let src = "$1*a*".repeat(2_000);
        let out = GfmParser.parse(&src);
        out.map.validate(src.len()).unwrap();
        assert!(marked(&src).is_empty());

        // Inline cache with trailing space-preceded `$` and crossed emphasis.
        let src = format!("{} $b\n", "$1".repeat(10_000));
        let out = GfmParser.parse(&src);
        out.map.validate(src.len()).unwrap();
        assert!(marked(&src).is_empty());

        let src = format!("*a {}* b$\n", "$1".repeat(10_000));
        let out = GfmParser.parse(&src);
        out.map.validate(src.len()).unwrap();
        assert!(marked(&src).is_empty());

        // Display scanner with many escaped `\$$` and unclosed `$$`.
        let src = format!(
            "$${}\n\n$${}\n",
            " \\$$".repeat(3_000),
            " \\$$".repeat(3_000)
        );
        let out = GfmParser.parse(&src);
        out.map.validate(src.len()).unwrap();
        assert!(marked(&src).is_empty());

        // CRO-242: many formulas previously rescanned nested_styles from span 0.
        let src = "$a$\n\n".repeat(5_000);
        let out = GfmParser.parse(&src);
        out.map.validate(src.len()).unwrap();
        let count = out
            .map
            .iter()
            .filter(|s| s.style.contains(Style::MATH) && matches!(s.kind, SpanKind::Text))
            .count();
        assert_eq!(count, 5_000);

        // Many formulas inside one surrounding emphasis run stay linear.
        let src = format!("*{}*\n", "$a$ ".repeat(2_000));
        let out = GfmParser.parse(&src);
        out.map.validate(src.len()).unwrap();
        let count = out
            .map
            .iter()
            .filter(|s| s.style.contains(Style::MATH) && matches!(s.kind, SpanKind::Text))
            .count();
        assert_eq!(count, 2_000);
    }
}
