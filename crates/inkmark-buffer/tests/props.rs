//! Property tests: the rope document agrees with a plain `String`, and undo/redo
//! always round-trip.

use std::time::{Duration, Instant};

use inkmark_buffer::{Document, Edit, EditKind, LineKind, Selection, diff_str};
use proptest::prelude::*;

const ALPHABET: &[&str] = &["a", "b", " ", "\n", "é", "日", "🦀", "*", "#"];

fn text(max: usize) -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(ALPHABET), 0..max).prop_map(|v| v.concat())
}

#[derive(Clone, Debug)]
enum Op {
    /// Replace chars `[a, a+len)` (as fractions of the char count) with text.
    Replace {
        at: f64,
        len: f64,
        insert: String,
        kind: u8,
        gap_ms: u64,
    },
    Undo,
    Redo,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => (0.0..=1.0, 0.0..0.3, text(6), 0u8..3, 0u64..600).prop_map(|(at, len, insert, kind, gap_ms)| {
            Op::Replace { at, len, insert, kind, gap_ms }
        }),
        2 => Just(Op::Undo),
        1 => Just(Op::Redo),
    ]
}

/// Byte offset of the char at `frac` of the way through `s`.
fn char_offset(s: &str, frac: f64) -> usize {
    let chars = s.chars().count();
    let index = ((chars as f64) * frac).floor() as usize;
    s.char_indices().nth(index).map_or(s.len(), |(i, _)| i)
}

fn whole(doc: &Document) -> String {
    doc.slice(0..doc.len()).into_owned()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn edits_match_a_string_model(initial in text(40), ops in prop::collection::vec(op(), 0..40)) {
        let mut doc = Document::from_text(&initial);
        let mut model = initial.clone();
        for op in ops {
            if let Op::Replace { at, len, insert, .. } = op {
                let start = char_offset(&model, at);
                let end = char_offset(&model, (at + len).min(1.0)).max(start);
                doc.apply(
                    vec![Edit::replace(start..end, insert.clone())],
                    Selection::caret(start),
                    Selection::caret(start + insert.len()),
                    EditKind::Other,
                ).unwrap();
                model.replace_range(start..end, &insert);
            }
            prop_assert_eq!(whole(&doc), model.as_str());
        }
        // Line indexing agrees with splitting on '\n'.
        let lines: Vec<&str> = model.split('\n').collect();
        prop_assert_eq!(doc.line_count(), lines.len());
        for (i, line) in lines.iter().enumerate() {
            prop_assert_eq!(&doc.slice(doc.line_range(i)), line);
        }
    }

    #[test]
    fn undo_all_restores_and_redo_all_replays(initial in text(40), ops in prop::collection::vec(op(), 0..60)) {
        let mut doc = Document::from_text(&initial);
        let mut now = Instant::now();
        for op in ops {
            match op {
                Op::Replace { at, len, insert, kind, gap_ms } => {
                    let current = whole(&doc);
                    let start = char_offset(&current, at);
                    let end = char_offset(&current, (at + len).min(1.0)).max(start);
                    let kind = [EditKind::Typing, EditKind::Deleting, EditKind::Other][kind as usize];
                    now += Duration::from_millis(gap_ms);
                    doc.apply_at(
                        vec![Edit::replace(start..end, insert.clone())],
                        Selection::caret(start),
                        Selection::caret(start + insert.len()),
                        kind,
                        now,
                    ).unwrap();
                }
                Op::Undo => { doc.undo(); }
                Op::Redo => { doc.redo(); }
            }
        }
        let latest = whole(&doc);
        let mut steps = 0;
        while doc.undo().is_some() {
            steps += 1;
        }
        prop_assert_eq!(whole(&doc), initial.as_str());
        prop_assert!(!doc.is_dirty());
        // Steps undone before `latest` sit below these on the redo stack, so
        // exactly `steps` redos land back on `latest`.
        for _ in 0..steps {
            prop_assert!(doc.redo().is_some());
        }
        prop_assert_eq!(whole(&doc), latest);
    }

    #[test]
    fn diff_invariants_and_lcs_optimality(
        old_lines in prop::collection::vec(prop::sample::select(&["a", "b", "c", "d", "e", ""]), 0..30),
        new_lines in prop::collection::vec(prop::sample::select(&["a", "b", "c", "d", "e", ""]), 0..30),
        old_trailing_nl in any::<bool>(),
        new_trailing_nl in any::<bool>(),
    ) {
        let join = |lines: &[&str], nl: bool| -> String {
            if lines.is_empty() {
                String::new()
            } else {
                let mut s = lines.join("\n");
                if nl {
                    s.push('\n');
                }
                s
            }
        };
        let old_str = join(&old_lines, old_trailing_nl);
        let new_str = join(&new_lines, new_trailing_nl);
        let old_logical: Vec<&str> = old_str.lines().collect();
        let new_logical: Vec<&str> = new_str.lines().collect();

        let changes = diff_str(&old_str, &new_str);

        // Strictly ascending line numbers and no empty marks stored.
        for pair in changes.as_slice().windows(2) {
            prop_assert!(pair[0].line < pair[1].line);
        }
        for m in changes.as_slice() {
            prop_assert!(!m.mark.is_empty());
        }

        if old_logical == new_logical {
            prop_assert!(changes.is_empty());
        } else {
            prop_assert!(!changes.is_empty());
        }

        if new_logical.is_empty() {
            if old_logical.is_empty() {
                prop_assert!(changes.is_empty());
            } else {
                prop_assert_eq!(changes.len(), 1);
                prop_assert_eq!(changes.as_slice()[0].line, 0);
                prop_assert!(changes.as_slice()[0].mark.deleted_above);
                prop_assert!(changes.as_slice()[0].mark.kind.is_none());
                prop_assert!(!changes.as_slice()[0].mark.deleted_below);
            }
        } else {
            for m in changes.as_slice() {
                prop_assert!(m.line < new_logical.len());
            }

            // Reference O(N*M) LCS length: Myers finds a shortest edit script,
            // so the number of lines in `new` with `kind == None` equals LCS.
            let n = old_logical.len();
            let m = new_logical.len();
            let mut dp = vec![vec![0usize; m + 1]; n + 1];
            for i in (0..n).rev() {
                for j in (0..m).rev() {
                    dp[i][j] = if old_logical[i] == new_logical[j] {
                        dp[i + 1][j + 1] + 1
                    } else {
                        dp[i + 1][j].max(dp[i][j + 1])
                    };
                }
            }
            let lcs = dp[0][0];
            let unchanged_in_new = (0..m)
                .filter(|&line| changes.mark(line).kind.is_none())
                .count();
            prop_assert_eq!(unchanged_in_new, lcs);

            // summarize_range matches boundary deletions and all-added rule.
            let summary = changes.summarize_range(0..=m - 1);
            prop_assert_eq!(summary.deleted_above, changes.mark(0).deleted_above);
            prop_assert_eq!(summary.deleted_below, changes.mark(m - 1).deleted_below);
            let all_added = (0..m).all(|l| changes.mark(l).kind == Some(LineKind::Added));
            if all_added {
                prop_assert_eq!(summary.kind, Some(LineKind::Added));
            }
        }
    }
}
