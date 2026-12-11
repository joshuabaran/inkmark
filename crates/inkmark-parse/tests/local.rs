//! Rebase + local reparse keep the parse valid after any edit, match a full
//! parse for edits that can't have non-local effects, and the background
//! worker converges to a full parse.

use std::sync::Arc;
use std::time::{Duration, Instant};

use inkmark_buffer::{Document, Edit, EditKind, Selection};
use inkmark_parse::{GfmParser, MarkdownParser, ParseOutput, ParseState, PulldownParser, SpanKind};
use proptest::prelude::*;

const SAMPLE: &str = "# Title *em*\n\nSome **bold** text with `code` and [a link](http://x \"t\").\nSecond line &amp; more.\n\n> quote line\n> - nested *item*\n\n- one\n- two\n\n  continued\n\n```rust\nfn main() {}\n```\n\n    indented code\n\n<div>\nhtml\n</div>\n\n[ref]: /url\n\n---\nLast para\n";

const PIECES: &[&str] = &[
    "a", "é", " ", "\n", "\n\n", "*", "**", "`", "```", "# ", "> ", "- ", "1. ", "[", "](u)", "\\",
    "&amp;", "<b>",
];

fn assert_valid(out: &ParseOutput, doc: &Document) {
    out.map.validate(doc.len()).unwrap();
    let mut prev = 0;
    for b in out.blocks.iter() {
        assert!(
            b.range.end <= doc.len(),
            "block {b:?} past end {}",
            doc.len()
        );
        assert!(
            b.range.start >= prev || b.depth > 0,
            "blocks out of order: {b:?}"
        );
        if b.depth == 0 {
            prev = b.range.start;
        }
    }
}

fn whole(doc: &Document) -> String {
    doc.slice(0..doc.len()).into_owned()
}

fn edit(doc: &mut Document, at: f64, del: usize, insert: &str) -> u64 {
    let before = doc.epoch();
    let text = whole(doc);
    let chars: Vec<usize> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain([text.len()])
        .collect();
    let i = ((chars.len() - 1) as f64 * at) as usize;
    let start = chars[i];
    let end = chars[(i + del).min(chars.len() - 1)];
    doc.apply(
        vec![Edit::replace(start..end, insert)],
        Selection::caret(start),
        Selection::caret(start),
        EditKind::Other,
    )
    .unwrap();
    before
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn any_edit_keeps_the_parse_valid(
        edits in prop::collection::vec((0.0..1.0f64, 0usize..4, prop::sample::select(PIECES)), 1..25)
    ) {
        let mut doc = Document::from_text(SAMPLE);
        let mut out = PulldownParser.parse(SAMPLE);
        for (at, del, insert) in edits {
            let since = edit(&mut doc, at, del, insert);
            prop_assert!(out.catch_up(&PulldownParser, &doc, since));
            assert_valid(&out, &doc);
        }
    }

    #[test]
    fn letters_inside_text_match_a_full_parse(picks in prop::collection::vec((0usize..1000, 0usize..1000), 1..20)) {
        let mut doc = Document::from_text(SAMPLE);
        let mut out = PulldownParser.parse(SAMPLE);
        for (span_pick, offset_pick) in picks {
            // A position strictly inside a plain-text span of a paragraph.
            let candidates: Vec<_> = out.map.iter()
                .filter(|s| s.kind == SpanKind::Text && s.range.len() > 2 && s.style == Default::default())
                .map(|s| s.range.clone())
                .collect();
            let range = &candidates[span_pick % candidates.len()];
            let text = whole(&doc);
            let at = range.start + 1 + offset_pick % (range.len() - 1);
            if !text.is_char_boundary(at) || !text[at..].starts_with(|c: char| c.is_alphabetic()) {
                continue;
            }
            let since = doc.epoch();
            doc.apply(vec![Edit::insert(at, "x")], Selection::caret(at), Selection::caret(at + 1), EditKind::Typing).unwrap();
            prop_assert!(out.catch_up(&PulldownParser, &doc, since));
            prop_assert_eq!(&out, &PulldownParser.parse(&whole(&doc)));
        }
    }
}

