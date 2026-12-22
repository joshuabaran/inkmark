//! The heading outline. It lists [`inkmark_parse::headings`] for the open
//! document and reports which one was clicked.

use eframe::egui::{self, FontId, RichText, ScrollArea, Sense, pos2, vec2};
use inkmark_buffer::Document;
use inkmark_parse::{Heading, ParseOutput};
use inkmark_view::theme;

/// Heading rows kept until the active tab or parse revision changes.
#[derive(Default)]
pub(crate) struct Outline {
    rows: Vec<Heading>,
    key: Option<(u64, u64)>,
}

impl Outline {
    /// Rebuilds the rows when `(tab_id, revision)` is not the one they were built from.
    pub(crate) fn refresh(
        &mut self,
        tab_id: u64,
        revision: u64,
        doc: &Document,
        out: &ParseOutput,
    ) {
        if self.key == Some((tab_id, revision)) {
            return;
        }
        self.rows = inkmark_parse::headings(doc, out);
        debug_assert!(self.rows.is_sorted_by_key(|h| h.offset));
        self.key = Some((tab_id, revision));
    }

    pub(crate) fn rows(&self) -> &[Heading] {
        &self.rows
    }

    /// Drops the rows when no document is open.
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        self.key = None;
    }
}

/// Width the outline takes when the window has room for it.
pub const PREFERRED_WIDTH: f32 = 200.0;
/// Narrowest the outline gets before the panes give up more room.
pub const MIN_WIDTH: f32 = 120.0;
/// Widest the outline keeps. A wider drag stops here.
pub const MAX_WIDTH: f32 = 480.0;
/// Gap between the outline and the panes, and between the sidebar and the panes.
pub const GAP: f32 = 4.0;

const PANES_RESERVE: f32 = 240.0;
const ROW_H: f32 = 22.0;
const INDENT: f32 = 12.0;

/// Sidebar width (0 when the sidebar is hidden) and outline width for a
/// window `total` pixels wide. `sidebar_wanted` is already clamped to the
/// sidebar's own min and max. `outline_wanted` is the width the user set,
/// clamped here to 120–480, or `None` when the outline is hidden. The panes
/// keep about 240px while the outline can shrink toward 120, then the
/// sidebar shrinks toward its minimum. The returned outline can be narrower
/// than `outline_wanted`; the caller keeps the wanted width and writes it
/// only when the user drags.
pub(crate) fn column_widths(
    total: f32,
    sidebar_wanted: Option<f32>,
    outline_wanted: Option<f32>,
) -> (f32, f32) {
    let Some(outline_wanted) = outline_wanted else {
        let mut sidebar = sidebar_wanted.unwrap_or(0.0);
        let gaps = if sidebar_wanted.is_some() { GAP } else { 0.0 };
        let panes_room = total - sidebar - gaps;
        if panes_room < PANES_RESERVE && sidebar_wanted.is_some() {
            let need = PANES_RESERVE - panes_room;
            sidebar = (sidebar - need).max(crate::sidebar::MIN_WIDTH);
        }
        return (sidebar.max(0.0), 0.0);
    };
    let mut outline = outline_wanted.clamp(MIN_WIDTH, MAX_WIDTH);
    let mut sidebar = sidebar_wanted.unwrap_or(0.0);
    let gaps = GAP + if sidebar_wanted.is_some() { GAP } else { 0.0 };
    let panes_room = total - sidebar - outline - gaps;
    if panes_room < PANES_RESERVE {
        let need = PANES_RESERVE - panes_room;
        let from_outline = need.min((outline - MIN_WIDTH).max(0.0));
        outline -= from_outline;
        if sidebar_wanted.is_some() {
            sidebar = (sidebar - (need - from_outline)).max(crate::sidebar::MIN_WIDTH);
        }
    }
    let max_outline = (total - gaps - sidebar).max(0.0);
    (sidebar, outline.min(max_outline).max(0.0))
}

