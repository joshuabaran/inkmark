//! `$...$` and `$$...$$` in ordinary text. The source bytes stay as typed.
//! Delimiters become syntax and the body is marked so the live pane can
//! draw a formula there. Code, code blocks, and HTML are left alone.
//! A backslash is already an escape, so `\(...\)` and `\[...\]` are not
//! formulas.

use std::ops::Range;

use crate::map::{SourceMap, Span, SpanKind, Style, Syntax};

#[derive(Debug, PartialEq, Eq)]
struct Formula {
    open: Range<usize>,
    body: Range<usize>,
    close: Range<usize>,
}

#[cfg(test)]
thread_local! {
    static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[inline(always)]
fn tick() {
    STEPS.with(|s| s.set(s.get() + 1));
}

#[cfg(not(test))]
#[inline(always)]
fn tick() {}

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
        && !span.style.contains(Style::FRONTMATTER)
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
        tick();
        si += 1;
    }
    (si < spans.len() && spans[si].range.start <= i && i < spans[si].range.end).then_some(si)
}

fn covers_only_allowed(spans: &[Span], range: Range<usize>, hint: usize) -> Result<(), usize> {
    let mut at = range.start;
    for span in spans.iter().skip(hint) {
        tick();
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

const STYLE_FLAGS: [Style; 6] = [
    Style::EMPHASIS,
    Style::STRONG,
    Style::STRIKE,
    Style::LINK,
    Style::IMAGE,
    Style::FOOTNOTE,
];

/// Emphasis, strong, strike, and link runs must sit wholly inside the
/// formula, or the formula wholly inside them. `*a $b* c$` does neither.
///
/// Caller must ensure `covers_only_allowed` already succeeded for `range`, so
/// `spans[si..=sj]` contiguously covers `range.start..range.end`.
fn nested_styles(
    spans: &[Span],
    range: &Range<usize>,
    si: usize,
    sj: usize,
    mut flag_ok_from: Option<&mut [Option<usize>; 6]>,
) -> Result<(), usize> {
    for (fi, flag) in STYLE_FLAGS.into_iter().enumerate() {
        if flag_ok_from
            .as_deref()
            .and_then(|cache| cache[fi])
            .is_some_and(|ok| si >= ok)
        {
            continue;
        }
        // Any maximal style run overlapping `range` that does not cross either
        // boundary is strictly inside `range`. So only runs crossing `range.start`
        // (at `si`) or `range.end` (at `sj`) can fail nesting, and they pass iff
        // every span in `si..=sj` carries `flag`.
        let left_crosses = spans[si].style.contains(flag)
            && (spans[si].range.start < range.start
                || (si > 0 && spans[si - 1].style.contains(flag)));
        let right_crosses = spans[sj].style.contains(flag)
            && (spans[sj].range.end > range.end
                || (sj + 1 < spans.len() && spans[sj + 1].style.contains(flag)));
        if !left_crosses && !right_crosses {
            continue;
        }
        if right_crosses {
            let mut k = sj;
            while k > si && spans[k - 1].style.contains(flag) {
                tick();
                k -= 1;
            }
            if let Some(cache) = flag_ok_from.as_deref_mut() {
                cache[fi] = Some(k);
            }
            if k > si || !spans[si].style.contains(flag) {
                return Err(spans[k].range.start);
            }
        } else {
            let mut k = si;
            while k <= sj && spans[k].style.contains(flag) {
                tick();
                k += 1;
            }
            if k <= sj {
                return Err(spans[k - 1].range.end);
            }
            if let Some(cache) = flag_ok_from.as_deref_mut() {
                cache[fi] = Some(si);
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct InlineCache {
    /// Cached scan covers openers `i < end`.
    end: usize,
    /// First non-skipped `$` on this line after `i`, if any, as `(j, sj)`.
    closer: Option<(usize, usize)>,
    /// No opener `i < fail_until` can form a valid formula closing at `closer`.
    fail_until: usize,
    /// `covers_only_allowed` already succeeded for every opener `i >= ok` closing at `closer`.
    covers_ok_from: Option<usize>,
    /// Per-flag start span index `ok` such that `spans[ok..=sj]` all carry that flag.
    flag_ok_from: [Option<usize>; 6],
}

fn find(src: &str, spans: &[Span]) -> Vec<Formula> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut si = 0;
    let mut i = 0;
    let mut inline_cache = InlineCache::default();
    let mut display_no_closer_until = 0;
    while i < bytes.len() {
        tick();
        while si < spans.len() && spans[si].range.end <= i {
            tick();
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

/// Whether a CommonMark blank line starts immediately after the `\n` at `nl`
/// (zero or more spaces/tabs followed by `\n` or `\r\n`). Returns `Ok(())` if
/// blank, or `Err(next)` with the index of the first non-blank-space byte so
/// callers can skip straight past the checked whitespace.
fn blank_line_after(bytes: &[u8], nl: usize) -> Result<(), usize> {
    let mut k = nl + 1;
    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
        tick();
        k += 1;
    }
    if k < bytes.len() && bytes[k] == b'\r' && bytes.get(k + 1) == Some(&b'\n') {
        return Ok(());
    }
    if k < bytes.len() && bytes[k] == b'\n' {
        return Ok(());
    }
    Err(k)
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
        tick();
        if bytes[j] == b'\n' {
            match blank_line_after(bytes, j) {
                Ok(()) => {
                    *no_closer_until = j;
                    return None;
                }
                Err(next) => {
                    j = next;
                    continue;
                }
            }
        }
        if bytes[j] == b'$' && bytes[j + 1] == b'$' {
            sj = span_index(spans, sj, j)?;
            if escaped_before(src, spans, sj, j) {
                j += 1;
                continue;
            }
            let body = i + 2..j;
            let whole = i..j + 2;
            if body_has_text(src, body.clone())
                && covers_only_allowed(spans, whole.clone(), si).is_ok()
                && let Some(end_sj) = span_index(spans, sj, j + 1)
                && nested_styles(spans, &whole, si, end_sj, None).is_ok()
            {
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
            tick();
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
            covers_ok_from: None,
            flag_ok_from: [None; 6],
        };
    }

    let (j, sj) = cache.closer?;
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
    let range = i..j + 1;
    if cache.covers_ok_from.is_none_or(|ok| i < ok) {
        match covers_only_allowed(spans, range.clone(), si) {
            Ok(()) => cache.covers_ok_from = Some(i),
            Err(skip_until) => {
                cache.fail_until = cache.fail_until.max(skip_until.min(j));
                return None;
            }
        }
    }
    match nested_styles(spans, &range, si, sj, Some(&mut cache.flag_ok_from)) {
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
            "$$a\n \nb$$\n",
            "$$a\n\t\nb$$\n",
            "$$a\r\n\r\nb$$\n",
            "$$a\r\n  \r\nb$$\n",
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

    fn measure_steps(src: &str) -> (crate::ParseOutput, usize) {
        STEPS.with(|s| s.set(0));
        let out = GfmParser.parse(src);
        let steps = STEPS.with(std::cell::Cell::get);
        (out, steps)
    }

    #[test]
    fn pathological_math_inputs_scale_linearly() {
        type Case = (&'static str, fn(usize) -> String, bool);
        let cases: &[Case] = &[
            // PR #71 finding 1: per-opener style runs sharing one closer.
            (
                "link_openers",
                |n| format!("{}z$\n", "[$1 a](u) ".repeat(n)),
                true,
            ),
            (
                "emph_openers",
                |n| format!("{}z$\n", "*$1 a* ".repeat(n)),
                true,
            ),
            (
                "strike_openers",
                |n| format!("{}z$\n", "~~$1 a~~ ".repeat(n)),
                true,
            ),
            (
                "nested_emph_links",
                |n| format!("*{}[z$](u)*\n", "[$1 a](u) ".repeat(n)),
                true,
            ),
            // CRO-198: previously O(N^3).
            ("price_emph", |n| "$1*a*".repeat(n), true),
            (
                "price_space_closer",
                |n| format!("{} $b\n", "$1".repeat(n)),
                true,
            ),
            (
                "crossed_emph_prices",
                |n| format!("*a {}* b$\n", "$1".repeat(n)),
                true,
            ),
            (
                "display_escaped",
                |n| format!("$${}\n\n$${}\n", " \\$$".repeat(n), " \\$$".repeat(n)),
                true,
            ),
            // CRO-242: many formulas previously rescanned nested_styles from span 0.
            ("many_formulas", |n| "$a$\n\n".repeat(n), false),
            (
                "many_formulas_in_emph",
                |n| format!("*{}*\n", "$a$ ".repeat(n)),
                false,
            ),
        ];

        for &(name, build, expect_empty) in cases {
            let small = build(500);
            let large = build(2_000);
            let (out_s, steps_s) = measure_steps(&small);
            let (out_l, steps_l) = measure_steps(&large);
            out_s.map.validate(small.len()).unwrap();
            out_l.map.validate(large.len()).unwrap();
            if expect_empty {
                assert!(
                    out_l.map.iter().all(|s| !s.style.contains(Style::MATH)),
                    "{name}: expected no formulas"
                );
            } else {
                let count = out_l
                    .map
                    .iter()
                    .filter(|s| s.style.contains(Style::MATH) && matches!(s.kind, SpanKind::Text))
                    .count();
                assert_eq!(count, 2_000, "{name}: expected 2000 formulas");
            }
            // Linear scaling gives ~4x for 4x input; quadratic gives ~16x.
            assert!(
                steps_l <= steps_s * 5,
                "{name}: non-linear scaling: 500 -> {steps_s} steps, 2000 -> {steps_l} steps"
            );
        }
    }

    /// Naive reference implementation matching the original unoptimized spec,
    /// used to differentially check `find` on randomized inputs.
    fn naive_find(src: &str, spans: &[Span]) -> Vec<Formula> {
        fn naive_style_run(spans: &[Span], index: usize, flag: Style) -> Range<usize> {
            let mut a = index;
            while a > 0 && spans[a - 1].style.contains(flag) {
                a -= 1;
            }
            let mut b = index;
            while b + 1 < spans.len() && spans[b + 1].style.contains(flag) {
                b += 1;
            }
            spans[a].range.start..spans[b].range.end
        }
        fn naive_can_mark(spans: &[Span], range: Range<usize>, hint: usize) -> bool {
            if covers_only_allowed(spans, range.clone(), hint).is_err() {
                return false;
            }
            for flag in STYLE_FLAGS {
                let mut i = 0;
                while i < spans.len() && spans[i].range.end <= range.start {
                    i += 1;
                }
                while i < spans.len() && spans[i].range.start < range.end {
                    if !spans[i].style.contains(flag) {
                        i += 1;
                        continue;
                    }
                    let run = naive_style_run(spans, i, flag);
                    let inside = range.start <= run.start && run.end <= range.end;
                    let around = run.start <= range.start && range.end <= run.end;
                    if !inside && !around {
                        return false;
                    }
                    while i < spans.len() && spans[i].range.start < run.end {
                        i += 1;
                    }
                }
            }
            true
        }
        let bytes = src.as_bytes();
        let mut out = Vec::new();
        let mut si = 0;
        let mut i = 0;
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
            let formula = if i + 1 < bytes.len() && bytes[i + 1] == b'$' {
                let mut j = i + 2;
                let mut res = None;
                while j + 1 < bytes.len() {
                    if bytes[j] == b'\n' && blank_line_after(bytes, j).is_ok() {
                        break;
                    }
                    if bytes[j] == b'$' && bytes[j + 1] == b'$' {
                        let Some(sj) = span_index(spans, si, j) else {
                            break;
                        };
                        if escaped_before(src, spans, sj, j) {
                            j += 1;
                            continue;
                        }
                        let body = i + 2..j;
                        let whole = i..j + 2;
                        if body_has_text(src, body.clone()) && naive_can_mark(spans, whole, si) {
                            res = Some(Formula {
                                open: i..i + 2,
                                body,
                                close: j..j + 2,
                            });
                        }
                        break;
                    }
                    j += 1;
                }
                res
            } else {
                let mut res = None;
                if src[i + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_whitespace())
                {
                    let mut j = i + 1;
                    while j < bytes.len() {
                        if bytes[j] == b'\n' {
                            break;
                        }
                        if bytes[j] == b'$' {
                            let Some(sj) = span_index(spans, si, j) else {
                                break;
                            };
                            if escaped_before(src, spans, sj, j) {
                                j += 1;
                                continue;
                            }
                            if j + 1 < bytes.len() && bytes[j + 1].is_ascii_digit() {
                                j += 1;
                                continue;
                            }
                            let preceded_by_space = src[..j]
                                .chars()
                                .next_back()
                                .is_some_and(char::is_whitespace);
                            let doubled = j + 1 < bytes.len() && bytes[j + 1] == b'$';
                            if !preceded_by_space
                                && !doubled
                                && j > i + 1
                                && naive_can_mark(spans, i..j + 1, si)
                            {
                                res = Some(Formula {
                                    open: i..i + 1,
                                    body: i + 1..j,
                                    close: j..j + 1,
                                });
                            }
                            break;
                        }
                        j += 1;
                    }
                }
                res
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

    #[test]
    fn fast_find_matches_naive_reference_on_random_inputs() {
        const TOKENS: &[&str] = &[
            "$", "$$", "\\$", "$1", "$a", "a$", " ", "a", "1", "*", "**", "~~", "[", "]", "(u)",
            "`", "\n", "\n\n", "é",
        ];
        let mut seed = 0x51a7_9e3b_c0de_1234u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as usize
        };
        for case in 0..2_000 {
            let len = 4 + (next() % 28);
            let mut src = String::new();
            for _ in 0..len {
                src.push_str(TOKENS[next() % TOKENS.len()]);
            }
            let out = crate::pulldown::gfm_before_math(&src);
            let spans: Vec<Span> = out.map.iter().collect();
            let got = find(&src, &spans);
            let want = naive_find(&src, &spans);
            assert_eq!(got, want, "case {case} mismatch on {src:?}");
        }
    }
}