#[test]
fn opening_a_fence_is_fixed_by_the_full_parse() {
    // Typing ``` before a paragraph turns everything after it into code: a
    // non-local change the local reparse can't see but the worker fixes.
    let mut doc = Document::from_text("para one\n\npara two\n\npara three\n");
    let mut state = ParseState::new(Arc::new(PulldownParser), &doc, || {});
    settle(&mut state, &doc);
    doc.apply(
        vec![Edit::insert(0, "```\n")],
        Selection::caret(0),
        Selection::caret(4),
        EditKind::Other,
    )
    .unwrap();
    state.update(&doc);
    assert_valid(state.output(), &doc);
    assert!(!state.is_settled());
    settle(&mut state, &doc);
    assert_eq!(state.output(), &PulldownParser.parse(&whole(&doc)));
}

#[test]
fn worker_results_from_older_epochs_are_caught_up() {
    let mut doc = Document::from_text(SAMPLE);
    let mut state = ParseState::new(Arc::new(PulldownParser), &doc, || {});
    settle(&mut state, &doc);
    // Edit, let a parse get requested, then keep editing before it lands.
    edit(&mut doc, 0.3, 0, "**new** ");
    std::thread::sleep(inkmark_parse::DEBOUNCE);
    state.update(&doc);
    for i in 0..10 {
        edit(&mut doc, 0.5, 0, if i % 2 == 0 { "a" } else { "\n" });
        state.update(&doc);
        assert_valid(state.output(), &doc);
    }
    settle(&mut state, &doc);
    assert_eq!(state.output(), &PulldownParser.parse(&whole(&doc)));
}

fn settle(state: &mut ParseState, doc: &Document) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !state.is_settled() {
        assert!(Instant::now() < deadline, "parse never settled");
        state.update(doc);
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Parse costs on ~5 MB. Run with:
/// `cargo test --release -p inkmark-parse --test local -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_parse_5mb() {
    let text = SAMPLE.repeat(5_000_000 / SAMPLE.len());
    let start = Instant::now();
    let mut out = PulldownParser.parse(&text);
    let full = start.elapsed();
    let gfm_text = format!("{text}{}", GFM_SAMPLE.repeat(1000));
    let start = Instant::now();
    let gfm = GfmParser.parse(&gfm_text);
    println!(
        "GFM: {:.1} MB with 1000 tables/task lists: full parse {:.0} ms, {} spans",
        gfm_text.len() as f64 / 1e6,
        start.elapsed().as_secs_f64() * 1000.0,
        gfm.map.span_count()
    );

    let mut doc = Document::from_text(&text);
    let mid = doc.line_to_byte(doc.line_count() / 2);
    let mut times = Vec::new();
    for i in 0..200 {
        let since = doc.epoch();
        let at = mid + i;
        let insert = if i % 40 == 39 { "\n" } else { "x" };
        doc.apply(
            vec![Edit::insert(at, insert)],
            Selection::caret(at),
            Selection::caret(at + 1),
            EditKind::Typing,
        )
        .unwrap();
        let t = Instant::now();
        assert!(out.catch_up(&PulldownParser, &doc, since));
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    println!(
        "{:.1} MB, {} spans, {} blocks: full parse {:.0} ms; per-keystroke catch-up ms p50={:.2} p95={:.2} max={:.2}",
        text.len() as f64 / 1e6,
        out.map.span_count(),
        out.blocks.len(),
        full.as_secs_f64() * 1000.0,
        times[times.len() / 2],
        times[times.len() * 95 / 100],
        times[times.len() - 1],
    );
}

#[test]
fn local_reparse_picks_up_new_syntax_immediately() {
    let text = "intro\n\nhello world\n\nlast\n".repeat(2000);
    let mut doc = Document::from_text(&text);
    let mut out = PulldownParser.parse(&text);
    let at = doc.len() / 2;
    let at = whole(&doc)[at..].find("hello").unwrap() + at;
    let since = doc.epoch();
    doc.apply(
        vec![Edit::insert(at, "**"), Edit::insert(at + 7, "**")],
        Selection::caret(at),
        Selection::caret(at + 9),
        EditKind::Other,
    )
    .unwrap();
    assert!(out.catch_up(&PulldownParser, &doc, since));
    let bold: Vec<_> = out
        .map
        .spans_in(at..at + 9)
        .into_iter()
        .map(|s| {
            (
                s.range,
                s.kind,
                s.style.contains(inkmark_parse::Style::STRONG),
            )
        })
        .collect();
    assert_eq!(
        bold,
        vec![
            (
                at..at + 2,
                SpanKind::Syntax(inkmark_parse::Syntax::Delimiter),
                true
            ),
            (at + 2..at + 7, SpanKind::Text, true),
            (
                at + 7..at + 9,
                SpanKind::Syntax(inkmark_parse::Syntax::Delimiter),
                true
            ),
        ]
    );
    assert_eq!(out, PulldownParser.parse(&whole(&doc)));
}

const GFM_SAMPLE: &str = "| Name | Done |\n|:-----|-----:|\n| one  | ~~no~~ |\n| two  | yes |\n\n- [ ] task www.example.com/a_b_c\n- [x] done, mail me@example.org\n\nPlain https://x.org/y_z and ~~struck~~ text.[^n]\n\n[^n]: A *note*\n    on two lines.\n\n    Second para.\n\nAfter[^n].\n";

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn gfm_edits_keep_the_parse_valid(
        edits in prop::collection::vec((0.0..1.0f64, 0usize..4, prop::sample::select(&["a", "|", "~~", "[ ] ", "- ", "\n", "www.a.com ", "\\\\", "_", "[^n]", "[^", "]: ", "    "][..])), 1..25)
    ) {
        let mut doc = Document::from_text(GFM_SAMPLE);
        let mut out = GfmParser.parse(GFM_SAMPLE);
        for (at, del, insert) in edits {
            let since = edit(&mut doc, at, del, insert);
            prop_assert!(out.catch_up(&GfmParser, &doc, since));
            assert_valid(&out, &doc);
        }
    }
}