/// Index of the last heading whose `offset` is at or before `caret`.
/// Assumes `headings` is ordered by non-decreasing `offset`.
fn current_heading(headings: &[Heading], caret: usize) -> Option<usize> {
    headings
        .partition_point(|h| h.offset <= caret)
        .checked_sub(1)
}

/// Draws the outline and returns the byte offset of a clicked heading.
/// `headings` is the cached list from [`Outline::refresh`], ordered by `offset`.
pub(crate) fn show(ui: &mut egui::Ui, headings: &[Heading], caret: usize) -> Option<usize> {
    let colors = theme::current(ui.ctx());
    ui.painter()
        .rect_filled(ui.max_rect(), 0.0, colors.background);
    ui.add_space(4.0);
    ui.label(RichText::new("Outline").strong().color(colors.text));

    if headings.is_empty() {
        ui.label(RichText::new("No headings").color(colors.hint));
        return None;
    }

    let current = current_heading(headings, caret);
    ui.scope(|ui| {
        // Set before `show_rows` so its row-stride math matches `ROW_H` exactly.
        ui.spacing_mut().item_spacing.y = 0.0;
        let mut clicked = None;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .id_salt("outline")
            .show_rows(ui, ROW_H, headings.len(), |ui, range| {
                for index in range {
                    let heading = &headings[index];
                    if paint_row(ui, heading, current == Some(index), &colors)
                        .is_some_and(|r| r.clicked())
                    {
                        clicked = Some(heading.offset);
                    }
                }
            });
        clicked
    })
    .inner
}

fn paint_row(
    ui: &mut egui::Ui,
    heading: &Heading,
    current: bool,
    colors: &theme::Theme,
) -> Option<egui::Response> {
    let width = ui.available_width();
    if !width.is_finite() {
        return None;
    }
    let (rect, response) = ui.allocate_exact_size(vec2(width.max(0.0), ROW_H), Sense::CLICK);
    if current {
        ui.painter().rect_filled(rect, 0.0, colors.current_row);
    }
    let indent = 8.0 + heading.level.saturating_sub(1) as f32 * INDENT;
    let color = if current { colors.heading } else { colors.text };
    let label = if heading.text.is_empty() {
        "Empty heading"
    } else {
        heading.text.as_str()
    };
    let font = FontId::proportional(13.0);
    let max_width = (rect.width() - indent - 8.0).max(0.0);
    let galley = elide(ui, label, font, color, max_width);
    let pos = pos2(
        rect.left() + indent,
        rect.center().y - galley.size().y * 0.5,
    );
    ui.painter().galley(pos, galley, color);
    Some(response)
}

/// One line, cut with … so a long heading stays inside the outline.
fn elide(
    ui: &egui::Ui,
    text: &str,
    font: FontId,
    color: egui::Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat {
            font_id: font,
            color,
            ..Default::default()
        },
    );
    job.wrap.max_width = max_width.max(0.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    ui.painter().layout_job(job)
}

#[cfg(test)]
mod tests {
    use eframe::egui::{
        Event, MouseWheelUnit, PointerButton, Pos2, RawInput, Rect, Shape, UiBuilder,
    };
    use inkmark_parse::{GfmParser, MarkdownParser};

    use super::*;

    struct PaintedText {
        text: String,
        rect: Rect,
        color: egui::Color32,
    }

