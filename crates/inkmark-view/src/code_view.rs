//! The raw Markdown pane: a virtualized, soft-wrapping editor over a
//! [`Document`], drawn with [`TextRenderer`].

use std::borrow::Cow;
use std::ops::Range;
use std::time::{Duration, Instant};

use egui::output::IMEOutput;
use egui::{
    Align2, CursorIcon, Event, FontId, IMEPurpose, Id, ImeEvent, Key, Modifiers, Pos2, Rect,
    Response, Sense, Ui, pos2, vec2,
};
use inkmark_buffer::{Bias, Change, Document, Edit, EditKind, LineChanges, Selection};
use inkmark_parse::{ParseOutput, ParseState};
use inkmark_text::{
    GlyphMeshes, LineGeometry, RichLine, ScrollAnchor, SharedFonts, TextConfig, TextRenderer,
};

use crate::commands::{self, EditPlan};
use crate::folds::Folds;
use crate::keys::{self, Action};
use crate::lines::{self, SCROLLBAR_WIDTH};
use crate::lines::{LineIndex, ScrollPos, Synced};
use crate::long_line::{LONG_LINE, LongGeometry, Rows};
use crate::motion;
use crate::structure;
use crate::syntax::{self, Language, LineState};
use crate::tables;
use crate::theme::{self, Theme};

/// Maximum number of lines to pre-scan for multi-line syntax state (block
/// comments / triple-quoted strings). Lines beyond this still highlight using
/// `LineState::Normal` so giant files stay responsive.
const MAX_SYNTAX_STATE_LINES: usize = 20_000;

const PADDING: f32 = 12.0;
const GUTTER_WIDTH: f32 = 16.0;
const CARET_WIDTH: f32 = 2.0;
/// Width of the highlight drawn for a selected newline.
const NEWLINE_WIDTH: f32 = 6.0;
const MULTI_CLICK: Duration = Duration::from_millis(400);
const INDENT: &str = "    ";
/// Frames we keep nudging the scroll after a caret move, while estimated
/// heights between here and the caret get measured.
const REVEAL_FRAMES: u8 = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Granularity {
    Char,
    Word,
    Line,
}

struct Drag {
    granularity: Granularity,
    /// The word or line first clicked, kept selected while dragging.
    origin: Range<usize>,
}

pub struct CodeView {
    id: Id,
    text: TextRenderer,
    lines: LineIndex,
    selection: Selection,
    /// Remembered x for repeated up/down so the caret keeps its column.
    preferred_x: Option<f32>,
    preedit: String,
    drag: Option<Drag>,
    last_press: Option<(Instant, Pos2, u8)>,
    reveal_caret: u8,
    /// Set when the user scrolls (wheel, scrollbar, caret moves), for sync.
    scrolled: bool,
    /// Height of the visible area last frame, for the minimap.
    viewport: f32,
    /// Per-pane minimap toggle; survives mode switches with the view.
    pub show_minimap: bool,
    /// Prevents editing, IME input, and heading fold toggles.
    pub read_only: bool,
    /// Enables Markdown formatting, heading, and table shortcuts.
    pub markdown_shortcuts: bool,
    /// Syntax language for plain-text and source tabs (when no Markdown parse
    /// is supplied).
    pub syntax_language: Option<Language>,
    /// Cached incoming [`LineState`] per line for [`Self::syntax_language`].
    syntax_cache_epoch: u64,
    syntax_cache_lang: Option<Language>,
    syntax_states: Vec<LineState>,
    /// The selection was set from outside in current offsets: don't map it
    /// through edits on the next sync.
    selection_current: bool,
    /// A scroll position set from outside, applied after the next sync.
    pending_scroll: Option<ScrollPos>,
    /// A link was Ctrl+clicked at this offset; the app follows it.
    follow: Option<crate::LinkClick>,
    /// Colors, refreshed from the context every frame.
    theme: std::sync::Arc<Theme>,
    /// The caret at this offset is at the end of a row that wrapped
    /// mid-word (End, or a click past the row), not the start of the next
    /// row. Stale as soon as the caret is anywhere else.
    upstream_at: Option<usize>,
    /// Whether the last `offset_at` hit was such a row end.
    hit_upstream: bool,
    pub font_size: f32,
    pub line_height: f32,
    /// Shortcuts, shared with the other pane and the app shell.
    keys: keys::KeyMap,
    /// Heading bodies hidden in this pane. Source ranges, so an edit moves
    /// them and a reparse leaves them where the bytes are.
    folds: Folds,
    /// Folds from a reload, applied once a settled parse says each range is
    /// still a heading body. Until then the text stays visible: a range that
    /// only still covers whole lines may no longer be a fold.
    pending_folds: Option<Vec<Range<usize>>>,
    /// `set_selection` landed somewhere that may be inside a fold.
    pending_reveal: bool,
    /// Folds changed after this frame's first sync and need heights again.
    fold_resync: bool,
    /// Gutter hits painted last frame, each the body it toggles.
    marker_hits: Vec<MarkerHit>,
    /// Heading markers for the parse `region_revision` was built from.
    /// Kept and shifted when a frame's parse is only a placeholder, so the
    /// marks do not vanish between keystrokes.
    regions: Vec<CachedRegion>,
    region_revision: Option<u64>,
    /// Wrap width in points, from this frame's layout settings.
    wrap: f32,
    /// Rows of lines over `LONG_LINE` (see `long_line`), kept across edits
    /// that don't touch them.
    long: Vec<LongRows>,
}

/// A long line's rows, the line's bytes as of `epoch`, and the column count
/// they were wrapped at.
struct LongRows {
    epoch: u64,
    range: Range<usize>,
    cols: usize,
    rows: std::rc::Rc<Rows>,
}

impl LongRows {
    /// Brings `range` up to `doc`'s epoch: shifted past edits elsewhere.
    /// False when an edit touched the line (or the log no longer reaches
    /// back), so the rows are stale.
    fn catch_up(&mut self, doc: &Document) -> bool {
        if self.epoch == doc.epoch() {
            return true;
        }
        let Some(changes) = doc.log().changes_since(self.epoch) else {
            return false;
        };
        for c in changes {
            if c.start <= self.range.end && c.old_end >= self.range.start {
                return false;
            }
            self.range = c.map(self.range.start, Bias::Left)..c.map(self.range.end, Bias::Left);
        }
        self.epoch = doc.epoch();
        true
    }
}

/// Wrap width for a long line's grid row, which is never wrapped again.
const UNWRAPPED: f32 = 1.0e6;

/// Caret and hit-test geometry for one code line: full shaped rows for normal
/// lines, or a windowed slice for lines over `LONG_LINE`.
enum CodeLineGeometry {
    Normal(LineGeometry),
    Long(LongGeometry),
}

impl CodeLineGeometry {
    fn row_count(&self) -> usize {
        match self {
            Self::Normal(g) => g.rows.len(),
            Self::Long(g) => g.row_count(),
        }
    }

    fn row_start(&self, row: usize) -> usize {
        match self {
            Self::Normal(g) => g.rows[row].start,
            Self::Long(g) => g.row_start(row),
        }
    }

    fn row_of_affine(&self, byte: usize, upstream: bool) -> usize {
        match self {
            Self::Normal(g) => g.row_of_affine(byte, upstream),
            Self::Long(g) => g.row_of_affine(byte, upstream),
        }
    }

    fn caret_x(&self, row: usize, byte: usize) -> f32 {
        match self {
            Self::Normal(g) => g.caret_x(row, byte),
            Self::Long(g) => g.caret_x(row, byte),
        }
    }

    fn caret_rect_affine(&self, byte: usize, width: f32, upstream: bool) -> Rect {
        match self {
            Self::Normal(g) => g.caret_rect_affine(byte, width, upstream),
            Self::Long(g) => g.caret_rect_affine(byte, width, upstream),
        }
    }

    fn hit_row_affine(&self, row: usize, x: f32) -> (usize, bool) {
        match self {
            Self::Normal(g) => g.hit_row_affine(row, x),
            Self::Long(g) => g.hit_row_affine(row, x),
        }
    }

    fn hit_affine(&self, pos: egui::Vec2) -> (usize, bool) {
        match self {
            Self::Normal(g) => g.hit_affine(pos),
            Self::Long(g) => g.hit_affine(pos),
        }
    }

    fn selection_rects(
        &self,
        range: Range<usize>,
        through_newline: bool,
        newline_width: f32,
        out: &mut Vec<Rect>,
    ) {
        match self {
            Self::Normal(g) => g.selection_rects(range, through_newline, newline_width, out),
            Self::Long(g) => g.selection_rects(range, through_newline, newline_width, out),
        }
    }
}

/// Rows `reach` either side of `row`, as a geometry window.
fn around(row: usize, reach: usize) -> Range<usize> {
    row.saturating_sub(reach)..row + reach + 1
}

/// A heading the code pane can fold, remembered across frames.
struct CachedRegion {
    /// First byte of the heading line.
    at: usize,
    line: usize,
    body: Range<usize>,
}

struct MarkerHit {
    rect: Rect,
    body: Range<usize>,
    /// Nested heading body start inside `body`, when there is one.
    child: Option<usize>,
}

/// Where the text area sits this frame.
#[derive(Clone, Copy)]
struct Frame {
    rect: Rect,
    text_left: f32,
    /// Where text stops: the minimap's left edge, or the scrollbar's.
    text_right: f32,
    bar_left: f32,
    minimap: Option<Rect>,
}

impl CodeView {
    pub fn new(ctx: &egui::Context, id: Id) -> Self {
        Self::with_fonts(inkmark_text::Fonts::shared(ctx), id)
    }