#[test]
fn autolinks_survive_underscore_splits() {
    let src = "see www.example.com/a_b_c now\n";
    let out = GfmParser.parse(src);
    let link: String = out
        .map
        .iter()
        .filter(|s| s.style.contains(inkmark_parse::Style::LINK))
        .map(|s| src[s.range].to_owned())
        .collect();
    assert_eq!(link, "www.example.com/a_b_c");
}

/// Holds the worker inside its first parse until released.
struct Gate {
    calls: std::sync::atomic::AtomicUsize,
    entered: std::sync::Mutex<bool>,
    released: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
}

impl MarkdownParser for Gate {
    fn parse(&self, src: &str) -> ParseOutput {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            *self.entered.lock().unwrap() = true;
            self.cv.notify_all();
            let mut released = self.released.lock().unwrap();
            while !*released {
                released = self.cv.wait(released).unwrap();
            }
        }
        GfmParser.parse(src)
    }
}

#[test]
fn a_parse_in_flight_at_reset_is_not_used_for_the_new_document() {
    // Regression for #15.
    let gate = Arc::new(Gate {
        calls: Default::default(),
        entered: std::sync::Mutex::new(false),
        released: std::sync::Mutex::new(false),
        cv: std::sync::Condvar::new(),
    });
    let old = Document::from_text("the old document, still being parsed\n");
    let mut state = ParseState::new(gate.clone(), &old, || {});
    state.update(&old);
    {
        let mut entered = gate.entered.lock().unwrap();
        while !*entered {
            entered = gate.cv.wait(entered).unwrap();
        }
    }
    let new = Document::from_text("# new\n");
    state.reset(&new);
    state.update(&new);
    *gate.released.lock().unwrap() = true;
    gate.cv.notify_all();
    settle(&mut state, &new);
    assert_eq!(state.output().map.len(), new.len());
    assert_eq!(state.output(), &GfmParser.parse("# new\n"));
}