    fn collect_shapes(
        shapes: &[egui::epaint::ClippedShape],
        texts: &mut Vec<PaintedText>,
        filled_rects: &mut Vec<(Rect, egui::Color32)>,
    ) {
        fn visit(
            shape: &Shape,
            texts: &mut Vec<PaintedText>,
            filled_rects: &mut Vec<(Rect, egui::Color32)>,
        ) {
            match shape {
                Shape::Text(text) => {
                    let color = text
                        .galley
                        .job
                        .sections
                        .first()
                        .map(|s| s.format.color)
                        .unwrap_or(text.override_text_color.unwrap_or(text.fallback_color));
                    texts.push(PaintedText {
                        text: text.galley.text().to_owned(),
                        rect: text.galley.rect.translate(text.pos.to_vec2()),
                        color,
                    });
                }
                Shape::Rect(rect) if rect.fill != egui::Color32::TRANSPARENT => {
                    filled_rects.push((rect.rect, rect.fill));
                }
                Shape::Vec(children) => {
                    for child in children {
                        visit(child, texts, filled_rects);
                    }
                }
                _ => {}
            }
        }
        for clipped in shapes {
            visit(&clipped.shape, texts, filled_rects);
        }
    }

    fn run_outline_frame(
        ctx: &egui::Context,
        panel_rect: Rect,
        time: &mut f64,
        events: Vec<Event>,
        headings: &[Heading],
        caret: usize,
    ) -> (Option<usize>, Vec<PaintedText>, Vec<(Rect, egui::Color32)>) {
        *time += 1.0 / 60.0;
        let screen_max = pos2(
            if panel_rect.max.x.is_finite() {
                panel_rect.max.x.max(100.0)
            } else {
                800.0
            },
            if panel_rect.max.y.is_finite() {
                panel_rect.max.y.max(100.0)
            } else {
                600.0
            },
        );
        let input = RawInput {
            screen_rect: Some(Rect::from_min_max(Pos2::ZERO, screen_max)),
            time: Some(*time),
            events,
            ..Default::default()
        };
        let mut clicked = None;
        let mut out = ctx.run_ui(input, |ui| {
            clicked = ui
                .scope_builder(UiBuilder::new().max_rect(panel_rect), |ui| {
                    show(ui, headings, caret)
                })
                .inner;
        });
        out.textures_delta.clear();
        let mut texts = Vec::new();
        let mut filled_rects = Vec::new();
        collect_shapes(&out.shapes, &mut texts, &mut filled_rects);
        (clicked, texts, filled_rects)
    }

    fn make_headings(count: usize) -> Vec<Heading> {
        (0..count)
            .map(|i| Heading {
                level: (i % 6) as u8 + 1,
                text: format!("Heading {i}"),
                offset: 10 + i * 50,
            })
            .collect()
    }

    #[test]
    fn refresh_rebuilds_when_tab_id_changes_at_same_revision() {
        let long = Document::from_text("# First\n\nBody text.\n\n## Deep heading\n");
        let short = Document::from_text("# Short\n");
        let long_out = GfmParser.parse(&long.slice(0..long.len()));
        let short_out = GfmParser.parse(&short.slice(0..short.len()));

        let mut outline = Outline::default();
        outline.refresh(1, 2, &long, &long_out);
        assert_eq!(outline.rows().len(), 2);
        assert_eq!(outline.rows()[1].text, "Deep heading");

        // Same parse revision (2), different tab ID (2): must rebuild.
        outline.refresh(2, 2, &short, &short_out);
        assert_eq!(outline.rows().len(), 1);
        assert_eq!(outline.rows()[0].text, "Short");
    }