    /// A view drawing with fonts shared with other panes.
    pub fn with_fonts(fonts: SharedFonts, id: Id) -> Self {
        Self {
            id,
            text: TextRenderer::with_fonts(fonts),
            lines: LineIndex::new(),
            selection: Selection::default(),
            preferred_x: None,
            preedit: String::new(),
            drag: None,
            last_press: None,
            reveal_caret: 0,
            scrolled: false,
            viewport: 0.0,
            show_minimap: true,
            read_only: false,
            markdown_shortcuts: true,
            syntax_language: None,
            syntax_cache_epoch: u64::MAX,
            syntax_cache_lang: None,
            syntax_states: Vec::new(),
            selection_current: false,
            pending_scroll: None,
            follow: None,
            theme: std::sync::Arc::new(Theme::dark()),
            upstream_at: None,
            hit_upstream: false,
            font_size: 14.0,
            line_height: 21.0,
            keys: keys::KeyMap::builtin(),
            folds: Folds::default(),
            pending_folds: None,
            pending_reveal: false,
            fold_resync: false,
            marker_hits: Vec::new(),
            regions: Vec::new(),
            region_revision: None,
            wrap: 0.0,
            long: Vec::new(),
        }
    }

    /// Replaces the shortcuts. The app does this when config.toml changes.
    pub fn set_keys(&mut self, keys: keys::KeyMap) {
        self.keys = keys;
    }

    /// The shortcuts this pane was built or last updated with.
    pub fn keys(&self) -> &keys::KeyMap {
        &self.keys
    }

    /// The egui id. A second document uses a different one, so scroll and
    /// focus stay with the document they belong to.
    pub fn id(&self) -> Id {
        self.id
    }

    pub fn selection(&self) -> Selection {
        self.selection
    }

    /// Source ranges the code pane is currently hiding.
    pub fn hidden_ranges(&self) -> &[Range<usize>] {
        self.folds.ranges()
    }

    /// Puts folds back after a reload. A range that no longer covers whole
    /// lines is dropped now. One that does is hidden only after a settled
    /// parse names that exact range as a heading body, so a same-length edit
    /// that removes the heading cannot leave the body folded with no marker.
    pub fn restore_hidden_ranges(&mut self, ranges: &[Range<usize>], doc: &Document) {
        let kept = ranges
            .iter()
            .filter(|range| hidden_range_maps(doc, range))
            .cloned()
            .collect();
        self.folds.clear();
        self.pending_folds = Some(kept);
    }

    /// The height currently stored for `line` (0 while that line is folded).
    pub fn measured_height(&self, line: usize) -> f32 {
        if line < self.lines.heights.len() {
            self.lines.heights.height(line)
        } else {
            0.0
        }
    }

    /// Moves the selection (e.g. from search or the other pane) and scrolls to it.
    pub fn set_selection(&mut self, selection: Selection) {
        self.selection = selection;
        self.selection_current = true;
        self.preferred_x = None;
        self.reveal_caret = REVEAL_FRAMES;
        self.pending_reveal = true;
    }

    /// A link click since the last call. `pin` is a middle click.
    pub fn take_follow(&mut self) -> Option<crate::LinkClick> {
        self.follow.take()
    }

    /// Shows `selection` without scrolling to it (mirroring the other pane).
    pub fn mirror_selection(&mut self, selection: Selection) {
        self.selection = selection;
        self.selection_current = true;
    }

    pub fn has_focus(&self, ctx: &egui::Context) -> bool {
        ctx.memory(|m| m.has_focus(self.id))
    }

    /// Frames left before a caret reveal stops pulling the view. Zero once
    /// the caret is on screen, or when nothing has asked to reveal it.
    pub fn reveal_caret(&self) -> u8 {
        self.reveal_caret
    }

    /// Where the view is scrolled to, as a source line and fraction.
    pub fn scroll_pos(&self) -> ScrollPos {
        if let Some(pos) = self.pending_scroll {
            return pos;
        }
        let anchor = self.lines.anchor;
        let height = if anchor.line < self.lines.heights.len() {
            self.lines.heights.height(anchor.line)
        } else {
            0.0
        };
        ScrollPos {
            line: anchor.line,
            frac: if height > 0.0 {
                anchor.offset / height
            } else {
                0.0
            },
        }
    }

    /// Scrolls to `pos` (e.g. to follow the other pane).
    /// The position is current for the document as it is now; it's applied
    /// once the view has caught up with the document (so a pane that was
    /// hidden doesn't shift it through the same edits again).
    pub fn set_scroll_pos(&mut self, pos: ScrollPos) {
        self.pending_scroll = Some(pos);
    }

    fn apply_scroll_pos(&mut self, pos: ScrollPos) {
        let heights = &self.lines.heights;
        if pos.line < heights.len() {
            self.lines.anchor = ScrollAnchor {
                line: pos.line,
                offset: pos.frac * heights.height(pos.line),
            };
        }
    }

    /// Whether the user scrolled this view since the last call.
    pub fn take_scrolled(&mut self) -> bool {
        std::mem::take(&mut self.scrolled)
    }

    /// Drops shaped lines. The scroll anchor and measured heights stay.
    pub fn release_line_cache(&mut self) {
        self.text.release_line_cache();
    }

    /// Estimated bytes in the shaped-line cache.
    pub fn cached_line_bytes(&self) -> usize {
        self.text.cached_line_bytes()
    }

    /// Forgets all per-document state, for after a new document is loaded.
    pub fn reset(&mut self) {
        self.lines.reset();
        self.selection = Selection::default();
        self.preferred_x = None;
        self.preedit.clear();
        self.drag = None;
        self.folds.clear();
        self.pending_folds = None;
        self.pending_reveal = false;
        // A leftover reveal would scroll the new text to the caret and drop
        // a scroll position restored after this reset.
        self.reveal_caret = 0;
        self.fold_resync = false;
        self.marker_hits.clear();
        self.regions.clear();
        self.region_revision = None;
        self.long.clear();
        self.syntax_states.clear();
        self.syntax_cache_epoch = u64::MAX;
        self.syntax_cache_lang = None;
    }

    /// Whether an IME composition (preedit) is currently active in this view.
    pub fn is_composing(&self) -> bool {
        !self.preedit.is_empty()
    }

    /// Gives up keyboard focus (e.g. while a dialog is open).
    pub fn release_focus(&self, ctx: &egui::Context) {
        ctx.memory_mut(|m| m.surrender_focus(self.id));
    }

    pub fn request_focus(&self, ctx: &egui::Context) {
        ctx.memory_mut(|m| m.request_focus(self.id));
    }

    /// Puts the arrow lock back after [`Self::request_focus`]. The lock
    /// sticks only when this pane already had focus at the start of the frame.
    pub fn lock_focus(&self, ctx: &egui::Context) {
        lines::lock_focus_ctx(ctx, self.id);
    }

    /// Runs an editor or table action programmatically (e.g. from the command palette).
    /// Returns `false` if the action does not apply in the current state (for example
    /// a table row/column command outside a table or a Markdown command in plain text).
    pub fn execute_action(
        &mut self,
        doc: &mut Document,
        parse: Option<&ParseOutput>,
        action: Action,
    ) -> bool {
        let mut from_table = false;
        self.run_editor_action(doc, parse, action, false, &mut from_table)
    }