#[test]
fn typing_beside_a_footnote_reference_keeps_it_a_footnote() {
    // The definition is outside the re-parsed paragraph; without it the
    // reference would flicker to plain `[^n]` text on every keystroke.
    let src = "First[^n] para.\n\nOther text.\n\n[^n]: The note.\n";
    let mut doc = Document::from_text(src);
    let mut out = GfmParser.parse(src);
    for (i, ch) in ["a", "b", "c"].into_iter().enumerate() {
        let at = 5 + i;
        let since = doc.epoch();
        doc.apply(
            vec![Edit::insert(at, ch)],
            Selection::caret(at),
            Selection::caret(at + 1),
            EditKind::Typing,
        )
        .unwrap();
        assert!(out.catch_up(&GfmParser, &doc, since));
        assert_valid(&out, &doc);
        assert_eq!(out, GfmParser.parse(&whole(&doc)), "after typing {ch:?}");
    }
    let reference = out
        .map
        .iter()
        .find(|s| s.style.contains(inkmark_parse::Style::FOOTNOTE))
        .expect("still a footnote reference");
    assert_eq!(&whole(&doc)[reference.range], "[^n]");
    assert_eq!(reference.kind, SpanKind::Replaced("[n]".into()));
}

#[test]
fn a_local_reparse_at_the_end_adds_nothing_past_the_document() {
    // The stand-in definitions follow the region; none of their spans or
    // blocks may survive, even when the region ends the file without a
    // newline.
    let src = "[^a]: note\n\nend[^a]";
    let mut doc = Document::from_text(src);
    let mut out = GfmParser.parse(src);
    let since = doc.epoch();
    doc.apply(
        vec![Edit::insert(src.len(), "!")],
        Selection::caret(src.len()),
        Selection::caret(src.len() + 1),
        EditKind::Typing,
    )
    .unwrap();
    assert!(out.catch_up(&GfmParser, &doc, since));
    assert_valid(&out, &doc);
    assert_eq!(out, GfmParser.parse(&whole(&doc)));
}

#[test]
fn deleting_a_definition_stops_it_resolving_at_once() {
    // Before the full parse lands: a local edit that deletes a link or
    // footnote definition drops its label right away.
    let src = "See [x][ref] and a note[^n].\n\n[ref]: /url\n\n[^n]: The note.\n\nEnd.\n";
    let mut doc = Document::from_text(src);
    let mut out = GfmParser.parse(src);
    assert!(out.link_defs.contains_key("ref"));
    assert!(out.footnotes.contains("n"));
    for line in ["[ref]: /url\n", "[^n]: The note.\n"] {
        let at = whole(&doc).find(line).unwrap();
        let since = doc.epoch();
        doc.apply(
            vec![Edit::replace(at..at + line.len(), "")],
            Selection::caret(at),
            Selection::caret(at),
            EditKind::Other,
        )
        .unwrap();
        assert!(out.catch_up(&GfmParser, &doc, since));
        assert_valid(&out, &doc);
    }
    assert!(!out.link_defs.contains_key("ref"), "{:?}", out.link_defs);
    assert!(!out.footnotes.contains("n"), "{:?}", out.footnotes);
    assert!(out.definitions.is_empty(), "{:?}", out.definitions);
    assert_eq!(out, GfmParser.parse(&whole(&doc)));
    // A definition typed back in resolves again.
    let at = doc.len();
    let since = doc.epoch();
    doc.apply(
        vec![Edit::insert(at, "\n[ref]: /other\n")],
        Selection::caret(at),
        Selection::caret(at),
        EditKind::Other,
    )
    .unwrap();
    assert!(out.catch_up(&GfmParser, &doc, since));
    assert_eq!(out.link_defs.get("ref").map(String::as_str), Some("/other"));
    assert_eq!(out, GfmParser.parse(&whole(&doc)));
}