    #[test]
    fn current_heading_matches_rposition_across_edge_cases() {
        assert_eq!(current_heading(&[], 0), None);
        assert_eq!(current_heading(&[], 100), None);

        let single = vec![Heading {
            level: 1,
            text: "Only".into(),
            offset: 10,
        }];
        assert_eq!(current_heading(&single, 0), None);
        assert_eq!(current_heading(&single, 9), None);
        assert_eq!(current_heading(&single, 10), Some(0));
        assert_eq!(current_heading(&single, 11), Some(0));
        assert_eq!(current_heading(&single, usize::MAX), Some(0));

        let with_dups: Vec<Heading> = [10, 25, 25, 40, 100]
            .into_iter()
            .enumerate()
            .map(|(i, offset)| Heading {
                level: 1,
                text: format!("H{i}"),
                offset,
            })
            .collect();
        for caret in (0..=110).chain([usize::MAX]) {
            let expected = with_dups.iter().rposition(|h| h.offset <= caret);
            assert_eq!(
                current_heading(&with_dups, caret),
                expected,
                "mismatch at caret {caret}"
            );
        }
        assert_eq!(current_heading(&with_dups, 9), None);
        assert_eq!(current_heading(&with_dups, 25), Some(2));
        assert_eq!(current_heading(&with_dups, 100), Some(4));
        assert_eq!(current_heading(&with_dups, 500), Some(4));

        let many = make_headings(2_000);
        for caret in [0, 9, 10, 11, 50_010, 50_035, 10 + 1_999 * 50, usize::MAX] {
            assert_eq!(
                current_heading(&many, caret),
                many.iter().rposition(|h| h.offset <= caret),
                "mismatch for 2000 headings at caret {caret}"
            );
        }
    }