    /// Draws and edits `doc`. `parse`, when given, is brought up to date
    /// after this frame's edits and colors the Markdown syntax.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        doc: &mut Document,
        mut parse: Option<&mut ParseState>,
        changes: Option<&LineChanges>,
    ) -> Response {
        self.theme = theme::current(ui.ctx());
        let rect = ui.available_rect_before_wrap();
        ui.advance_cursor_after_rect(rect);
        let bar_left = rect.right() - SCROLLBAR_WIDTH;
        let text_right = if self.show_minimap {
            bar_left - inkmark_minimap::WIDTH
        } else {
            bar_left
        };
        let frame = Frame {
            rect,
            text_left: rect.left() + GUTTER_WIDTH,
            text_right,
            bar_left,
            minimap: self.show_minimap.then(|| {
                Rect::from_min_max(pos2(text_right, rect.top()), pos2(bar_left, rect.bottom()))
            }),
        };
        let text_rect = Rect::from_min_max(rect.min, pos2(frame.text_right, rect.bottom()));
        let response = ui.interact(text_rect, self.id, Sense::click_and_drag());
        if response.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::Text);
        }
        if response.clicked() || response.drag_started() {
            response.request_focus();
        }
        lines::lock_focus(ui, self.id);
        let focused = response.has_focus();
        let viewport = rect.height();
        self.viewport = viewport;

        let config = TextConfig {
            monospace: true,
            font_size: self.font_size,
            line_height: self.line_height,
            wrap_width: Some((frame.text_right - frame.text_left - PADDING).max(40.0)),
        };
        self.wrap = config.wrap_width.unwrap_or(0.0);
        if self.text.begin_frame(config, ui.ctx().pixels_per_point()) {
            self.lines.invalidate();
        }
        // Rebase first. A jump's offsets are already in the current
        // document, and the folds may still be in the previous one (the
        // code pane was hidden while the live pane was edited).
        self.sync(doc, true);
        if self.lines.converging() {
            ui.ctx().request_repaint();
        }
        if self.pending_reveal {
            self.pending_reveal = false;
            self.reveal_selection(doc);
        }
        if let Some(pos) = self.pending_scroll.take() {
            self.apply_scroll_pos(pos);
        }

        if self.read_only {
            self.preedit.clear();
            self.pending_folds = None;
            if !self.folds.ranges().is_empty() {
                let cleared = self.folds.ranges().to_vec();
                self.folds.clear();
                self.restore_fold_heights(doc, &cleared);
            }
        }
        if focused {
            let current = parse
                .as_deref()
                .map(ParseState::output)
                .filter(|p| p.map.len() == doc.len());
            self.handle_events(ui, doc, viewport, current);
        } else {
            self.preedit.clear();
        }
        let current = parse
            .as_deref()
            .map(ParseState::output)
            .filter(|p| p.map.len() == doc.len());
        let pinned = {
            let mut offset_at = |pos| self.offset_at(doc, frame, pos);
            crate::middle_clicked_link(&response, current, &mut offset_at)
        };
        let mut followed = false;
        if let Some(at) = pinned {
            self.follow = Some(crate::LinkClick { at, pin: true });
            followed = true;
        }
        let link = {
            let mut offset_at = |pos| self.offset_at(doc, frame, pos);
            crate::link_under_pointer(ui, &response, current, &mut offset_at)
        };
        // Over a link with Ctrl held, clicks follow it and nothing else.
        match link {
            Some((at, pressed)) => {
                if pressed && !followed {
                    self.follow = Some(crate::LinkClick { at, pin: false });
                }
            }
            None if !followed => self.handle_pointer(ui, &response, doc, frame),
            None => {}
        }
        let bar = Rect::from_min_max(pos2(frame.bar_left, rect.top()), rect.max);
        let mut minimap_hovered = false;
        if let Some(r) = frame.minimap {
            let (scrolled, hovered) = self.lines.minimap_input(ui, self.id, r, viewport);
            self.scrolled |= scrolled;
            minimap_hovered = hovered;
        }
        if self
            .lines
            .scroll_input(ui, self.id, response.hovered() || minimap_hovered, bar)
        {
            self.scrolled = true;
        }
        if self.fold_resync {
            self.fold_resync = false;
            self.sync(doc, false);
        }
        if self.reveal_caret > 0 {
            self.scroll_caret_into_view(ui, doc, viewport);
        }
        if let Some(parse) = parse.as_mut() {
            if let Some(wait) = parse.update(doc) {
                ui.ctx().request_repaint_after(wait);
            }
            self.refresh_regions(doc, parse);
        }
        let parse = parse.map(|p| &*p);
        let caret = self.paint(
            ui,
            doc,
            parse.map(ParseState::output),
            changes,
            frame,
            focused,
        );

        if focused && !self.read_only {
            let to_global = ui
                .ctx()
                .layer_transform_to_global(ui.layer_id())
                .unwrap_or_default();
            let cursor_rect = caret.unwrap_or(Rect::from_min_size(rect.min, vec2(1.0, 1.0)));
            ui.output_mut(|o| {
                o.ime = Some(IMEOutput {
                    purpose: IMEPurpose::Normal,
                    rect: to_global * rect,
                    cursor_rect: to_global * cursor_rect,
                    should_interrupt_composition: false,
                })
            });
        }
        response
    }

    // ---- document sync ----------------------------------------------------

    /// Brings heights (and, for edits made elsewhere, the selection) up to
    /// date with `doc`.
    fn sync(&mut self, doc: &Document, map_selection: bool) {
        let text = &self.text;
        // A selection set from outside is already in current offsets.
        let map_selection = map_selection && !std::mem::take(&mut self.selection_current);
        let changed_epoch = self.lines.has_synced() && !self.lines.synced_to(doc);
        let synced = self.lines.sync(doc, |chars| text.estimate_height(chars));
        let mut exposed = Vec::new();
        match &synced {
            Synced::Changed(changes) => {
                exposed.extend(self.folds.rebase(doc, changes));
                exposed.extend(self.folds.align_lines(doc));
                self.rebase_regions(doc, changes);
                if map_selection {
                    for c in changes {
                        self.selection.anchor = c.map(self.selection.anchor, Bias::Left);
                        self.selection.head = c.map(self.selection.head, Bias::Left);
                    }
                }
            }
            Synced::Rebuilt if changed_epoch => {
                self.folds.clear();
                self.regions.clear();
                self.region_revision = None;
            }
            Synced::Rebuilt | Synced::Unchanged => {}
        }
        self.clamp_selection(doc);
        if !exposed.is_empty() {
            self.restore_fold_heights(doc, &exposed);
        } else if !matches!(synced, Synced::Unchanged) {
            self.apply_fold_heights(doc);
        }
    }

    /// Rebuilds heading markers when the parse revision changes. A
    /// placeholder parse (no blocks yet) keeps the markers already shifted
    /// through the edit, so they stay clickable while a full parse runs.
    fn refresh_regions(&mut self, doc: &Document, parse: &ParseState) {
        let revision = parse.revision();
        if self.region_revision != Some(revision) {
            let output = parse.output();
            if output.map.len() != doc.len() {
                return;
            }
            // A placeholder parse has no blocks yet. Keep the pending folds
            // until a real parse can say whether they are still headings.
            if output.blocks.iter().next().is_none() && !doc.is_empty() {
                return;
            }
            self.regions = inkmark_parse::heading_regions(doc, output)
                .into_iter()
                .filter(|region| region.line < doc.line_count())
                .map(|region| CachedRegion {
                    at: doc.line_to_byte(region.line),
                    line: region.line,
                    body: region.body,
                })
                .collect();
            self.region_revision = Some(revision);
        }
        if parse.is_settled() && self.pending_folds.is_some() {
            let bodies: Vec<Range<usize>> = self
                .regions
                .iter()
                .map(|region| region.body.clone())
                .collect();
            self.settle_restored_folds(&bodies);
            self.apply_fold_heights(doc);
        }
    }

    /// Hides restored ranges that equal a nonempty heading body. Anything
    /// else is dropped. A second call does nothing until the next restore.
    fn settle_restored_folds(&mut self, bodies: &[Range<usize>]) {
        let Some(pending) = self.pending_folds.take() else {
            return;
        };
        let kept = pending
            .into_iter()
            .filter(|range| {
                !range.is_empty() && bodies.iter().any(|body| body == range && !body.is_empty())
            })
            .collect();
        self.folds.replace(kept);
        self.fold_resync = true;
    }

    /// Moves cached markers through `changes`, then onto whole lines.
    fn rebase_regions(&mut self, doc: &Document, changes: &[Change]) {
        for region in &mut self.regions {
            for change in changes {
                region.at = change.map(region.at, Bias::Left);
                let start = change.map(region.body.start, Bias::Right);
                let end = change.map(region.body.end, Bias::Left).max(start);
                region.body = start..end;
            }
            let len = doc.len();
            region.at = region.at.min(len);
            if len > 0 {
                region.at = doc.line_to_byte(doc.byte_to_line(region.at));
            }
            region.body = crate::folds::line_aligned(doc, region.body.start, region.body.end);
            region.line = if doc.line_count() == 0 {
                0
            } else {
                doc.byte_to_line(region.at.min(len))
            };
        }
        self.regions
            .retain(|region| !region.body.is_empty() && region.line < doc.line_count());
    }

    /// The heading on `line`, and where a nested heading's body starts.
    fn marker_for(&self, line: usize) -> Option<(Range<usize>, Option<usize>)> {
        let index = self.regions.partition_point(|region| region.line < line);
        let (start, end) = {
            let region = self.regions.get(index)?;
            if region.line != line || region.body.is_empty() {
                return None;
            }
            (region.body.start, region.body.end)
        };
        let child = self.regions[index + 1..]
            .iter()
            .find(|next| next.body.start > start && next.body.start < end)
            .map(|next| next.body.start);
        Some((start..end, child))
    }

    /// Gives every hidden line a height of 0 so scroll math skips it.
    /// Visible lines keep the estimate or measurement they already have.
    fn apply_fold_heights(&mut self, doc: &Document) {
        let ranges: Vec<Range<usize>> = self.folds.ranges().to_vec();
        let len = self.lines.heights.len();
        for body in ranges {
            let start = body.start.min(doc.len());
            if doc.line_count() == 0 || len == 0 {
                continue;
            }
            let mut line = doc.byte_to_line(start);
            if doc.line_to_byte(line) < body.start {
                line += 1;
            }
            while line < len && line < doc.line_count() && doc.line_to_byte(line) < body.end {
                self.lines.heights.set_measured(line, 0.0);
                line += 1;
            }
        }
    }

    /// Re-estimates only the lines covered by `ranges` (dropped or opened
    /// folds) so measured heights elsewhere stay intact, then re-applies any
    /// remaining folds.
    fn restore_fold_heights(&mut self, doc: &Document, ranges: &[Range<usize>]) {
        let len = self.lines.heights.len().min(doc.line_count());
        if len == 0 {
            return;
        }
        for body in ranges {
            if body.start >= body.end || body.start >= doc.len() {
                continue;
            }
            let first = doc.byte_to_line(body.start).min(len);
            let end_byte = body.end.min(doc.len());
            let last = if end_byte >= doc.len() {
                len
            } else {
                let at = doc.byte_to_line(end_byte);
                let end = if doc.line_to_byte(at) < end_byte {
                    at + 1
                } else {
                    at
                };
                end.min(len)
            };
            if first < last {
                let text = &self.text;
                let estimates: Vec<f32> = (first..last)
                    .map(|l| text.estimate_height(doc.rope().line(l).len_chars()))
                    .collect();
                self.lines
                    .heights
                    .splice(first..last, estimates.into_iter());
            }
        }
        self.apply_fold_heights(doc);
    }

    fn clamp_selection(&mut self, doc: &Document) {
        self.selection.anchor = self.selection.anchor.min(doc.len());
        self.selection.head = self.selection.head.min(doc.len());
    }

    // ---- editing ------------------------------------------------------------

    fn after_edit(&mut self, doc: &Document) {
        self.sync(doc, false);
        // Edits such as Undo/Redo or deleting across a fold edge must never
        // leave the caret inside a closed fold.
        self.reveal_selection(doc);
        self.preferred_x = None;
        self.reveal_caret = REVEAL_FRAMES;
    }

    /// Replaces the selection with `text` and puts the caret after it.
    fn insert(&mut self, doc: &mut Document, text: &str, kind: EditKind) {
        let range = self.selection.range();
        if range.is_empty() && text.is_empty() {
            return;
        }
        let after = Selection::caret(range.start + text.len());
        if doc
            .apply(
                vec![Edit::replace(range, text)],
                self.selection,
                after,
                kind,
            )
            .is_ok()
        {
            self.selection = after;
            self.after_edit(doc);
        }
    }

    fn delete(&mut self, doc: &mut Document, range: Range<usize>, kind: EditKind) {
        if range.is_empty() {
            return;
        }
        let after = Selection::caret(range.start);
        if doc
            .apply(vec![Edit::delete(range)], self.selection, after, kind)
            .is_ok()
        {
            self.selection = after;
            self.after_edit(doc);
        }
    }

    /// Applies line-wise edits (indent/outdent) and maps the selection through them.
    fn apply_line_edits(&mut self, doc: &mut Document, edits: Vec<Edit>) {
        if edits.is_empty() {
            return;
        }
        let map = |offset: usize| {
            edits.iter().fold(offset, |o, e| {
                Change {
                    start: e.range.start,
                    old_end: e.range.end,
                    new_end: e.range.start + e.insert.len(),
                    ..Change::default()
                }
                .map(o, Bias::Right)
            })
        };
        let after = Selection {
            anchor: map(self.selection.anchor),
            head: map(self.selection.head),
        };
        if doc
            .apply(edits, self.selection, after, EditKind::Other)
            .is_ok()
        {
            self.selection = after;
            self.after_edit(doc);
        }
    }

    /// Lines touched by the selection; a selection ending at a line start
    /// doesn't include that line.
    fn selected_lines(&self, doc: &Document) -> Range<usize> {
        let range = self.selection.range();
        let first = doc.byte_to_line(range.start);
        let mut last = doc.byte_to_line(range.end);
        if last > first && doc.line_to_byte(last) == range.end {
            last -= 1;
        }
        first..last + 1
    }

    fn indent(&mut self, doc: &mut Document) {
        // Later lines first, so earlier offsets stay valid.
        let edits = self
            .selected_lines(doc)
            .rev()
            .map(|l| Edit::insert(doc.line_to_byte(l), INDENT))
            .collect();
        self.apply_line_edits(doc, edits);
    }

    fn outdent(&mut self, doc: &mut Document) {
        let edits = self
            .selected_lines(doc)
            .rev()
            .filter_map(|l| {
                let start = doc.line_to_byte(l);
                let text = doc.slice(doc.line_range(l));
                let width = if text.starts_with('\t') {
                    1
                } else {
                    text.bytes()
                        .take(INDENT.len())
                        .take_while(|&b| b == b' ')
                        .count()
                };
                (width > 0).then(|| Edit::delete(start..start + width))
            })
            .collect();
        self.apply_line_edits(doc, edits);
    }

    fn apply_plan(&mut self, doc: &mut Document, plan: EditPlan) {
        if !plan.edits.is_empty()
            && doc
                .apply(plan.edits, self.selection, plan.selection, plan.kind)
                .is_ok()
        {
            self.selection = plan.selection;
            self.after_edit(doc);
        }
    }

    fn undo(&mut self, doc: &mut Document) {
        if let Some(selection) = doc.undo() {
            self.selection = selection;
            self.after_edit(doc);
        }
    }

    fn redo(&mut self, doc: &mut Document) {
        if let Some(selection) = doc.redo() {
            self.selection = selection;
            self.after_edit(doc);
        }
    }

    // ---- caret movement -----------------------------------------------------

    /// Replaces the selection and opens a fold that was hiding either end.
    fn place(&mut self, doc: &mut Document, selection: Selection) {
        self.selection = selection;
        self.preferred_x = None;
        self.reveal_caret = REVEAL_FRAMES;
        doc.seal_undo_step();
        self.reveal_selection(doc);
    }

    /// Opens every fold hiding the head or the anchor and restores only their
    /// line heights. Both calls run: `||` would skip the anchor once the
    /// head's fold opens.
    fn reveal_selection(&mut self, doc: &Document) -> bool {
        let mut dropped = self.folds.reveal(doc, self.selection.head);
        dropped.extend(self.folds.reveal(doc, self.selection.anchor));
        if dropped.is_empty() {
            return false;
        }
        if self.lines.heights.len() == doc.line_count() {
            self.restore_fold_heights(doc, &dropped);
        } else {
            self.lines.invalidate();
            self.fold_resync = true;
        }
        true
    }

    fn move_to(&mut self, doc: &mut Document, target: usize, extend: bool) {
        if extend {
            self.selection.head = target;
        } else {
            self.selection = Selection::caret(target);
        }
        self.preferred_x = None;
        self.reveal_caret = REVEAL_FRAMES;
        doc.seal_undo_step();
        // A jump that lands in a folded body opens it, so the caret is visible.
        self.reveal_selection(doc);
    }

    fn upstream(&self) -> bool {
        self.upstream_at == Some(self.selection.head)
    }

    fn line_text<'d>(doc: &'d Document, line: usize) -> Cow<'d, str> {
        doc.slice(doc.line_range(line))
    }

    /// The rows of `line` when it's over `LONG_LINE`: wrapped on the cell
    /// grid without shaping (see `long_line`), again only when an edit
    /// touches the line or the width changes.
    fn long_rows(&mut self, doc: &Document, line: usize) -> Option<std::rc::Rc<Rows>> {
        let range = doc.line_range(line);
        if range.len() <= LONG_LINE {
            return None;
        }
        let cell = self.text.avg_advance();
        let cols = if cell > 0.0 {
            (self.wrap / cell).floor().max(1.0) as usize
        } else {
            1
        };
        self.long.retain_mut(|e| e.catch_up(doc));
        if let Some(e) = self
            .long
            .iter()
            .find(|e| e.range == range && e.cols == cols)
        {
            return Some(e.rows.clone());
        }
        if self.long.len() > 16 {
            self.long.clear();
        }
        let rows = std::rc::Rc::new(Rows::wrap(
            doc.rope().byte_slice(range.clone()).chunks(),
            cols,
        ));
        self.long.push(LongRows {
            epoch: doc.epoch(),
            range,
            cols,
            rows: rows.clone(),
        });
        Some(rows)
    }

    /// Height of `line` in points: its rows on the cell grid when it's
    /// long, its laid-out height otherwise.
    fn line_height_of(&mut self, doc: &Document, line: usize) -> f32 {
        match self.long_rows(doc, line) {
            Some(rows) => rows.count() as f32 * self.text.row_height(),
            None => self.text.line_height(&Self::line_text(doc, line)),
        }
    }

    /// Caret geometry of `line`. For a long line only the rows `window`
    /// picks (given the rows) are materialized, so ask only about those.
    fn geometry_of(
        &mut self,
        doc: &Document,
        line: usize,
        window: impl FnOnce(&Rows) -> Range<usize>,
    ) -> CodeLineGeometry {
        match self.long_rows(doc, line) {
            Some(rows) => {
                let base = doc.line_to_byte(line);
                CodeLineGeometry::Long(rows.geometry(
                    window(&rows),
                    self.text.avg_advance(),
                    self.text.row_height(),
                    |r| doc.slice(base + r.start..base + r.end).into_owned(),
                ))
            }
            None => CodeLineGeometry::Normal(self.text.geometry(&Self::line_text(doc, line))),
        }
    }

    /// Moves the caret `rows` visual rows up (negative) or down, keeping its x.
    fn move_vertical(&mut self, doc: &mut Document, rows: i32, extend: bool) {
        let mut head = self.selection.head;
        let mut line = doc.byte_to_line(head);
        // Rows a long line needs clusters for: as far as this move reaches.
        let reach = rows.unsigned_abs() as usize + 1;
        let rel = head - doc.line_to_byte(line);
        let mut geometry = self.geometry_of(doc, line, |r| around(r.row_of(rel), reach));
        let mut row = geometry.row_of_affine(rel, self.upstream());
        let mut upstream = false;
        let x = self
            .preferred_x
            .unwrap_or_else(|| geometry.caret_x(row, head - doc.line_to_byte(line)));
        for _ in 0..rows.unsigned_abs() {
            if rows < 0 {
                if row > 0 {
                    row -= 1;
                } else if line > 0 {
                    let mut prev = line - 1;
                    while prev > 0 && self.folds.hides_line(doc, prev) {
                        prev -= 1;
                    }
                    // Hidden lines above, and nothing visible: stay here.
                    if self.folds.hides_line(doc, prev) {
                        break;
                    }
                    line = prev;
                    geometry =
                        self.geometry_of(doc, line, |r| r.count().saturating_sub(reach)..r.count());
                    row = geometry.row_count() - 1;
                } else {
                    head = 0;
                    break;
                }
            } else if row + 1 < geometry.row_count() {
                row += 1;
            } else if line + 1 < doc.line_count() {
                let mut next = line + 1;
                while next < doc.line_count() && self.folds.hides_line(doc, next) {
                    next += 1;
                }
                // The rest of the document is folded. Stay on this line
                // instead of putting the caret in text that is not drawn.
                if next >= doc.line_count() {
                    break;
                }
                line = next;
                geometry = self.geometry_of(doc, line, |_| 0..reach);
                row = 0;
            } else {
                head = doc.len();
                break;
            }
            let (d, up) = geometry.hit_row_affine(row, x);
            head = doc.line_to_byte(line) + d;
            upstream = up;
        }
        self.move_to(doc, head, extend);
        self.upstream_at = upstream.then_some(head);
        self.preferred_x = Some(x);
    }

    /// Start (`end == false`) or end of the caret's visual row, and
    /// whether that end is upstream (see `upstream_at`).
    fn row_edge(&mut self, doc: &Document, end: bool) -> (usize, bool) {
        let head = self.selection.head;
        let line = doc.byte_to_line(head);
        let start = doc.line_to_byte(line);
        let geometry = self.geometry_of(doc, line, |r| around(r.row_of(head - start), 1));
        let row = geometry.row_of_affine(head - start, self.upstream());
        let (d, upstream) = if end {
            geometry.hit_row_affine(row, f32::INFINITY)
        } else {
            (geometry.row_start(row), false)
        };
        (start + d, upstream)
    }

    // ---- input ----------------------------------------------------------------

    fn handle_events(
        &mut self,
        ui: &Ui,
        doc: &mut Document,
        viewport: f32,
        parse: Option<&ParseOutput>,
    ) {
        let events = ui.input(|i| i.events.clone());
        for event in events {
            match event {
                Event::Text(text) if !self.read_only && self.preedit.is_empty() => {
                    self.insert(doc, &text, EditKind::Typing);
                }
                Event::Paste(text) if !self.read_only => {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    self.insert(doc, &text, EditKind::Other);
                }
                Event::Copy => {
                    let range = self.selection.range();
                    if !range.is_empty() {
                        ui.ctx().copy_text(doc.slice(range).into_owned());
                    }
                }
                Event::Cut if !self.read_only => {
                    let range = self.selection.range();
                    if !range.is_empty() {
                        ui.ctx().copy_text(doc.slice(range.clone()).into_owned());
                        self.delete(doc, range, EditKind::Other);
                    }
                }
                Event::Ime(ImeEvent::Preedit { text, .. }) if !self.read_only => {
                    // fcitx echoes the current preedit, including an empty
                    // one, on every frame once the cursor rectangle is set.
                    // Arming reveal for an unchanged echo scrolls the caret
                    // back on screen and undoes a wheel.
                    if text == self.preedit {
                        continue;
                    }
                    if self.preedit.is_empty() && !text.is_empty() {
                        let range = self.selection.range();
                        self.delete(doc, range, EditKind::Other);
                    }
                    self.preedit = text;
                    self.reveal_caret = REVEAL_FRAMES;
                }
                Event::Ime(ImeEvent::Commit(text)) if !self.read_only => {
                    self.preedit.clear();
                    self.insert(doc, &text, EditKind::Typing);
                }
                Event::Ime(ImeEvent::DeleteSurrounding {
                    before_chars,
                    after_chars,
                }) if !self.read_only => {
                    let mut range = self.selection.range();
                    for _ in 0..before_chars {
                        range.start = doc.prev_char_boundary(range.start);
                    }
                    for _ in 0..after_chars {
                        range.end = doc.next_char_boundary(range.end);
                    }
                    self.delete(doc, range, EditKind::Other);
                }
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } if self.preedit.is_empty() => {
                    self.handle_key(doc, key, modifiers, viewport, parse)
                }
                _ => {}
            }
        }
    }

    fn handle_key(
        &mut self,
        doc: &mut Document,
        key: Key,
        modifiers: Modifiers,
        viewport: f32,
        parse: Option<&ParseOutput>,
    ) {
        let shift = modifiers.shift;
        let mut from_table = false;
        if let Some((action, extend)) = self.keys.editor_gesture(key, modifiers)
            && self.run_editor_action(doc, parse, action, extend, &mut from_table)
        {
            return;
        }
        // A table chord that doesn't apply (no table here) keeps the key's
        // ordinary meaning, so Ctrl+Alt+Left still moves by word. An unbound
        // Ctrl chord does not: word motion is itself a binding.
        let word = from_table && modifiers.command;
        let range = self.selection.range();
        let head = self.selection.head;
        match key {
            Key::ArrowLeft if !shift && !range.is_empty() => self.move_to(doc, range.start, false),
            Key::ArrowRight if !shift && !range.is_empty() => self.move_to(doc, range.end, false),
            Key::ArrowLeft => {
                let target = if word {
                    motion::prev_word(doc, head)
                } else {
                    motion::prev_grapheme(doc, head)
                };
                self.move_to(doc, target, shift);
            }
            Key::ArrowRight => {
                let target = if word {
                    motion::next_word(doc, head)
                } else {
                    motion::next_grapheme(doc, head)
                };
                self.move_to(doc, target, shift);
            }
            Key::ArrowUp => self.move_vertical(doc, -1, shift),
            Key::ArrowDown => self.move_vertical(doc, 1, shift),
            Key::PageUp | Key::PageDown => {
                let rows = (viewport / self.text.row_height()).floor().max(1.0) as i32 - 1;
                let rows = if key == Key::PageUp { -rows } else { rows };
                self.move_vertical(doc, rows, shift);
            }
            Key::Home => {
                let (target, _) = self.row_edge(doc, false);
                self.move_to(doc, target, shift);
            }
            Key::End => {
                let (target, upstream) = self.row_edge(doc, true);
                self.move_to(doc, target, shift);
                self.upstream_at = upstream.then_some(target);
            }
            Key::Backspace | Key::Delete | Key::Enter | Key::Tab if self.read_only => {}
            Key::Backspace if !range.is_empty() => self.delete(doc, range, EditKind::Deleting),
            Key::Delete if !range.is_empty() => self.delete(doc, range, EditKind::Deleting),
            Key::Backspace => {
                let start = if word {
                    motion::prev_word(doc, head)
                } else {
                    motion::prev_grapheme(doc, head)
                };
                self.delete(doc, start..head, EditKind::Deleting);
            }
            Key::Delete => {
                let end = if word {
                    motion::next_word(doc, head)
                } else {
                    motion::next_grapheme(doc, head)
                };
                self.delete(doc, head..end, EditKind::Deleting);
            }
            Key::Enter => self.insert(doc, "\n", EditKind::Typing),
            Key::Tab if shift => self.outdent(doc),
            Key::Tab if self.selected_lines(doc).len() > 1 => self.indent(doc),
            Key::Tab => self.insert(doc, INDENT, EditKind::Typing),
            Key::Escape if !range.is_empty() => self.move_to(doc, head, false),
            _ => {}
        }
    }

    /// Runs a chord from the key table. False when a table action doesn't
    /// apply, so the key falls through; `from_table` says that's why.
    fn run_editor_action(
        &mut self,
        doc: &mut Document,
        parse: Option<&ParseOutput>,
        action: Action,
        extend: bool,
        from_table: &mut bool,
    ) -> bool {
        if self.read_only {
            match action {
                Action::SelectAll
                | Action::WordLeft
                | Action::WordRight
                | Action::DocumentStart
                | Action::DocumentEnd
                | Action::SelectWord
                | Action::SelectParagraph
                | Action::MatchBracket => {}
                Action::InsertRowAbove
                | Action::InsertRowBelow
                | Action::InsertColumnLeft
                | Action::InsertColumnRight
                | Action::DeleteRow
                | Action::DeleteColumn
                | Action::MoveRowUp
                | Action::MoveRowDown
                | Action::MoveColumnLeft
                | Action::MoveColumnRight
                | Action::FormatTable
                | Action::InsertTable => {
                    *from_table = true;
                    return false;
                }
                Action::Undo
                | Action::Redo
                | Action::Bold
                | Action::Italic
                | Action::Code
                | Action::Strikethrough
                | Action::Link
                | Action::ToggleTask
                | Action::Heading0
                | Action::Heading1
                | Action::Heading2
                | Action::Heading3
                | Action::Heading4
                | Action::Heading5
                | Action::Heading6
                | Action::DeleteWordLeft
                | Action::DeleteWordRight => return true,
                Action::CycleMode
                | Action::FocusCode
                | Action::FocusLive
                | Action::ToggleMinimap
                | Action::OpenFile
                | Action::Save
                | Action::SaveAs
                | Action::OpenFolder
                | Action::ToggleSidebar
                | Action::NewFile
                | Action::RecentFiles
                | Action::Back
                | Action::Forward
                | Action::Rename
                | Action::MoveToTrash
                | Action::Find
                | Action::Replace
                | Action::FindNext
                | Action::FindPrevious
                | Action::GoToLine
                | Action::SearchFolder
                | Action::PinSearchResult
                | Action::ToggleOutline
                | Action::NewFolder
                | Action::ShowKeys
                | Action::CloseTab
                | Action::TabNext
                | Action::TabPrevious
                | Action::TabLeft
                | Action::TabRight
                | Action::Tab1
                | Action::Tab2
                | Action::Tab3
                | Action::Tab4
                | Action::Tab5
                | Action::Tab6
                | Action::Tab7
                | Action::Tab8
                | Action::Tab9
                | Action::ReopenTab
                | Action::ShowSyntax
                | Action::OpenConfig
                | Action::ExportHtml
                | Action::CopyHtml
                | Action::ExportPdf
                | Action::ZoomIn
                | Action::ZoomOut
                | Action::ZoomReset
                | Action::CommandPalette
                | Action::QuickSwitcher
                | Action::Print => return false,
            }
        }
        if let Some(command) = tables::command(action) {
            if !self.markdown_shortcuts {
                *from_table = true;
                return false;
            }
            let Some(parse) = parse else {
                *from_table = true;
                return false;
            };
            match tables::run(doc, parse, self.selection.head, command) {
                (Some(plan), _) => {
                    self.apply_plan(doc, plan);
                    return true;
                }
                (None, true) => return true,
                (None, false) => {
                    *from_table = true;
                    return false;
                }
            }
        }
        let sel = self.selection;
        let range = sel.range();
        let head = sel.head;
        if let Some(level) = action.heading_level() {
            if !self.markdown_shortcuts {
                return false;
            }
            self.apply_plan(doc, commands::set_heading(doc, sel, level));
            return true;
        }
        match action {
            Action::Undo => self.undo(doc),
            Action::Redo => self.redo(doc),
            Action::Bold
            | Action::Italic
            | Action::Code
            | Action::Strikethrough
            | Action::Link
            | Action::ToggleTask
                if !self.markdown_shortcuts =>
            {
                return false;
            }
            Action::Bold => self.apply_plan(doc, commands::toggle_wrap(doc, sel, "**", &["__"])),
            Action::Italic => self.apply_plan(doc, commands::toggle_wrap(doc, sel, "*", &["_"])),
            Action::Code => self.apply_plan(doc, commands::toggle_wrap(doc, sel, "`", &[])),
            Action::Strikethrough => {
                self.apply_plan(doc, commands::toggle_wrap(doc, sel, "~~", &["~"]))
            }
            Action::Link => self.apply_plan(doc, commands::insert_link(doc, sel)),
            Action::ToggleTask => self.apply_plan(doc, commands::toggle_task(doc, sel)),
            Action::SelectAll => {
                self.selection = Selection {
                    anchor: 0,
                    head: doc.len(),
                };
                doc.seal_undo_step();
            }
            // Ctrl+Left with a selection collapses it, same as Left. The
            // word jump waits until the caret is alone.
            Action::WordLeft | Action::WordRight if !extend && !range.is_empty() => {
                let at = if action == Action::WordLeft {
                    range.start
                } else {
                    range.end
                };
                self.move_to(doc, at, false);
            }
            Action::WordLeft => self.move_to(doc, motion::prev_word(doc, head), extend),
            Action::WordRight => self.move_to(doc, motion::next_word(doc, head), extend),
            Action::DeleteWordLeft | Action::DeleteWordRight if !range.is_empty() => {
                self.delete(doc, range, EditKind::Deleting);
            }
            Action::DeleteWordLeft => {
                self.delete(doc, motion::prev_word(doc, head)..head, EditKind::Deleting);
            }
            Action::DeleteWordRight => {
                self.delete(doc, head..motion::next_word(doc, head), EditKind::Deleting);
            }
            Action::DocumentStart => self.move_to(doc, 0, extend),
            Action::DocumentEnd => self.move_to(doc, doc.len(), extend),
            Action::SelectWord => {
                let range = structure::word_range(doc, sel);
                self.place(
                    doc,
                    Selection {
                        anchor: range.start,
                        head: range.end,
                    },
                );
            }
            Action::SelectParagraph => {
                let range = structure::paragraph_range(doc, sel, parse);
                self.place(
                    doc,
                    Selection {
                        anchor: range.start,
                        head: range.end,
                    },
                );
            }
            Action::MatchBracket => {
                if let Some(at) = structure::bracket_target(doc, sel, parse) {
                    self.place(doc, Selection::caret(at));
                }
            }
            _ => return false,
        }
        true
    }

    /// Document offset under a screen position.
    fn offset_at(&mut self, doc: &Document, frame: Frame, pos: Pos2) -> usize {
        let y =
            self.lines.heights.anchor_y(self.lines.anchor) + f64::from(pos.y - frame.rect.top());
        let at = self.lines.heights.line_at(y);
        // `line_at` clamps past the document's bottom to the last line, which
        // may be folded (height 0.0). Never overwrite a folded line's height
        // or place the caret inside hidden text; map to the nearest visible
        // line instead.
        let (line, offset) = if self.folds.hides_line(doc, at.line) {
            if let Some(vis) = self.folds.visible_before(doc, at.line) {
                let height = self.line_height_of(doc, vis);
                self.lines.heights.set_measured(vis, height);
                (vis, height)
            } else if let Some(vis) = self.folds.visible_after(doc, at.line) {
                let height = self.line_height_of(doc, vis);
                self.lines.heights.set_measured(vis, height);
                (vis, 0.0)
            } else {
                self.hit_upstream = false;
                return doc.len();
            }
        } else {
            let height = self.line_height_of(doc, at.line);
            self.lines.heights.set_measured(at.line, height);
            (at.line, at.offset)
        };
        let row = (offset / self.text.row_height().max(1.0)) as usize;
        let geometry = self.geometry_of(doc, line, |_| around(row, 1));
        let (d, upstream) = geometry.hit_affine(vec2(pos.x - frame.text_left, offset));
        self.hit_upstream = upstream;
        doc.line_to_byte(line) + d
    }

    fn handle_pointer(&mut self, ui: &Ui, response: &Response, doc: &mut Document, frame: Frame) {
        let (pressed, down, pos, modifiers) = ui.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.pointer.interact_pos(),
                i.modifiers,
            )
        });
        let Some(pos) = pos else {
            return self.end_drag_if_released(down);
        };
        if pressed && response.hovered() {
            let hit = (!self.read_only)
                .then(|| {
                    self.marker_hits
                        .iter()
                        .find(|hit| hit.rect.contains(pos))
                        .map(|hit| (hit.body.clone(), hit.child))
                })
                .flatten();
            if let Some((body, child)) = hit {
                self.folds.toggle(body, child);
                self.lines.invalidate();
                self.fold_resync = true;
                self.drag = None;
                return;
            }
            let now = Instant::now();
            let count = match self.last_press {
                Some((t, p, n)) if now - t < MULTI_CLICK && p.distance(pos) < 4.0 => n % 3 + 1,
                _ => 1,
            };
            self.last_press = Some((now, pos, count));
            let at = self.offset_at(doc, frame, pos);
            let granularity = match count {
                1 => Granularity::Char,
                2 => Granularity::Word,
                _ => Granularity::Line,
            };
            let origin = match granularity {
                Granularity::Char => at..at,
                Granularity::Word => motion::word_at(doc, at),
                Granularity::Line => motion::line_at(doc, at),
            };
            self.upstream_at =
                (granularity == Granularity::Char && self.hit_upstream).then_some(at);
            if modifiers.shift && granularity == Granularity::Char {
                self.selection.head = at;
            } else {
                self.selection = Selection {
                    anchor: origin.start,
                    head: origin.end,
                };
            }
            self.drag = Some(Drag {
                granularity,
                origin,
            });
            self.preferred_x = None;
            self.preedit.clear();
            doc.seal_undo_step();
        } else if down && let Some(drag) = &self.drag {
            let (granularity, origin) = (drag.granularity, drag.origin.clone());
            // Drag past the top or bottom edge scrolls.
            let overshoot = if pos.y < frame.rect.top() {
                pos.y - frame.rect.top()
            } else if pos.y > frame.rect.bottom() {
                pos.y - frame.rect.bottom()
            } else {
                0.0
            };
            if overshoot != 0.0 {
                self.lines.anchor = self.lines.heights.scroll_by(
                    self.lines.anchor,
                    overshoot * 0.5,
                    frame.rect.height(),
                );
                ui.ctx().request_repaint();
                self.scrolled = true;
            }
            let at = self.offset_at(doc, frame, pos);
            // Word and line drags grow by whole units and keep the first one selected.
            let unit = match granularity {
                Granularity::Char => {
                    self.selection.head = at;
                    self.upstream_at = self.hit_upstream.then_some(at);
                    return self.end_drag_if_released(down);
                }
                Granularity::Word => motion::word_at(doc, at),
                Granularity::Line => motion::line_at(doc, at),
            };
            self.selection = if unit.start < origin.start {
                Selection {
                    anchor: origin.end,
                    head: unit.start,
                }
            } else {
                Selection {
                    anchor: origin.start,
                    head: unit.end.max(origin.end),
                }
            };
        }
        self.end_drag_if_released(down);
    }

    fn end_drag_if_released(&mut self, down: bool) {
        if !down {
            self.drag = None;
        }
    }

    fn scroll_caret_into_view(&mut self, ui: &Ui, doc: &Document, viewport: f32) {
        self.reveal_caret -= 1;
        let head = self.selection.head;
        let line = doc.byte_to_line(head);
        if self.folds.hides_line(doc, line) {
            self.reveal_caret = 0;
            return;
        }
        let height = self.line_height_of(doc, line);
        self.lines.heights.set_measured(line, height);
        let rel = head - doc.line_to_byte(line);
        let upstream = self.upstream();
        let caret = self
            .geometry_of(doc, line, |r| around(r.row_of(rel), 1))
            .caret_rect_affine(rel, CARET_WIDTH, upstream);
        let top = self.lines.heights.offset_of(line) + f64::from(caret.top());
        let bottom = top + f64::from(caret.height());
        let view_top = self.lines.heights.anchor_y(self.lines.anchor);
        if top < view_top {
            self.lines.anchor = self.lines.heights.line_at(top);
        } else if bottom > view_top + f64::from(viewport) {
            self.lines.anchor = self.lines.heights.line_at(bottom - f64::from(viewport));
        } else {
            self.reveal_caret = 0;
            return;
        }
        self.scrolled = true;
        if self.reveal_caret > 0 {
            ui.ctx().request_repaint();
        }
    }

    // ---- painting -------------------------------------------------------------

    /// Paints the visible lines; returns the caret rect if it is on screen.
    fn paint(
        &mut self,
        ui: &Ui,
        doc: &Document,
        parse: Option<&ParseOutput>,
        changes: Option<&LineChanges>,
        frame: Frame,
        focused: bool,
    ) -> Option<Rect> {
        let rect = frame.rect;
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, self.theme.background);

        let selection = self.selection.range();
        let caret_line = doc.byte_to_line(self.selection.head);
        let mut meshes = GlyphMeshes::default();
        let mut highlights = Vec::new();
        let mut colors = Vec::new();
        let mut caret = None;
        let mut y = rect.top() - self.lines.anchor.offset;
        let mut line = self.lines.anchor.line;
        self.marker_hits.clear();
        while y < rect.bottom() && line < doc.line_count() {
            if let Some(next) = self.folds.hidden_until(doc, line) {
                line = next;
                continue;
            }
            let range = doc.line_range(line);
            // A long line is never copied or shaped whole: only its rows
            // on screen are (see `long_line`).
            let long = self.long_rows(doc, line);
            let text = match long {
                Some(_) => Cow::Borrowed(""),
                None => doc.slice(range.clone()),
            };
            let row_h = self.text.row_height();
            let height = match &long {
                Some(rows) => rows.count() as f32 * row_h,
                None => self.text.line_height(&text),
            };
            self.lines.heights.set_measured(line, height);
            // The long line's rows inside the pane.
            let visible = long.as_ref().map(|rows| {
                let first = ((rect.top() - y) / row_h).floor().max(0.0) as usize;
                let last = ((rect.bottom() - y) / row_h).ceil().max(0.0) as usize + 1;
                first.min(rows.count())..last.min(rows.count())
            });
            if let Some(changes) = changes
                && !changes.is_empty()
            {
                let mark = if let Some(next) = self.folds.hidden_until(doc, line + 1) {
                    changes.summarize_range(line..=next - 1)
                } else {
                    changes.mark(line)
                };
                crate::gutter::paint_change_mark(
                    &painter,
                    rect.left() + 1.0,
                    y,
                    y + height,
                    rect,
                    mark,
                    &self.theme,
                );
            }
            if !self.read_only
                && let Some((body, child)) = self.marker_for(line)
            {
                let mark = if self.folds.covers(&body, child) {
                    "▸"
                } else {
                    "▾"
                };
                painter.text(
                    pos2(rect.left() + 6.0, y + height * 0.5),
                    Align2::LEFT_CENTER,
                    mark,
                    FontId::proportional(12.0),
                    self.theme.text,
                );
                self.marker_hits.push(MarkerHit {
                    rect: Rect::from_min_size(pos2(rect.left(), y), vec2(GUTTER_WIDTH, height)),
                    body,
                    child,
                });
            }
            if line == self.lines.anchor.line && self.lines.anchor.offset > height {
                self.lines.anchor.offset = height;
            }
            let origin = pos2(frame.text_left, y);

            let selected = selection.start <= range.end && selection.end > range.start;
            if (selected && !selection.is_empty()) || line == caret_line {
                let geometry = match &visible {
                    Some(rows) => {
                        let rows = rows.clone();
                        self.geometry_of(doc, line, |_| rows)
                    }
                    None => CodeLineGeometry::Normal(self.text.geometry(&text)),
                };
                if selected && !selection.is_empty() {
                    let local = selection.start.saturating_sub(range.start)
                        ..selection.end.min(range.end) - range.start;
                    let mut rects = Vec::new();
                    geometry.selection_rects(
                        local,
                        selection.end > range.end,
                        NEWLINE_WIDTH,
                        &mut rects,
                    );
                    highlights.extend(
                        rects
                            .into_iter()
                            .map(|r| r.translate(origin.to_vec2()))
                            .filter(|r| r.intersects(rect)),
                    );
                }
                if line == caret_line {
                    let r = geometry.caret_rect_affine(
                        self.selection.head - range.start,
                        CARET_WIDTH,
                        self.upstream(),
                    );
                    caret = Some(r.translate(origin.to_vec2()));
                }
            }
            // Each piece drawn: the whole line, or each long-line row on
            // screen as a line of its own, at its row.
            let pieces: Vec<(Range<usize>, f32)> = match (&long, &visible) {
                (Some(rows), Some(shown)) => shown
                    .clone()
                    .map(|i| {
                        let r = rows.range(i);
                        (range.start + r.start..range.start + r.end, i as f32 * row_h)
                    })
                    .collect(),
                _ => vec![(range.clone(), 0.0)],
            };
            let mut syntax_tokens = Vec::new();
            for (piece, dy) in pieces {
                colors.clear();
                if let Some(parse) = parse
                    && parse.map.len() == doc.len()
                {
                    for span in parse.map.spans_in(piece.clone()) {
                        let local = span.range.start.max(piece.start) - piece.start
                            ..span.range.end.min(piece.end) - piece.start;
                        if let Some(color) = self.theme.code_color(&span)
                            && !local.is_empty()
                        {
                            colors.push((local, color));
                        }
                    }
                } else if let Some(lang) = self.syntax_language {
                    syntax_tokens.clear();
                    if long.is_some() {
                        let row_text = doc.slice(piece.clone());
                        syntax::highlight_line_into(
                            lang,
                            &row_text,
                            LineState::Normal,
                            &mut syntax_tokens,
                        );
                    } else {
                        let incoming = self.syntax_state_for_line(doc, lang, line);
                        syntax::highlight_line_into(lang, &text, incoming, &mut syntax_tokens);
                    }
                    for (tok, kind) in &syntax_tokens {
                        colors.push((tok.clone(), kind.color(&self.theme)));
                    }
                }
                if long.is_some() {
                    // A grid row is already wrapped: drawn unwrapped, its
                    // glyphs stay on the cells the caret uses, hanging
                    // spaces included.
                    let row_text = doc.slice(piece);
                    let line = RichLine {
                        wrap_width: Some(UNWRAPPED),
                        ..RichLine::plain(&row_text)
                    };
                    let top_left = origin + vec2(0.0, dy);
                    self.text
                        .draw_rich(&mut meshes, line, top_left, self.theme.text, &colors, &[]);
                } else {
                    self.text.draw_line_colored(
                        &mut meshes,
                        &text,
                        origin,
                        self.theme.text,
                        &colors,
                    );
                }
            }
            y += height;
            line += 1;
        }
        for r in highlights {
            painter.rect_filled(r, 0.0, self.theme.selection);
        }
        if let Some(c) = caret
            && !self.preedit.is_empty()
        {
            // Composition text is drawn over the line, underlined, until committed.
            let preedit = self.preedit.clone();
            let width = self.text.geometry(&preedit).rows[0]
                .clusters
                .last()
                .map_or(0.0, |c| c.x + c.w);
            let bg = Rect::from_min_size(c.min, vec2(width, c.height()));
            painter.rect_filled(bg, 0.0, self.theme.background);
            self.text
                .draw_line(&mut meshes, &preedit, c.min, self.theme.text);
            painter.hline(bg.x_range(), bg.bottom() - 1.0, (1.0, self.theme.caret));
        }
        self.text.end_frame(meshes, &painter);
        if focused && let Some(c) = caret {
            painter.rect_filled(c, 0.0, self.theme.caret);
        }
        self.lines.paint_scrollbar(
            &painter,
            Rect::from_min_max(pos2(frame.bar_left, rect.top()), rect.max),
            &self.theme,
        );
        if let Some(r) = frame.minimap {
            self.paint_minimap(&painter, ui, doc, parse, r);
        }
        caret.filter(|c| rect.intersects(*c))
    }

    /// One bar per source line in the minimap's window: indent to length,
    /// colored by the syntax the line starts with.
    fn paint_minimap(
        &self,
        painter: &egui::Painter,
        ui: &Ui,
        doc: &Document,
        parse: Option<&ParseOutput>,
        rect: Rect,
    ) {
        /// Characters across the minimap's full width.
        const COLUMNS: f32 = 100.0;
        let heights = &self.lines.heights;
        if heights.is_empty() {
            return;
        }
        let m = self.lines.minimap(rect, self.viewport);
        m.paint_background(painter, self.theme.mini_background);
        let parse = parse.filter(|p| p.map.len() == doc.len());
        let (top, bottom) = m.window();
        let mut line = heights.line_at(top).line;
        let mut y = heights.offset_of(line);
        while y < bottom && line < doc.line_count().min(heights.len()) {
            let h = f64::from(heights.height(line));
            if h == 0.0 {
                line += 1;
                continue;
            }
            let (mut indent, mut indent_bytes, mut len) = (0.0f32, 0, 0.0f32);
            let mut in_indent = true;
            for c in doc.rope().line(line).chars().take(COLUMNS as usize) {
                if c == '\n' {
                    break;
                }
                let w = if c == '\t' { 4.0 } else { 1.0 };
                if in_indent && c.is_whitespace() {
                    indent += w;
                    indent_bytes += c.len_utf8();
                } else {
                    in_indent = false;
                }
                len += w;
            }
            if len > indent {
                let start = doc.line_to_byte(line) + indent_bytes;
                let color = if let Some(p) = parse {
                    p.map
                        .spans_in(start..start + 1)
                        .into_iter()
                        .next()
                        .and_then(|s| self.theme.code_color(&s))
                        .map_or(self.theme.mini_text, |c| c.gamma_multiply(0.55))
                } else if let Some(lang) = self.syntax_language {
                    let line_range = doc.line_range(line);
                    let end = line_range
                        .end
                        .min(doc.floor_char_boundary(line_range.start.saturating_add(256)));
                    let sample = doc.slice(line_range.start..end);
                    let state = self
                        .syntax_states
                        .get(line)
                        .copied()
                        .unwrap_or(LineState::Normal);
                    let (tokens, _) = syntax::highlight_line(lang, &sample, state);
                    tokens
                        .first()
                        .map(|(_, k)| k.color(&self.theme).gamma_multiply(0.55))
                        .unwrap_or(self.theme.mini_text)
                } else {
                    self.theme.mini_text
                };
                m.bar(
                    painter,
                    y + h * 0.2,
                    h * 0.6,
                    (indent / COLUMNS, len.min(COLUMNS) / COLUMNS),
                    color,
                );
            }
            y += h;
            line += 1;
        }
        let fill = if ui.rect_contains_pointer(rect) {
            self.theme.mini_viewport_hover
        } else {
            self.theme.mini_viewport
        };
        m.paint_viewport(painter, fill, self.theme.mini_viewport_edge);
    }

    /// Returns the incoming multi-line syntax state at `line`, caching states
    /// lazily up to `MAX_SYNTAX_STATE_LINES`.
    fn syntax_state_for_line(&mut self, doc: &Document, lang: Language, line: usize) -> LineState {
        if line > MAX_SYNTAX_STATE_LINES {
            return LineState::Normal;
        }
        if self.syntax_cache_epoch != doc.epoch() || self.syntax_cache_lang != Some(lang) {
            self.syntax_states.clear();
            self.syntax_cache_epoch = doc.epoch();
            self.syntax_cache_lang = Some(lang);
        }
        if self.syntax_states.is_empty() {
            self.syntax_states.push(LineState::Normal);
        }
        let mut scratch = Vec::new();
        while self.syntax_states.len() <= line {
            let prev_line = self.syntax_states.len() - 1;
            let state = self.syntax_states[prev_line];
            let range = doc.line_range(prev_line);
            let next = if range.len() > LONG_LINE {
                LineState::Normal
            } else {
                let text = doc.slice(range);
                scratch.clear();
                syntax::highlight_line_into(lang, &text, state, &mut scratch)
            };
            self.syntax_states.push(next);
        }
        self.syntax_states[line]
    }
}