#[test]
fn the_first_definition_of_a_label_wins_through_local_edits() {
    // Review of #33: duplicates far apart, so no reparse region holds both.
    let filler = "Some text.\n\n".repeat(20);
    let src = format!("[x][ref]\n\n[ref]: /first\n\n{filler}[ref]: /second\n");
    let mut doc = Document::from_text(&src);
    let mut out = GfmParser.parse(&src);
    let dest = |out: &ParseOutput| out.link_defs.get("ref").cloned();
    assert_eq!(dest(&out), Some("/first".into()));
    let replace = |doc: &mut Document, out: &mut ParseOutput, from: &str, to: &str| {
        let at = whole(doc).find(from).unwrap();
        let since = doc.epoch();
        doc.apply(
            vec![Edit::replace(at..at + from.len(), to)],
            Selection::caret(at),
            Selection::caret(at),
            EditKind::Other,
        )
        .unwrap();
        assert!(out.catch_up(&GfmParser, doc, since));
        assert_valid(out, doc);
        // Definitions and reference spans both agree with a full parse,
        // including a reference this edit did not touch.
        assert_eq!(
            *out,
            GfmParser.parse(&whole(doc)),
            "after {from:?} -> {to:?}"
        );
    };
    // Editing the later duplicate doesn't take over.
    replace(&mut doc, &mut out, "/second", "/edited");
    assert_eq!(dest(&out), Some("/first".into()));
    // Deleting the first hands the label to the later one.
    replace(&mut doc, &mut out, "[ref]: /first\n", "");
    assert_eq!(dest(&out), Some("/edited".into()));
    // Adding an earlier one takes over again.
    replace(
        &mut doc,
        &mut out,
        "[x][ref]\n",
        "[x][ref]\n\n[ref]: /new\n",
    );
    assert_eq!(dest(&out), Some("/new".into()));
}

fn reference_spans(out: &ParseOutput, doc: &Document, needle: &str) -> Vec<inkmark_parse::Span> {
    let text = whole(doc);
    let at = text
        .find(needle)
        .unwrap_or_else(|| panic!("missing {needle:?}"));
    out.map.spans_in(at..at + needle.len())
}

fn assert_reference(out: &ParseOutput, doc: &Document, needle: &str) {
    let full = GfmParser.parse(&whole(doc));
    assert_eq!(
        reference_spans(out, doc, needle),
        reference_spans(&full, doc, needle),
        "{needle:?}"
    );
}

#[test]
fn deleting_a_far_definition_restyles_the_reference() {
    // Twenty paragraphs sit between the references and the definitions, so
    // the edited block's neighbours do not include the references. catch_up
    // is only the local reparse: no full parse runs.
    let filler = "Some text.\n\n".repeat(20);
    let src = format!(
        "See [x][Ref], ![pic][Ref] and a note[^n].\n\n{filler}[ref]: /url\n\n[^n]: The note.\n"
    );
    let mut doc = Document::from_text(&src);
    let mut out = GfmParser.parse(&src);
    assert!(
        reference_spans(&out, &doc, "[x][Ref]")
            .iter()
            .any(|s| s.style.contains(inkmark_parse::Style::LINK))
    );
    assert!(
        reference_spans(&out, &doc, "[^n]")
            .iter()
            .any(|s| s.style.contains(inkmark_parse::Style::FOOTNOTE))
    );
    assert!(
        reference_spans(&out, &doc, "![pic][Ref]")
            .iter()
            .any(|s| s.style.contains(inkmark_parse::Style::IMAGE))
    );

    for line in ["[ref]: /url\n", "[^n]: The note.\n"] {
        let at = whole(&doc).find(line).unwrap();
        let since = doc.epoch();
        doc.apply(
            vec![Edit::replace(at..at + line.len(), "")],
            Selection::caret(at),
            Selection::caret(at),
            EditKind::Other,
        )
        .unwrap();
        assert!(out.catch_up(&GfmParser, &doc, since));
        assert_valid(&out, &doc);
        assert_eq!(
            out,
            GfmParser.parse(&whole(&doc)),
            "after deleting {line:?}"
        );
    }
    assert!(
        reference_spans(&out, &doc, "[x][Ref]")
            .iter()
            .all(|s| !s.style.contains(inkmark_parse::Style::LINK))
    );
    // No definition remains, so the references are plain text again. An
    // undefined `[^n]` is several text spans, not one replaced footnote.
    let note = reference_spans(&out, &doc, "[^n]");
    assert!(
        note.iter().all(|s| {
            s.kind == SpanKind::Text && !s.style.contains(inkmark_parse::Style::FOOTNOTE)
        }),
        "{note:?}"
    );
    assert!(
        reference_spans(&out, &doc, "![pic][Ref]")
            .iter()
            .all(|s| !s.style.contains(inkmark_parse::Style::IMAGE))
    );
    assert_reference(&out, &doc, "[x][Ref]");
    assert_reference(&out, &doc, "[^n]");
}