    #[test]
    fn show_virtualizes_rows_keeps_row_stride_clicks_scrolled_row_and_survives_shrink() {
        let headings = make_headings(2_000);
        let ctx = egui::Context::default();
        let panel = Rect::from_min_max(pos2(0.0, 0.0), pos2(220.0, 260.0));
        let mut time = 0.0;

        // First two frames settle scroll area sizing.
        let _ = run_outline_frame(&ctx, panel, &mut time, vec![], &headings, 0);
        let (clicked, texts, _) = run_outline_frame(&ctx, panel, &mut time, vec![], &headings, 0);
        assert_eq!(clicked, None);

        let rows: Vec<&PaintedText> = texts.iter().filter(|t| t.text != "Outline").collect();
        assert!(!rows.is_empty(), "visible rows should be painted");
        assert!(
            rows.len() <= 16,
            "offscreen rows must not be laid out or painted; got {} rows",
            rows.len()
        );
        assert!(rows.iter().any(|t| t.text == "Heading 0"));
        assert!(!rows.iter().any(|t| t.text == "Heading 500"));
        assert!(!rows.iter().any(|t| t.text == "Heading 1999"));
        for pair in rows.windows(2) {
            let dy = pair[1].rect.center().y - pair[0].rect.center().y;
            assert!(
                (dy - ROW_H).abs() < 0.01,
                "expected exact ROW_H ({ROW_H}) stride, got {dy} between {} and {}",
                pair[0].text,
                pair[1].text
            );
        }

        // Scroll down by 500 rows with the pointer inside the outline viewport.
        let hover = pos2(100.0, 140.0);
        let _ = run_outline_frame(
            &ctx,
            panel,
            &mut time,
            vec![Event::PointerMoved(hover)],
            &headings,
            headings[500].offset,
        );
        let _ = run_outline_frame(
            &ctx,
            panel,
            &mut time,
            vec![
                Event::PointerMoved(hover),
                Event::MouseWheel {
                    unit: MouseWheelUnit::Point,
                    delta: vec2(0.0, -500.0 * ROW_H),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Trackpad,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &headings,
            headings[500].offset,
        );
        let mut scrolled_texts = Vec::new();
        let mut scrolled_rects = Vec::new();
        for _ in 0..30 {
            let (_, texts, rects) = run_outline_frame(
                &ctx,
                panel,
                &mut time,
                vec![Event::PointerMoved(hover)],
                &headings,
                headings[500].offset,
            );
            scrolled_texts = texts;
            scrolled_rects = rects;
        }
        let scrolled_rows: Vec<&PaintedText> = scrolled_texts
            .iter()
            .filter(|t| t.text != "Outline")
            .collect();
        assert!(
            scrolled_rows.len() <= 16,
            "scrolled frame painted too many rows: {}",
            scrolled_rows.len()
        );
        assert!(!scrolled_rows.iter().any(|t| t.text == "Heading 0"));
        let target = scrolled_rows
            .iter()
            .find(|t| t.text == "Heading 500")
            .unwrap_or_else(|| {
                let labels: Vec<&str> = scrolled_rows.iter().map(|t| t.text.as_str()).collect();
                panic!("Heading 500 should be visible after scrolling 500 rows; got {labels:?}");
            });
        for pair in scrolled_rows.windows(2) {
            let dy = pair[1].rect.center().y - pair[0].rect.center().y;
            assert!(
                (dy - ROW_H).abs() < 0.01,
                "row stride drifted after scroll: {dy}"
            );
        }

        // Current-row highlight lands on Heading 500.
        let colors = theme::current(&ctx);
        let highlights: Vec<Rect> = scrolled_rects
            .iter()
            .filter(|(_, fill)| *fill == colors.current_row)
            .map(|(r, _)| *r)
            .collect();
        assert_eq!(highlights.len(), 1);
        assert!((highlights[0].center().y - target.rect.center().y).abs() < 1.0);
        assert_eq!(target.color, colors.heading);

        // Clicking Heading 500 returns its exact byte offset.
        let click_pos = pos2(100.0, target.rect.center().y);
        let _ = run_outline_frame(
            &ctx,
            panel,
            &mut time,
            vec![
                Event::PointerMoved(click_pos),
                Event::PointerButton {
                    pos: click_pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &headings,
            headings[500].offset,
        );
        let (clicked, _, _) = run_outline_frame(
            &ctx,
            panel,
            &mut time,
            vec![
                Event::PointerMoved(click_pos),
                Event::PointerButton {
                    pos: click_pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &headings,
            headings[500].offset,
        );
        assert_eq!(clicked, Some(headings[500].offset));

        // Scroll all the way to the bottom: last row must be visible and unclipped.
        let _ = run_outline_frame(
            &ctx,
            panel,
            &mut time,
            vec![
                Event::PointerMoved(hover),
                Event::MouseWheel {
                    unit: MouseWheelUnit::Point,
                    delta: vec2(0.0, -2_000.0 * ROW_H),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Trackpad,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &headings,
            headings[1_999].offset,
        );
        let mut bottom_texts = Vec::new();
        for _ in 0..30 {
            let (_, texts, _) = run_outline_frame(
                &ctx,
                panel,
                &mut time,
                vec![Event::PointerMoved(hover)],
                &headings,
                headings[1_999].offset,
            );
            bottom_texts = texts;
        }
        let last_row = bottom_texts
            .iter()
            .find(|t| t.text == "Heading 1999")
            .unwrap_or_else(|| {
                let labels: Vec<&str> = bottom_texts.iter().map(|t| t.text.as_str()).collect();
                panic!("last heading must be visible at bottom; got {labels:?}");
            });
        assert!(
            last_row.rect.bottom() <= panel.bottom() + 1.0,
            "last heading was clipped below viewport: {:?} vs {:?}",
            last_row.rect,
            panel
        );

        // Shrink the heading list dramatically while scrolled to the bottom.
        let short = make_headings(3);
        let _ = run_outline_frame(&ctx, panel, &mut time, vec![], &short, 10);
        let (_, shrunk_texts, _) = run_outline_frame(&ctx, panel, &mut time, vec![], &short, 10);
        let shrunk_rows: Vec<&str> = shrunk_texts
            .iter()
            .filter(|t| t.text != "Outline")
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(shrunk_rows, vec!["Heading 0", "Heading 1", "Heading 2"]);
    }

    #[test]
    fn show_preserves_empty_state_indent_elision_empty_label_and_highlight() {
        let ctx = egui::Context::default();
        let panel = Rect::from_min_max(pos2(0.0, 0.0), pos2(160.0, 220.0));
        let mut time = 0.0;

        // Empty list shows "No headings".
        let (clicked, empty_texts, _) = run_outline_frame(&ctx, panel, &mut time, vec![], &[], 0);
        assert_eq!(clicked, None);
        assert!(empty_texts.iter().any(|t| t.text == "No headings"));

        let headings = vec![
            Heading {
                level: 1,
                text: "Top".into(),
                offset: 10,
            },
            Heading {
                level: 2,
                text: "Child".into(),
                offset: 30,
            },
            Heading {
                level: 3,
                text: String::new(),
                offset: 60,
            },
            Heading {
                level: 1,
                text: "A very long heading title that should elide inside the narrow panel".into(),
                offset: 90,
            },
        ];

        // Caret before first heading: no row highlighted.
        let (_, _, rects_before) = run_outline_frame(&ctx, panel, &mut time, vec![], &headings, 5);
        let colors = theme::current(&ctx);
        assert!(
            !rects_before
                .iter()
                .any(|(_, fill)| *fill == colors.current_row),
            "caret before first heading should highlight nothing"
        );

        // Caret at second heading: highlighted, indented, empty label & elision intact.
        let (_, texts, rects) = run_outline_frame(&ctx, panel, &mut time, vec![], &headings, 30);
        let top = texts.iter().find(|t| t.text == "Top").expect("Top");
        let child = texts.iter().find(|t| t.text == "Child").expect("Child");
        let empty = texts
            .iter()
            .find(|t| t.text == "Empty heading")
            .expect("Empty heading");
        assert!(
            ((child.rect.left() - top.rect.left()) - INDENT).abs() < 0.5,
            "level 2 indent mismatch: {} vs {}",
            child.rect.left(),
            top.rect.left()
        );
        assert!(
            ((empty.rect.left() - child.rect.left()) - INDENT).abs() < 0.5,
            "level 3 indent mismatch: {} vs {}",
            empty.rect.left(),
            child.rect.left()
        );
        assert_eq!(top.color, colors.text);
        assert_eq!(child.color, colors.heading);

        let highlight_count = rects
            .iter()
            .filter(|(_, fill)| *fill == colors.current_row)
            .count();
        assert_eq!(highlight_count, 1);

        let elided = texts
            .iter()
            .find(|t| t.text.starts_with("A very long"))
            .expect("elided heading");
        assert!(
            elided.rect.right() <= panel.right() + 1.0 && elided.rect.height() < ROW_H,
            "elided heading must stay single-line inside panel: {:?}",
            elided.rect
        );

        // Caret after last heading highlights the last heading.
        let (_, texts_after, rects_after) =
            run_outline_frame(&ctx, panel, &mut time, vec![], &headings, 500);
        let last_after = texts_after
            .iter()
            .find(|t| t.text.starts_with("A very long"))
            .expect("last heading");
        assert_eq!(last_after.color, colors.heading);
        let after_highlights: Vec<Rect> = rects_after
            .iter()
            .filter(|(_, fill)| *fill == colors.current_row)
            .map(|(r, _)| *r)
            .collect();
        assert_eq!(after_highlights.len(), 1);
        assert!((after_highlights[0].center().y - last_after.rect.center().y).abs() < 1.0);
    }

    #[test]
    fn show_handles_zero_and_infinite_width() {
        let headings = make_headings(5);
        let ctx = egui::Context::default();
        let mut time = 0.0;

        let zero = Rect::from_min_max(pos2(0.0, 0.0), pos2(0.0, 200.0));
        let (clicked, _, _) = run_outline_frame(&ctx, zero, &mut time, vec![], &headings, 10);
        assert_eq!(clicked, None);

        let infinite = Rect::from_min_max(pos2(0.0, 0.0), pos2(f32::INFINITY, 200.0));
        let (clicked, texts, _) =
            run_outline_frame(&ctx, infinite, &mut time, vec![], &headings, 10);
        assert_eq!(clicked, None);
        assert!(
            !texts.iter().any(|t| t.text.starts_with("Heading ")),
            "infinite width must skip painting rows"
        );
    }
}
