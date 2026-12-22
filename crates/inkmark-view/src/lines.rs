//! Per-source-line heights and the scroll anchor, kept in step with the
//! document. Both panes index by source line, which makes scroll sync a
//! matter of sharing a line number.

use egui::{Id, Painter, Rect, Response, Sense, Ui, pos2, vec2};
use inkmark_buffer::{Change, Document};
use inkmark_minimap::Minimap;
use inkmark_text::{HeightCache, ScrollAnchor};

use crate::theme::Theme;

pub(crate) const SCROLLBAR_WIDTH: f32 = 10.0;

/// Lines re-estimated per frame after a layout invalidation, so width or zoom
/// changes stay O(measured) on the invalidation frame and converge estimates
/// lazily without stalling any frame. Off-screen scrollbar and minimap totals
/// are approximate while [`LineIndex::converging`] is `true`.
const REESTIMATE_CHUNK: usize = 512;

/// A scroll position both panes understand: `frac` of the way through
/// source line `line`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScrollPos {
    pub line: usize,
    pub frac: f32,
}

pub(crate) enum Synced {
    Unchanged,
    /// Changes since the last sync, in order (for mapping selections).
    Changed(Vec<Change>),
    /// Heights were rebuilt from scratch; offsets can't be mapped.
    Rebuilt,
}

pub(crate) struct LineIndex {
    pub heights: HeightCache,
    pub anchor: ScrollAnchor,
    /// Epoch the anchor (and the caller's selection) were last mapped to.
    synced_epoch: Option<u64>,
    /// Heights must be re-estimated (layout changed), but edits since
    /// `synced_epoch` still need mapping first.
    heights_stale: bool,
    /// Next line whose remembered estimate still reflects a previous layout.
    reestimate_from: Option<usize>,
    /// Points of a discrete notch already applied. Later frames still emit
    /// egui's smoothed slices of that same notch; those are skipped.
    wheel_credit: f32,
}

impl LineIndex {
    pub fn new() -> Self {
        Self {
            heights: HeightCache::new([]),
            anchor: ScrollAnchor::default(),
            synced_epoch: None,
            heights_stale: true,
            reestimate_from: None,
            wheel_credit: 0.0,
        }
    }

    /// Re-estimate every height on the next sync (e.g. the font or width
    /// changed). Edits made since the last sync are still mapped.
    pub fn invalidate(&mut self) {
        self.heights_stale = true;
    }

    /// Whether off-screen line estimates are still converging after a layout
    /// invalidation. Panes request a repaint while this is `true` so
    /// convergence finishes even when the window is otherwise idle.
    pub fn converging(&self) -> bool {
        self.reestimate_from.is_some()
    }

    /// Whether the heights were last synced to `doc` as it is now, so they
    /// still describe its lines (a stale mark aside).
    pub fn synced_to(&self, doc: &Document) -> bool {
        self.synced_epoch == Some(doc.epoch())
    }

    /// Whether any document has been synced since creation or `reset`.
    pub fn has_synced(&self) -> bool {
        self.synced_epoch.is_some()
    }

    /// Forget the document entirely.
    pub fn reset(&mut self) {
        self.synced_epoch = None;
        self.heights_stale = true;
        self.reestimate_from = None;
        self.anchor = ScrollAnchor::default();
    }