#[test]
fn adding_a_far_definition_styles_the_reference() {
    let filler = "Some text.\n\n".repeat(20);
    let src = format!("See [ref] and [^n].\n\n{filler}End.\n");
    let mut doc = Document::from_text(&src);
    let mut out = GfmParser.parse(&src);
    assert!(
        reference_spans(&out, &doc, "[ref]")
            .iter()
            .all(|s| !s.style.contains(inkmark_parse::Style::LINK))
    );
    assert!(
        reference_spans(&out, &doc, "[^n]")
            .iter()
            .all(|s| !s.style.contains(inkmark_parse::Style::FOOTNOTE))
    );

    let at = doc.len();
    let since = doc.epoch();
    doc.apply(
        vec![Edit::insert(at, "\n[ref]: /url\n\n[^n]: The note.\n")],
        Selection::caret(at),
        Selection::caret(at),
        EditKind::Other,
    )
    .unwrap();
    assert!(out.catch_up(&GfmParser, &doc, since));
    assert_valid(&out, &doc);
    assert_eq!(out, GfmParser.parse(&whole(&doc)));
    assert!(
        reference_spans(&out, &doc, "[ref]")
            .iter()
            .any(|s| s.style.contains(inkmark_parse::Style::LINK))
    );
    assert_eq!(
        reference_spans(&out, &doc, "[^n]")
            .iter()
            .find(|s| s.style.contains(inkmark_parse::Style::FOOTNOTE))
            .map(|s| s.kind.clone()),
        Some(SpanKind::Replaced("[n]".into()))
    );
}

#[test]
fn typing_beside_a_link_reference_keeps_it_a_link() {
    // Both definitions are twenty paragraphs away, outside the reparsed
    // block. Each reference in the block has to keep its own stand-in.
    let filler = "Other text.\n\n".repeat(20);
    let src = format!("See [ref] and [other] here.\n\n{filler}[ref]: /url\n\n[other]: /two\n");
    let mut doc = Document::from_text(&src);
    let mut out = GfmParser.parse(&src);
    let at = src.find("See ").unwrap() + "See ".len();
    let since = doc.epoch();
    doc.apply(
        vec![Edit::insert(at, "a")],
        Selection::caret(at),
        Selection::caret(at + 1),
        EditKind::Typing,
    )
    .unwrap();
    assert!(out.catch_up(&GfmParser, &doc, since));
    assert_valid(&out, &doc);
    assert_eq!(out, GfmParser.parse(&whole(&doc)));
    assert!(
        reference_spans(&out, &doc, "[ref]")
            .iter()
            .any(|s| s.style.contains(inkmark_parse::Style::LINK))
    );
    assert!(
        reference_spans(&out, &doc, "[other]")
            .iter()
            .any(|s| s.style.contains(inkmark_parse::Style::LINK))
    );
}

#[test]
fn changing_a_far_destination_keeps_the_reference_a_link() {
    // The URL is not stored on the reference span. Editing it updates
    // where a click goes and leaves the reference's spans alone.
    let filler = "Some text.\n\n".repeat(20);
    let src = format!("See [x][ref].\n\n{filler}[ref]: /url\n");
    let mut doc = Document::from_text(&src);
    let mut out = GfmParser.parse(&src);
    let at = whole(&doc).find("/url").unwrap();
    let since = doc.epoch();
    doc.apply(
        vec![Edit::replace(at..at + "/url".len(), "/other")],
        Selection::caret(at),
        Selection::caret(at),
        EditKind::Other,
    )
    .unwrap();
    assert!(out.catch_up(&GfmParser, &doc, since));
    assert_valid(&out, &doc);
    assert_eq!(out.link_defs.get("ref").map(String::as_str), Some("/other"));
    assert_eq!(out, GfmParser.parse(&whole(&doc)));
    assert!(
        reference_spans(&out, &doc, "[x][ref]")
            .iter()
            .any(|s| s.style.contains(inkmark_parse::Style::LINK))
    );
}