/// A fold still names whole lines. `end` may be the document's end.
fn hidden_range_maps(doc: &Document, range: &Range<usize>) -> bool {
    if range.is_empty() || range.end > doc.len() {
        return false;
    }
    if !doc.is_char_boundary(range.start) || !doc.is_char_boundary(range.end) {
        return false;
    }
    if doc.line_to_byte(doc.byte_to_line(range.start)) != range.start {
        return false;
    }
    range.end == doc.len() || doc.line_to_byte(doc.byte_to_line(range.end)) == range.end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_rows_survive_edits_elsewhere_but_not_in_their_line() {
        let line = "word ".repeat(20_000);
        let mut doc = Document::from_text(&format!("top\n{line}\nbottom\n"));
        let mut entry = LongRows {
            epoch: doc.epoch(),
            range: doc.line_range(1),
            cols: 80,
            rows: std::rc::Rc::new(Rows::wrap([""], 80)),
        };
        let edit = |doc: &mut Document, e: Edit| {
            let caret = Selection::caret(0);
            doc.apply(vec![e], caret, caret, EditKind::Typing).unwrap();
        };
        // A line added above and text typed below: the rows still hold.
        edit(&mut doc, Edit::insert(0, "x\n"));
        let len = doc.len();
        edit(&mut doc, Edit::insert(len, "tail"));
        assert!(entry.catch_up(&doc));
        assert_eq!(entry.range, doc.line_range(2));
        // An edit in the line itself, or at its end, makes them stale.
        let mut at_end = LongRows {
            epoch: doc.epoch(),
            range: entry.range.clone(),
            cols: 80,
            rows: entry.rows.clone(),
        };
        edit(&mut doc, Edit::insert(entry.range.start + 10, "y"));
        assert!(!entry.catch_up(&doc));
        let end = doc.line_range(2).end;
        at_end.range = doc.line_range(2);
        at_end.epoch = doc.epoch();
        edit(&mut doc, Edit::insert(end, "z"));
        assert!(!at_end.catch_up(&doc));
    }

    /// `# One\nbody one\n# Two\nbody two\n`, with each body folded.
    fn two_folds() -> (CodeView, Document) {
        let ctx = egui::Context::default();
        let mut view = CodeView::new(&ctx, Id::unique("fold-ends"));
        let doc = Document::from_text("# One\nbody one\n# Two\nbody two\n");
        assert_eq!(doc.slice(6..15).as_ref(), "body one\n");
        assert_eq!(doc.slice(21..30).as_ref(), "body two\n");
        view.folds.toggle(6..15, None);
        view.folds.toggle(21..30, None);
        (view, doc)
    }

    #[test]
    fn place_opens_a_fold_at_each_end() {
        let (mut view, mut doc) = two_folds();
        // Head's fold is the one `||` used to open and then skip past.
        view.place(
            &mut doc,
            Selection {
                anchor: 21,
                head: 6,
            },
        );
        assert!(view.folds.ranges().is_empty(), "{:?}", view.folds.ranges());

        view.folds.toggle(6..15, None);
        view.folds.toggle(21..30, None);
        view.place(
            &mut doc,
            Selection {
                anchor: 6,
                head: 21,
            },
        );
        assert!(view.folds.ranges().is_empty(), "{:?}", view.folds.ranges());
    }

    #[test]
    fn move_to_opens_the_anchor_fold_when_the_head_fold_opens() {
        let (mut view, mut doc) = two_folds();
        view.selection = Selection { anchor: 6, head: 6 };
        view.move_to(&mut doc, 21, true);
        assert!(view.folds.ranges().is_empty(), "{:?}", view.folds.ranges());
    }

    #[test]
    fn a_reload_keeps_folds_that_still_cover_whole_lines() {
        let (mut view, doc) = two_folds();
        let ranges = view.hidden_ranges().to_vec();
        view.reset();
        assert!(view.hidden_ranges().is_empty());
        view.restore_hidden_ranges(&ranges, &doc);
        assert!(
            view.hidden_ranges().is_empty(),
            "a reload does not hide lines before the parse agrees"
        );
        view.settle_restored_folds(&[6..15, 21..30]);
        assert_eq!(view.hidden_ranges(), ranges.as_slice());

        // The last heading's body now runs through the extra line, so that
        // fold is no longer the same range. The first heading's body is.
        let more = Document::from_text(&format!("{}more\n", doc.slice(0..doc.len())));
        view.restore_hidden_ranges(&ranges, &more);
        assert!(view.hidden_ranges().is_empty());
        view.settle_restored_folds(&[6..15, 21..more.len()]);
        assert_eq!(view.hidden_ranges(), std::slice::from_ref(&(6..15)));

        // An empty body is not a fold, and neither is a range the parse
        // does not name.
        view.restore_hidden_ranges(&ranges, &doc);
        view.settle_restored_folds(&[6..6, 21..21]);
        assert!(view.hidden_ranges().is_empty());

        let shifted = Document::from_text(&format!("x{}", doc.slice(0..doc.len())));
        view.restore_hidden_ranges(&ranges, &shifted);
        assert!(
            view.hidden_ranges().is_empty(),
            "a byte inserted above the fold drops it"
        );
        view.settle_restored_folds(&[7..16, 22..31]);
        assert!(
            view.hidden_ranges().is_empty(),
            "a range that is not on whole lines is not restored later"
        );

        view.restore_hidden_ranges(&ranges, &doc);
        view.reset();
        view.settle_restored_folds(&[6..15, 21..30]);
        assert!(
            view.hidden_ranges().is_empty(),
            "reset drops a restore that has not been applied"
        );
    }

    fn init_code_view(view: &mut CodeView, doc: &Document) {
        view.text.begin_frame(
            TextConfig {
                monospace: true,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(400.0),
            },
            1.0,
        );
        view.sync(doc, false);
        view.apply_fold_heights(doc);
    }

    #[test]
    fn delete_at_end_of_folded_heading_keeps_heading_visible_and_undo_clean() {
        let ctx = egui::Context::default();
        let mut view = CodeView::new(&ctx, Id::unique("fold-del"));
        let mut doc = Document::from_text("# One\nbody one\nbody two\n");
        view.folds.toggle(6..24, None);
        init_code_view(&mut view, &doc);
        assert!(view.folds.hides_line(&doc, 1));
        assert_eq!(view.lines.heights.height(1), 0.0);

        view.selection = Selection::caret(5);
        view.delete(&mut doc, 5..6, EditKind::Deleting);
        assert!(!view.folds.hides_line(&doc, 0), "heading must stay visible");
        assert!(view.folds.ranges().is_empty(), "joined fold must open");
        assert!(
            view.lines.heights.height(0) > 0.0 && view.lines.heights.height(1) > 0.0,
            "unfolded lines must regain non-zero height"
        );

        view.undo(&mut doc);
        assert_eq!(
            doc.slice(0..doc.len()).as_ref(),
            "# One\nbody one\nbody two\n"
        );
        assert!(!view.folds.hides_line(&doc, 0));
    }

    #[test]
    fn undo_into_closed_fold_reveals_fold_and_caret() {
        let ctx = egui::Context::default();
        let mut view = CodeView::new(&ctx, Id::unique("fold-undo"));
        let mut doc = Document::from_text("# One\nbody one\n");
        init_code_view(&mut view, &doc);

        // Edit inside the body, then close the fold and move caret to line 0.
        view.lines.heights.set_measured(0, 42.0);
        view.selection = Selection::caret(10);
        view.insert(&mut doc, "!", EditKind::Typing);
        assert_eq!(doc.slice(0..doc.len()).as_ref(), "# One\nbody! one\n");
        view.folds.toggle(6..doc.len(), None);
        view.apply_fold_heights(&doc);
        view.selection = Selection::caret(0);
        assert!(view.folds.hides_line(&doc, 1));
        assert_eq!(view.lines.heights.height(1), 0.0);

        // Undo moves the caret back into line 1 and must open the fold without
        // throwing away measured heights outside the fold.
        view.undo(&mut doc);
        let caret_line = doc.byte_to_line(view.selection.head);
        assert_eq!(caret_line, 1);
        assert!(!view.folds.hides_line(&doc, caret_line));
        assert!(view.folds.ranges().is_empty());
        assert!(view.lines.heights.height(1) > 0.0);
        assert!(view.lines.heights.is_measured(0));
        assert_eq!(view.lines.heights.height(0), 42.0);
    }

    #[test]
    fn clicking_below_folded_final_section_does_not_corrupt_height_cache() {
        let ctx = egui::Context::default();
        let mut view = CodeView::new(&ctx, Id::unique("fold-below"));
        // Final line is folded (no trailing empty line past the fold).
        let doc = Document::from_text("# End\nhidden 1\nhidden 2");
        view.folds.toggle(6..doc.len(), None);
        init_code_view(&mut view, &doc);
        assert_eq!(view.lines.heights.height(1), 0.0);
        assert_eq!(view.lines.heights.height(2), 0.0);

        let frame = Frame {
            rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 400.0)),
            text_left: 16.0,
            text_right: 480.0,
            bar_left: 486.0,
            minimap: None,
        };
        // Click well below the visible heading (into empty space past EOF).
        let at = view.offset_at(&doc, frame, pos2(100.0, 250.0));
        assert_eq!(
            doc.byte_to_line(at),
            0,
            "click below folded final section must land on visible heading, got byte {at}"
        );
        assert_eq!(
            view.lines.heights.height(1),
            0.0,
            "folded line 1 height must remain 0.0"
        );
        assert_eq!(
            view.lines.heights.height(2),
            0.0,
            "folded line 2 height must remain 0.0"
        );
    }

    #[test]
    fn sync_rebuilt_clears_stale_folds_on_epoch_change() {
        let ctx = egui::Context::default();
        let mut view = CodeView::new(&ctx, Id::unique("fold-rebuilt"));
        let mut doc = Document::from_text("# One\nbody one\nbody two\n");
        view.folds.toggle(6..doc.len(), None);
        init_code_view(&mut view, &doc);
        assert!(view.folds.hides_line(&doc, 1));
        assert_eq!(view.lines.heights.height(1), 0.0);

        // Invalidating on the same epoch (resize/zoom) must keep folds.
        view.lines.invalidate();
        view.sync(&doc, false);
        assert!(view.folds.hides_line(&doc, 1));
        assert_eq!(view.lines.heights.height(1), 0.0);

        // Edits whose log entries were discarded trigger Synced::Rebuilt on an
        // epoch change and must drop stale folds instead of zeroing wrong lines.
        doc.apply(
            vec![Edit::replace(0..doc.len(), "plain 0\nplain 1\nplain 2\n")],
            Selection::caret(0),
            Selection::caret(0),
            EditKind::Other,
        )
        .unwrap();
        let epoch = doc.epoch();
        doc.log_mut().discard_through(epoch);
        view.sync(&doc, false);
        assert!(
            view.folds.ranges().is_empty(),
            "stale folds must clear on Synced::Rebuilt"
        );
        assert!(
            view.lines.heights.height(1) > 0.0,
            "line 1 must not be zeroed by stale folds"
        );
    }

    #[test]
    fn ime_delete_surrounding_preserves_undo_selection_before() {
        let ctx = egui::Context::default();
        let mut view = CodeView::new(&ctx, Id::unique("ime-del-surr"));
        let mut doc = Document::from_text("hello world!");
        let original = Selection {
            anchor: 6,
            head: 11,
        };
        view.set_selection(original);

        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 300.0))),
            ..Default::default()
        };
        // Focus the code view first.
        let mut out = ctx.run_ui(input.clone(), |ui| {
            view.request_focus(ui.ctx());
            view.show(ui, &mut doc, None, None);
        });
        out.textures_delta.clear();

        input.events = vec![Event::Ime(ImeEvent::DeleteSurrounding {
            before_chars: 1,
            after_chars: 1,
        })];
        let mut out = ctx.run_ui(input, |ui| {
            view.show(ui, &mut doc, None, None);
        });
        out.textures_delta.clear();

        assert_eq!(doc.slice(0..doc.len()).as_ref(), "hello");
        assert_eq!(view.selection(), Selection::caret(5));

        view.undo(&mut doc);
        assert_eq!(doc.slice(0..doc.len()).as_ref(), "hello world!");
        assert_eq!(view.selection(), original);
    }
}