    /// Brings heights and the anchor up to date with `doc`. `estimate`
    /// guesses a line's height from its length in chars.
    pub fn sync(&mut self, doc: &Document, estimate: impl Fn(usize) -> f32) -> Synced {
        let changes: Option<Vec<Change>> = match self.synced_epoch {
            Some(since) if since == doc.epoch() => Some(Vec::new()),
            Some(since) => doc.log().changes_since(since).map(|c| c.copied().collect()),
            None => None,
        };
        let Some(changes) = changes else {
            return self.rebuild(doc, estimate, Vec::new());
        };
        for c in &changes {
            let lines = c.lines;
            let old = lines.start..lines.start + lines.removed + 1;
            if old.end > self.heights.len() {
                return self.rebuild(doc, estimate, Vec::new());
            }
            // Estimates only; real heights arrive when the lines are drawn.
            let estimates: Vec<f32> = (lines.start..lines.start + lines.inserted + 1)
                .map(|l| {
                    let chars = if l < doc.line_count() {
                        doc.rope().line(l).len_chars()
                    } else {
                        0
                    };
                    estimate(chars)
                })
                .collect();
            self.heights.splice(old, estimates.into_iter());
            self.shift_anchor(c);
            self.shift_reestimate(c);
        }
        if self.heights.len() != doc.line_count() {
            return self.rebuild(doc, estimate, Vec::new());
        }
        if self.heights_stale {
            self.heights.clear_measured();
            self.anchor.line = self.anchor.line.min(self.heights.len().saturating_sub(1));
            self.synced_epoch = Some(doc.epoch());
            self.heights_stale = false;
            self.reestimate_from = (!self.heights.is_empty()).then_some(0);
            return if changes.is_empty() {
                Synced::Rebuilt
            } else {
                Synced::Changed(changes)
            };
        }
        if let Some(start) = self.reestimate_from {
            let len = doc.line_count().min(self.heights.len());
            let end = (start + REESTIMATE_CHUNK).min(len).max(start);
            for (offset, line) in doc.rope().lines_at(start).take(end - start).enumerate() {
                self.heights
                    .set_estimate(start + offset, estimate(line.len_chars()));
            }
            self.reestimate_from = (end < len).then_some(end);
        }
        if changes.is_empty() {
            return Synced::Unchanged;
        }
        self.synced_epoch = Some(doc.epoch());
        Synced::Changed(changes)
    }

    /// Moves the lazy re-estimation cursor through one edit's line changes.
    fn shift_reestimate(&mut self, c: &Change) {
        let Some(cursor) = &mut self.reestimate_from else {
            return;
        };
        let lines = c.lines;
        if *cursor > lines.start {
            if *cursor <= lines.start + lines.removed {
                *cursor = lines.start;
            } else {
                *cursor = *cursor - lines.removed + lines.inserted;
            }
        }
    }

    /// Moves the anchor through one edit's line changes.
    fn shift_anchor(&mut self, c: &Change) {
        let lines = c.lines;
        if self.anchor.line > lines.start {
            if self.anchor.line <= lines.start + lines.removed {
                self.anchor = ScrollAnchor {
                    line: lines.start,
                    offset: 0.0,
                };
            } else {
                self.anchor.line = self.anchor.line - lines.removed + lines.inserted;
            }
        }
    }

    /// Wheel (when `hovered`) and scrollbar input for a pane whose
    /// scrollbar is `bar`. Returns whether it scrolled.
    pub fn scroll_input(&mut self, ui: &Ui, id: Id, hovered: bool, bar: Rect) -> bool {
        let viewport = bar.height();
        let mut scrolled = false;
        let bar_response = ui.interact(bar, id.with("scrollbar"), Sense::click_and_drag());
        keep_focus(ui, id, &bar_response);
        if (bar_response.dragged() || bar_response.clicked())
            && let Some(pos) = bar_response.interact_pointer_pos()
        {
            let frac = ((pos.y - bar.top()) / bar.height()).clamp(0.0, 1.0);
            let target = f64::from(frac) * self.heights.total() - f64::from(viewport) / 2.0;
            self.anchor = self.heights.line_at(target.max(0.0));
            self.anchor = self.heights.scroll_by(self.anchor, 0.0, viewport);
            scrolled = true;
        }
        let wheel = if hovered || bar_response.hovered() {
            self.wheel_y(ui)
        } else {
            0.0
        };
        if wheel != 0.0 {
            self.anchor = self.heights.scroll_by(self.anchor, -wheel, viewport);
            scrolled = true;
        }
        scrolled
    }