#[test]
fn leaves_from_deep_inside_a_long_table_starts_with_the_table() {
    // Hundreds of rows put the table's own block chunks before its last rows.
    let mut src = String::from("Intro.\n\n| a | b |\n|---|---|\n");
    for i in 0..600 {
        src.push_str(&format!("| {i} | x |\n"));
    }
    src.push_str("\nAfter.\n");
    let out = GfmParser.parse(&src);
    let deep = src.find("| 550 |").unwrap() + 3;
    let first = out.blocks.leaves_from(deep).next().unwrap();
    assert!(
        matches!(first.block.kind, inkmark_parse::BlockKind::Table { .. }),
        "{:?}",
        first.block
    );
    assert!(first.block.range.start < deep && deep < first.block.range.end);
    // The leaf after it is the next paragraph, once.
    let rest: Vec<_> = out.blocks.leaves_from(deep).skip(1).collect();
    assert_eq!(rest.len(), 1, "{rest:?}");
    assert_eq!(&src[rest[0].block.range.clone()], "After.\n");
    // From inside a paragraph, that paragraph comes first as before.
    let intro = out.blocks.leaves_from(2).next().unwrap();
    assert_eq!(&src[intro.block.range.clone()], "Intro.\n");
}

fn assert_matches_full_parse(local: &inkmark_parse::ParseOutput, doc: &Document) {
    assert_valid(local, doc);
    let full = GfmParser.parse(&whole(doc));
    assert_eq!(
        local.blocks,
        full.blocks,
        "blocks diverged for:\n{}",
        whole(doc)
    );
    assert_eq!(
        local.definitions,
        full.definitions,
        "definitions diverged for:\n{}",
        whole(doc)
    );
    assert_eq!(
        local.link_defs,
        full.link_defs,
        "link_defs diverged for:\n{}",
        whole(doc)
    );
    assert_eq!(
        local.footnotes,
        full.footnotes,
        "footnotes diverged for:\n{}",
        whole(doc)
    );
}

#[test]
fn editing_frontmatter_closer_matches_full_parse_with_later_delimiters() {
    let cases = [
        (
            "---\nname: demo\n---\n\n# Title\n\nSetext\n---\n\nAfter\n",
            // Shorten the closing `---` to `--`.
            15..18,
            "--",
        ),
        (
            "---\nname: demo\n---\n\n# Title\n\n---\n\nAfter\n",
            // Delete the closing `---\n` line.
            15..19,
            "",
        ),
        (
            "---\nname: demo\n---\n\n```\ncode\n---\nmore\n```\n\n# T\n",
            // Delete the closing `---\n` so the `---` inside the fence closes it.
            15..19,
            "",
        ),
    ];

    for (src, range, replacement) in cases {
        let mut doc = Document::from_text(src);
        let mut out = GfmParser.parse(src);
        let since = doc.epoch();
        let caret = range.start + replacement.len();
        doc.apply(
            vec![Edit::replace(range.clone(), replacement)],
            Selection::caret(range.start),
            Selection::caret(caret),
            EditKind::Other,
        )
        .unwrap();
        assert!(out.catch_up(&GfmParser, &doc, since));
        assert_matches_full_parse(&out, &doc);
    }
}