    /// Vertical wheel delta for this frame, in the same sign as
    /// `smooth_scroll_delta` (positive moves content down).
    ///
    /// A mouse notch arrives as one line unit and, on Wayland, a following
    /// end phase. egui smooths the line unit over later frames, then the
    /// end phase drops whatever is left, so a notch only moved one slice.
    /// The whole notch is applied on the event frame. Slices of that same
    /// notch are ignored. Trackpad points, which are already smooth, pass
    /// through.
    pub fn wheel_y(&mut self, ui: &Ui) -> f32 {
        let (notches, smooth) = ui.input(|input| {
            let notches = input
                .events
                .iter()
                .map(|event| match event {
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Line,
                        delta,
                        phase: egui::TouchPhase::Move,
                        modifiers,
                        ..
                    } if !modifiers.command && !modifiers.ctrl => delta.y,
                    _ => 0.0,
                })
                .sum::<f32>();
            (notches, input.smooth_scroll_delta.y)
        });
        // A wheel stop arrives as a zero point delta. It carries no movement,
        // and applying the smoothed tail of the notch here scrolls backward.
        let zero_stop = notches == 0.0
            && ui.input(|input| {
                input.events.iter().any(|event| {
                    matches!(
                        event,
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta,
                            phase: egui::TouchPhase::Move,
                            modifiers,
                            ..
                        } if !modifiers.command && !modifiers.ctrl && delta.length_sq() < 1e-6
                    )
                })
            });
        if zero_stop {
            return 0.0;
        }
        if notches == 0.0 && smooth == 0.0 {
            self.wheel_credit = 0.0;
            return 0.0;
        }
        let mut delta = 0.0;
        if notches != 0.0 {
            let speed = ui
                .ctx()
                .options(|options| options.input_options.line_scroll_speed);
            let full = notches * speed;
            delta += full;
            self.wheel_credit = (self.wheel_credit + full.abs() - smooth.abs()).max(0.0);
        } else if self.wheel_credit > 0.0 {
            self.wheel_credit = (self.wheel_credit - smooth.abs()).max(0.0);
        } else {
            delta += smooth;
        }
        delta
    }

    /// The minimap for this pane at `rect`, as of this frame's scroll position.
    pub fn minimap(&self, rect: Rect, viewport: f32) -> Minimap {
        Minimap::new(
            rect,
            self.heights.total(),
            viewport,
            self.heights.anchor_y(self.anchor),
        )
    }

    /// Click outside the preview box jumps, centred on the click. A press on
    /// the box grabs it, and a drag keeps the box under the pointer.
    /// Returns (scrolled, hovered).
    pub fn minimap_input(&mut self, ui: &Ui, id: Id, rect: Rect, viewport: f32) -> (bool, bool) {
        let response = ui.interact(rect, id.with("minimap"), Sense::click_and_drag());
        keep_focus(ui, id, &response);
        let m = self.minimap(rect, viewport);
        let target = minimap_target(ui, response.id, &m, &response);
        if let Some(top) = target {
            self.anchor = self.heights.line_at(top);
        }
        (target.is_some(), response.hovered())
    }

    pub fn paint_scrollbar(&self, painter: &Painter, bar: Rect, theme: &Theme) {
        painter.rect_filled(bar, 0.0, theme.scroll_track);
        let total = self.heights.total().max(1.0) as f32;
        let viewport = bar.height();
        if total <= viewport {
            return;
        }
        let height = (viewport / total * bar.height()).max(24.0);
        let top = self.heights.anchor_y(self.anchor) as f32 / (total - viewport)
            * (bar.height() - height);
        let thumb = Rect::from_min_size(
            pos2(bar.left() + 2.0, bar.top() + top),
            vec2(SCROLLBAR_WIDTH - 4.0, height),
        );
        painter.rect_filled(thumb, 3.0, theme.scroll_thumb);
    }

    /// Re-estimates every height. `changes` (already applied to the anchor)
    /// are passed on so callers can still map their selection.
    fn rebuild(
        &mut self,
        doc: &Document,
        estimate: impl Fn(usize) -> f32,
        changes: Vec<Change>,
    ) -> Synced {
        self.heights
            .reset_estimates(doc.rope().lines().map(|l| estimate(l.len_chars())));
        self.anchor.line = self.anchor.line.min(self.heights.len().saturating_sub(1));
        self.synced_epoch = Some(doc.epoch());
        self.heights_stale = false;
        self.reestimate_from = None;
        if changes.is_empty() {
            Synced::Rebuilt
        } else {
            Synced::Changed(changes)
        }
    }
}

/// Keys a focused pane keeps for itself: Tab and the arrows edit its text
/// rather than move egui's focus to the next widget. Escape isn't kept.
const PANE_KEYS: egui::EventFilter = egui::EventFilter {
    tab: true,
    horizontal_arrows: true,
    vertical_arrows: true,
    escape: false,
};

/// Keeps Tab and the arrows in the pane `id` while it has focus (see
/// `PANE_KEYS`). egui reads the lock when a frame begins, so it has to be
/// in place by the end of each frame, after anything that requests focus:
/// a request starts the focus over, unlocked.
pub(crate) fn lock_focus(ui: &Ui, id: Id) {
    lock_focus_ctx(ui.ctx(), id);
}

/// Same lock as [`lock_focus`], for a request made after the pane has
/// already drawn. A modal under the pointer makes `interact` surrender
/// focus, so the overlay asks again once the panes have run.
pub(crate) fn lock_focus_ctx(ctx: &egui::Context, id: Id) {
    ctx.memory_mut(|m| m.set_focus_lock_filter(id, PANE_KEYS));
}

/// Where a minimap press or drag should put the pane's top.
///
/// A press on the preview box records how far the pointer sits below the
/// box and does not scroll. A press elsewhere jumps, centred on the click,
/// and the drag that follows keeps the pointer on the box that jump made.
/// The offset lives on the minimap widget until the button comes up.
pub(crate) fn minimap_target(ui: &Ui, id: Id, map: &Minimap, response: &Response) -> Option<f64> {
    let pressed = response.is_pointer_button_down_on() && ui.input(|i| i.pointer.primary_pressed());
    let target = match response.interact_pointer_pos() {
        Some(p) if map.in_unpainted_column(p.y) => None,
        Some(p) if pressed => {
            let preview = map.viewport_rect();
            let on_box = p.y >= preview.top() && p.y <= preview.bottom();
            let (top, offset) = if on_box {
                (None, map.grab(p.y))
            } else {
                let top = map.jump_target(p.y);
                (Some(top), map.grab_after_jump(p.y))
            };
            ui.data_mut(|data| data.insert_temp(id, offset));
            top
        }
        Some(p) if response.dragged() => {
            let offset = ui
                .data(|data| data.get_temp::<f32>(id))
                .unwrap_or_else(|| map.grab(p.y));
            Some(map.drag_to(p.y, offset))
        }
        _ => None,
    };
    // A release can come without a pointer position. Drop the grab either way.
    if response.drag_stopped() {
        ui.data_mut(|data| {
            data.remove_temp::<f32>(id);
        });
    }
    target
}