#[test]
fn frontmatter_edits_across_document_match_full_parse() {
    let fm_doc = "\
---
name: demo
---

# Hello

- item
  cont

> q
lazy

    code

Setext
---

See [ref] and [^n].

[ref]: /url
[^n]: note
";
    let edits: Vec<(usize, usize, &str)> = vec![
        // Inside frontmatter
        (
            fm_doc.find("demo").unwrap(),
            fm_doc.find("demo").unwrap() + 4,
            "live",
        ),
        // On closer
        (
            fm_doc.find("---\n\n").unwrap(),
            fm_doc.find("---\n\n").unwrap() + 3,
            "...",
        ),
        // Blank line after closer
        (
            fm_doc.find("\n# Hello").unwrap(),
            fm_doc.find("\n# Hello").unwrap(),
            "x",
        ),
        // Indented code
        (
            fm_doc.find("code").unwrap(),
            fm_doc.find("code").unwrap() + 4,
            "rust",
        ),
        // List continuation
        (
            fm_doc.find("cont").unwrap(),
            fm_doc.find("cont").unwrap() + 4,
            "more",
        ),
        // Lazy blockquote line
        (
            fm_doc.find("lazy").unwrap(),
            fm_doc.find("lazy").unwrap() + 4,
            "line",
        ),
        // Setext underline
        (
            fm_doc.find("Setext\n---").unwrap() + 7,
            fm_doc.find("Setext\n---").unwrap() + 10,
            "===",
        ),
        // Byte 0 insert (emoji checks UTF-8 char-boundary safety too)
        (0, 0, "😀"),
    ];
    for (start, end, text) in edits {
        let mut doc = Document::from_text(fm_doc);
        let mut out = GfmParser.parse(fm_doc);
        let since = doc.epoch();
        doc.apply(
            vec![Edit::replace(start..end, text)],
            Selection::caret(start),
            Selection::caret(start + text.len()),
            EditKind::Other,
        )
        .unwrap();
        assert!(out.catch_up(&GfmParser, &doc, since));
        assert_matches_full_parse(&out, &doc);
    }

    // Mid-document `---` in a document without frontmatter stays non-frontmatter.
    let mid = "Intro\n\n---\nkey: val\n---\n\nOutro\n";
    let mut doc = Document::from_text(mid);
    let mut out = GfmParser.parse(mid);
    let since = doc.epoch();
    let at = mid.find("val").unwrap();
    doc.apply(
        vec![Edit::replace(at..at + 3, "new")],
        Selection::caret(at),
        Selection::caret(at + 3),
        EditKind::Other,
    )
    .unwrap();
    assert!(out.catch_up(&GfmParser, &doc, since));
    assert_matches_full_parse(&out, &doc);
    assert!(
        out.blocks
            .iter()
            .all(|b| b.kind != inkmark_parse::BlockKind::Frontmatter)
    );
}

#[test]
fn frontmatter_over_64kib_and_link_def_inside_frontmatter() {
    // A closed frontmatter whose closing newline sits past 64 KiB still parses
    // as Frontmatter rather than a thematic break + giant setext heading.
    let mut big = String::from("---\n");
    while big.len() <= 66_000 {
        big.push_str("key: value-padding-line\n");
    }
    big.push_str("---\n\n# Hi\n");
    let out = GfmParser.parse(&big);
    out.map.validate(big.len()).unwrap();
    let mut top = out.blocks.top_level();
    assert_eq!(
        top.next().unwrap().kind,
        inkmark_parse::BlockKind::Frontmatter
    );
    assert_eq!(
        top.next().unwrap().kind,
        inkmark_parse::BlockKind::Heading(1)
    );

    // A `[ref]: /url` line inside frontmatter is YAML, not a Markdown link def.
    let inside = "---\n[ref]: /inside\n---\n\nSee [ref].\n";
    let out = GfmParser.parse(inside);
    out.map.validate(inside.len()).unwrap();
    assert!(out.definitions.is_empty());
    assert!(out.link_defs.is_empty());

    // A definition outside frontmatter resolves as usual.
    let both = "---\nname: demo\n[ref]: /inside\n---\n\n[ref]: /outside\n\nSee [ref].\n";
    let out = GfmParser.parse(both);
    out.map.validate(both.len()).unwrap();
    assert_eq!(
        out.link_defs.get("ref").map(String::as_str),
        Some("/outside")
    );
}