/// Clicking a pane's scrollbar or minimap keeps (or gives) keyboard focus to
/// the pane's text, so typing carries on where the caret is.
pub(crate) fn keep_focus(ui: &Ui, id: Id, response: &egui::Response) {
    // egui drops focus on a click (the release) outside the focused widget,
    // so reclaim it on press, click and drag end alike. The request clears
    // the pane's key lock, so lock it again: otherwise the next arrow key
    // moves focus to the nearest widget that way (the minimap, say) and
    // typing after it is lost.
    if response.is_pointer_button_down_on() || response.clicked() || response.drag_stopped() {
        ui.memory_mut(|m| m.request_focus(id));
        lock_focus(ui, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_wheel(
        ctx: &egui::Context,
        lines: &mut LineIndex,
        time: f64,
        events: Vec<egui::Event>,
    ) -> f32 {
        let mut delta = 0.0;
        let mut out = ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                delta = lines.wheel_y(ui);
            },
        );
        out.textures_delta.clear();
        delta
    }

    #[test]
    fn wheel_notch_does_not_double_subtract_smooth_scroll_delta() {
        // CRO-222: one line notch must scroll by exactly line_scroll_speed across
        // the notch frame and any trailing smoothed frames, never up to 2x.
        let ctx = egui::Context::default();
        ctx.options_mut(|options| {
            options.input_options.line_scroll_speed = 100.0;
        });
        let mut lines = LineIndex::new();
        // Prime time so egui computes a deterministic dt on the notch frame.
        let _ = run_wheel(&ctx, &mut lines, 0.0, vec![]);

        // Case 1: large dt where egui delivers smooth == full on the notch frame.
        let notch = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: vec2(0.0, -1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        };
        let mut total = run_wheel(&ctx, &mut lines, 1.0, vec![notch.clone()]);
        for step in 1..=10 {
            total += run_wheel(&ctx, &mut lines, 1.0 + step as f64 * 0.016, vec![]);
        }
        assert!(
            (total - (-100.0)).abs() < 1e-3,
            "expected -100.0 for one notch (large dt), got {total}"
        );

        // Case 2: normal 60 Hz frame where egui spreads smooth across several frames.
        let mut total = run_wheel(&ctx, &mut lines, 2.0, vec![]);
        total += run_wheel(&ctx, &mut lines, 2.016, vec![notch]);
        for step in 2..=30 {
            total += run_wheel(&ctx, &mut lines, 2.0 + step as f64 * 0.016, vec![]);
        }
        assert!(
            (total - (-100.0)).abs() < 1e-3,
            "expected -100.0 for one notch (60 Hz), got {total}"
        );

        // Case 3: trackpad point events still pass through unchanged.
        let point = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, -12.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Trackpad,
            modifiers: egui::Modifiers::NONE,
        };
        let mut trackpad_total = run_wheel(&ctx, &mut lines, 3.0, vec![point]);
        for step in 1..=20 {
            trackpad_total += run_wheel(&ctx, &mut lines, 3.0 + step as f64 * 0.016, vec![]);
        }
        assert!(
            (trackpad_total - (-12.0)).abs() < 0.5,
            "expected ~-12.0 for trackpad delta, got {trackpad_total}"
        );
    }

    #[test]
    fn ctrl_wheel_does_not_scroll_or_poison_normal_scrolling() {
        let ctx = egui::Context::default();
        ctx.options_mut(|options| {
            options.input_options.line_scroll_speed = 100.0;
        });
        let mut lines = LineIndex::new();
        let _ = run_wheel(&ctx, &mut lines, 0.0, vec![]);

        let mut time = 1.0;
        for modifiers in [
            egui::Modifiers::COMMAND,
            egui::Modifiers::CTRL,
            egui::Modifiers::COMMAND.plus(egui::Modifiers::CTRL),
        ] {
            for unit in [egui::MouseWheelUnit::Line, egui::MouseWheelUnit::Point] {
                let wheel = egui::Event::MouseWheel {
                    unit,
                    delta: vec2(0.0, 2.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers,
                };
                let got = run_wheel(&ctx, &mut lines, time, vec![wheel]);
                assert_eq!(
                    got, 0.0,
                    "expected 0.0 for ctrl/cmd wheel ({unit:?}, {modifiers:?}), got {got}"
                );
                time += 0.016;
                let trailing = run_wheel(&ctx, &mut lines, time, vec![]);
                assert_eq!(
                    trailing, 0.0,
                    "expected 0.0 trailing delta after ctrl/cmd wheel, got {trailing}"
                );
                time += 0.5;
            }
        }

        // Normal scrolling still delivers a full notch afterwards.
        let notch = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: vec2(0.0, -1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        };
        let mut total = run_wheel(&ctx, &mut lines, time, vec![notch]);
        for step in 1..=20 {
            total += run_wheel(&ctx, &mut lines, time + step as f64 * 0.016, vec![]);
        }
        assert!(
            (total - (-100.0)).abs() < 1e-3,
            "expected -100.0 for normal notch after ctrl+wheel, got {total}"
        );
    }

    #[test]
    fn invalidate_clears_measurements_and_reestimates_lazily() {
        let text = "short line\n".repeat(REESTIMATE_CHUNK * 2 + 10);
        let mut doc = Document::from_text(&text);
        let mut lines = LineIndex::new();
        assert!(matches!(lines.sync(&doc, |_| 10.0), Synced::Rebuilt));
        lines.heights.set_measured(3, 42.0);
        assert_eq!(lines.heights.measured_count(), 1);

        // Layout invalidation clears measurements in O(measured) without
        // re-estimating every line on that frame.
        lines.invalidate();
        assert!(matches!(lines.sync(&doc, |_| 20.0), Synced::Rebuilt));
        assert_eq!(lines.heights.measured_count(), 0);
        assert!(!lines.heights.is_measured(3));
        assert_eq!(lines.heights.height(3), 10.0);
        assert_eq!(lines.reestimate_from, Some(0));
        assert!(lines.converging());

        // Subsequent syncs converge estimates lazily in chunks while keeping
        // newly measured lines intact.
        lines.heights.set_measured(5, 55.0);
        assert!(matches!(lines.sync(&doc, |_| 20.0), Synced::Unchanged));
        assert_eq!(lines.heights.estimate(0), 20.0);
        assert_eq!(lines.heights.height(0), 20.0);
        assert_eq!(lines.heights.estimate(5), 20.0);
        assert_eq!(lines.heights.height(5), 55.0);
        assert_eq!(lines.heights.estimate(REESTIMATE_CHUNK), 10.0);
        assert!(lines.converging());

        // Edits interleaved with lazy re-estimation: before, straddling, and after cursor.
        doc.apply(
            vec![inkmark_buffer::Edit::replace(0..0, "inserted\n")],
            inkmark_buffer::Selection::caret(0),
            inkmark_buffer::Selection::caret(9),
            inkmark_buffer::EditKind::Other,
        )
        .unwrap();
        assert!(matches!(lines.sync(&doc, |_| 20.0), Synced::Changed(_)));
        // Straddling edit removing lines across `reestimate_from`.
        let cursor = lines.reestimate_from.unwrap();
        let straddle_start = doc.line_to_byte(cursor.saturating_sub(2));
        let straddle_end = doc.line_to_byte((cursor + 3).min(doc.line_count() - 1));
        doc.apply(
            vec![inkmark_buffer::Edit::replace(
                straddle_start..straddle_end,
                "mid\n",
            )],
            inkmark_buffer::Selection::caret(straddle_start),
            inkmark_buffer::Selection::caret(straddle_start + 4),
            inkmark_buffer::EditKind::Other,
        )
        .unwrap();
        assert!(matches!(lines.sync(&doc, |_| 20.0), Synced::Changed(_)));
        // Edit after cursor leaves cursor untouched.
        let tail = doc.len();
        doc.apply(
            vec![inkmark_buffer::Edit::replace(tail..tail, "tail\n")],
            inkmark_buffer::Selection::caret(tail),
            inkmark_buffer::Selection::caret(tail + 5),
            inkmark_buffer::EditKind::Other,
        )
        .unwrap();
        assert!(matches!(lines.sync(&doc, |_| 20.0), Synced::Changed(_)));

        while lines.converging() {
            assert!(matches!(lines.sync(&doc, |_| 20.0), Synced::Unchanged));
        }
        assert!(!lines.converging());
        for l in 0..doc.line_count() {
            assert_eq!(lines.heights.estimate(l), 20.0);
        }
    }

    #[test]
    fn invalidate_mid_convergence_restarts_and_handles_stale_edits_and_small_docs() {
        let text = "line\n".repeat(REESTIMATE_CHUNK * 2 + 17);
        let mut doc = Document::from_text(&text);
        let mut lines = LineIndex::new();
        assert!(matches!(lines.sync(&doc, |_| 10.0), Synced::Rebuilt));
        lines.anchor.line = 10;

        // First invalidation + 1 chunk of convergence.
        lines.invalidate();
        assert!(matches!(lines.sync(&doc, |_| 20.0), Synced::Rebuilt));
        assert!(matches!(lines.sync(&doc, |_| 20.0), Synced::Unchanged));
        assert_eq!(lines.reestimate_from, Some(REESTIMATE_CHUNK));

        // Second invalidation mid-convergence with an edit above the anchor.
        lines.heights.set_measured(2, 99.0);
        lines.invalidate();
        doc.apply(
            vec![inkmark_buffer::Edit::replace(0..0, "top\n")],
            inkmark_buffer::Selection::caret(0),
            inkmark_buffer::Selection::caret(4),
            inkmark_buffer::EditKind::Other,
        )
        .unwrap();
        assert!(matches!(lines.sync(&doc, |_| 30.0), Synced::Changed(_)));
        assert_eq!(lines.anchor.line, 11);
        assert_eq!(lines.heights.measured_count(), 0);
        assert_eq!(lines.reestimate_from, Some(0));
        while lines.converging() {
            assert!(matches!(lines.sync(&doc, |_| 30.0), Synced::Unchanged));
        }
        for l in 0..doc.line_count() {
            assert_eq!(lines.heights.estimate(l), 30.0);
        }

        // Single-line / empty document converges in one pass after invalidation.
        let one = Document::from_text("");
        let mut small = LineIndex::new();
        assert!(matches!(small.sync(&one, |_| 12.0), Synced::Rebuilt));
        small.invalidate();
        assert!(matches!(small.sync(&one, |_| 24.0), Synced::Rebuilt));
        assert!(small.converging());
        assert!(matches!(small.sync(&one, |_| 24.0), Synced::Unchanged));
        assert!(!small.converging());
        assert_eq!(small.heights.estimate(0), 24.0);
    }
}
