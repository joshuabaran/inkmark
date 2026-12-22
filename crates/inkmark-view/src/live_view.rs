//! The rendered pane: leaf blocks laid out as rich text, Markdown syntax
//! hidden except on the caret's line. Navigable but read-only for now; edits
//! arrive with source-patching in M4.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use egui::output::IMEOutput;
use egui::{
    Align2, Color32, CursorIcon, Event, FontId, IMEPurpose, Id, ImeEvent, Key, Modifiers, Pos2,
    Rect, Response, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};
use inkmark_buffer::{Bias, Document, Edit, EditKind, LineChanges, Selection};
use inkmark_parse::{
    BlockKind, Leaf, ParseOutput, ParseState, SourceMap, SpanKind, Style, Syntax, leaf_images,
};
use inkmark_text::{
    GlyphMeshes, LineGeometry, RichLine, ScrollAnchor, SharedFonts, TextConfig, TextRenderer,
};

use crate::commands::{self, EditPlan, EnterContext};
use crate::images::{ImageCache, ImageSlot};
use crate::keys::{self, Action};
use crate::lines::{self, LineIndex, SCROLLBAR_WIDTH, ScrollPos, Synced};
use crate::live_layout::{self, LeafLayout, LeafStyle, Reveal};
use crate::motion;
use crate::tables;
use crate::theme::{self, Theme};

const PADDING: f32 = 28.0;
const QUOTE_INDENT: f32 = 22.0;
const ITEM_INDENT: f32 = 28.0;
/// Room for a footnote definition's `[label]` in the margin.
const FOOTNOTE_INDENT: f32 = 44.0;
const CODE_PAD: f32 = 10.0;
const CARET_WIDTH: f32 = 2.0;
const NEWLINE_WIDTH: f32 = 6.0;
/// Space between a paragraph's text and an image below it.
const IMAGE_GAP: f32 = 6.0;
/// Table cell padding and the space above and below a table.
const CELL_PAD_X: f32 = 10.0;
const CELL_PAD_Y: f32 = 5.0;
const TABLE_PAD: f32 = 6.0;
/// Narrowest a table column gets before its text wraps.
const MIN_COLUMN: f32 = 48.0;
const REVEAL_FRAMES: u8 = 3;
/// Height of a blank source line, in rows.
const BLANK_LINE: f32 = 0.6;
const CELL_CACHE_CAP: usize = 16_384;
const CELL_CACHE_MAX_BYTES: usize = 1024;
const TABLE_CACHE_CAP: usize = 8;

/// Laid-out text: a leaf's (or a table cell's) display segments.
struct Body {
    layout: LeafLayout,
    seg_tops: Vec<f32>,
    geometry: Vec<LineGeometry>,
    /// The source bytes it shows.
    range: Range<usize>,
    /// Width it was wrapped at: drawing must use the same layout.
    wrap: f32,
}

impl Body {
    /// The segment at height `y` (from the body's top).
    fn segment_at(&self, y: f32) -> usize {
        self.seg_tops.iter().rposition(|&t| t <= y).unwrap_or(0)
    }

    /// Caret rect for source offset `at`, from the body's top-left.
    /// `upstream`: at a mid-word wrap, at the end of the row before.
    fn caret_rect(&self, at: usize, upstream: bool) -> Rect {
        let (seg, d) = self.layout.display_pos(at);
        self.geometry[seg]
            .caret_rect_affine(d, CARET_WIDTH, upstream)
            .translate(vec2(0.0, self.seg_tops[seg]))
    }

    /// Source offset at `local` (from the body's top-left), and whether it
    /// is the end of a mid-word-wrapped row (upstream).
    fn hit(&self, local: Vec2) -> (usize, bool) {
        let seg = self.segment_at(local.y);
        let at = vec2(local.x, local.y - self.seg_tops[seg]);
        let (d, upstream) = self.geometry[seg].hit_affine(at);
        if let Some(src) =
            crate::math::formula_hit(&self.layout.segments[seg], &self.geometry[seg], at, d)
        {
            return (src, false);
        }
        (self.layout.source_pos(seg, d), upstream)
    }

    /// Start or end of the visual row holding `at` (on the row before at a
    /// wrap point when `upstream`), and whether that end is upstream.
    fn row_edge(&self, at: usize, end: bool, upstream: bool) -> (usize, bool) {
        let (seg, d) = self.layout.display_pos(at);
        let g = &self.geometry[seg];
        let row = g.row_of_affine(d, upstream);
        let (d, upstream) = if end {
            g.hit_row_affine(row, f32::INFINITY)
        } else {
            (g.rows[row].start, false)
        };
        (self.layout.source_pos(seg, d), upstream)
    }

    /// Widest visual row, for table column sizing and alignment.
    fn width(&self) -> f32 {
        self.geometry
            .iter()
            .flat_map(|g| g.rows.iter())
            .filter_map(|r| r.clusters.last().map(|c| c.x + c.w))
            .fold(0.0, f32::max)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Center,
    Right,
}

/// A GFM table laid out as a grid. Coordinates are from the table's
/// top-left (the leaf's text origin).
struct Grid {
    cells: Vec<GridCell>,
    row_cells: Vec<Range<usize>>,
    col_x: Vec<f32>,
    col_w: Vec<f32>,
    row_y: Vec<f32>,
    row_h: Vec<f32>,
    has_head: bool,
    sorted_cells: bool,
}

struct GridCell {
    block: inkmark_parse::Block,
    body: OnceCell<Body>,
    /// Where the cell's text starts.
    origin: Vec2,
    wrap: f32,
}

#[derive(Clone, Copy)]
struct WrappedMetrics {
    inner_bits: u32,
    width: f32,
    height: f32,
}

#[derive(Clone, Copy)]
struct CellMetrics {
    natural_width: f32,
    max_word: f32,
    single_line_height: f32,
    wrapped: Option<WrappedMetrics>,
}

#[derive(Default)]
struct CellCache {
    body: HashMap<String, CellMetrics>,
    header: HashMap<String, CellMetrics>,
}

impl CellCache {
    fn map(&self, is_head: bool) -> &HashMap<String, CellMetrics> {
        if is_head { &self.header } else { &self.body }
    }

    fn map_mut(&mut self, is_head: bool) -> &mut HashMap<String, CellMetrics> {
        if is_head {
            &mut self.header
        } else {
            &mut self.body
        }
    }

    fn clear(&mut self) {
        self.body.clear();
        self.header.clear();
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct TableCacheKey {
    epoch: u64,
    doc_len: usize,
    parse_revision: u64,
    blocks_len: usize,
    range_start: usize,
    range_end: usize,
    avail_bits: u32,
    reveal: Option<(usize, usize, usize)>,
    math_caret: Option<usize>,
}

impl Grid {
    fn width(&self) -> f32 {
        self.col_x
            .last()
            .zip(self.col_w.last())
            .map_or(0.0, |(x, w)| x + w)
    }

    fn height(&self) -> f32 {
        self.row_y
            .last()
            .zip(self.row_h.last())
            .map_or(0.0, |(y, h)| y + h)
    }

    /// The cell showing source offset `at` (or the nearest one after it).
    fn cell_for(&self, at: usize) -> Option<&GridCell> {
        if self.sorted_cells {
            let i = self.cells.partition_point(|c| c.block.range.end < at);
            self.cells.get(i).or_else(|| self.cells.last())
        } else {
            self.cells
                .iter()
                .find(|c| c.block.range.start <= at && at <= c.block.range.end)
                .or_else(|| self.cells.iter().find(|c| c.block.range.start >= at))
                .or_else(|| self.cells.last())
        }
    }

    /// The cell under `local`: by row, then by column.
    fn cell_at(&self, local: Vec2) -> Option<&GridCell> {
        if self.cells.is_empty() || self.row_y.is_empty() {
            return self.cells.last();
        }
        let row = self
            .row_y
            .partition_point(|&y| y <= local.y)
            .saturating_sub(1);
        let col = self
            .col_x
            .partition_point(|&x| x <= local.x)
            .saturating_sub(1);
        let left = self.col_x.get(col).copied().unwrap_or(0.0);
        let range = self.row_cells.get(row).cloned().unwrap_or(0..0);
        self.cells[range]
            .iter()
            .min_by(|a, b| {
                (a.origin.x - left)
                    .abs()
                    .total_cmp(&(b.origin.x - left).abs())
            })
            .or_else(|| self.cells.last())
    }
}

/// A leaf block laid out for this frame.
struct Placed {
    leaf: Leaf,
    body: Body,
    /// Set for tables: the grid replaces `body` for drawing and hit-testing.
    table: Option<Rc<Grid>>,
    first_line: usize,
    last_line: usize,
    /// Text left edge, from the pane's content left.
    indent: f32,
    /// An image-only paragraph away from the caret shows just its images.
    text_hidden: bool,
    images: Vec<PlacedImage>,
    height: f32,
}

/// An image below a leaf's text, in leaf coordinates.
struct PlacedImage {
    top: f32,
    size: Vec2,
    slot: ImageSlot,
    dest: String,
}

#[derive(Clone, Copy)]
struct Frame {
    rect: Rect,
    /// Content left edge and width (inside padding, left of the scrollbar).
    left: f32,
    width: f32,
}

pub struct LiveView {
    id: Id,
    text: TextRenderer,
    lines: LineIndex,
    selection: Selection,
    preferred_x: Option<f32>,
    reveal_caret: u8,
    scrolled: bool,
    focused: bool,
    dragging: bool,
    /// IME composition shown at the caret until committed.
    preedit: String,
    /// Per-pane minimap toggle; survives mode switches with the view.
    pub show_minimap: bool,
    /// Whether leaving an edited table re-pads its columns.
    pub format_tables_on_leave: bool,
    /// The caret moved since the last edit: start a new undo step.
    seal_undo: bool,
    /// A short explanation for a key that did nothing, for the status bar.
    hint: Option<&'static str>,
    /// A link was Ctrl+clicked at this offset; the app follows it.
    follow: Option<crate::LinkClick>,
    /// The table the caret is in: its start, and its text when the caret
    /// came in. Leaving it changed re-pads it when `format_tables_on_leave` is enabled.
    table_visit: Option<(usize, String)>,
    /// Colors, refreshed from the context every frame.
    theme: std::sync::Arc<Theme>,
    /// The caret at this offset is at the end of a row that wrapped
    /// mid-word (End, or a click past the row), not the start of the next
    /// row. Stale as soon as the caret is anywhere else.
    upstream_at: Option<usize>,
    /// Whether the last `offset_at` hit was such a row end.
    hit_upstream: bool,
    /// The selection was set from outside in current offsets: don't map it
    /// through edits on the next sync.
    selection_current: bool,
    /// A scroll position set from outside, applied after the next sync.
    pending_scroll: Option<ScrollPos>,
    /// Lines whose block an edit changed while it was measured. The next
    /// settle lays each of those blocks out again, wherever it is, so a
    /// block never keeps a height from before the edit. Blocks the view
    /// hasn't reached stay estimated; nothing walks from the top.
    remeasure: Vec<usize>,
    /// Task checkboxes drawn last frame: hit area, source offset of the
    /// `[ ]` marker, checked.
    checkboxes: Vec<(Rect, usize, bool)>,
    /// Copy buttons on fenced code blocks drawn last frame: hit area and block
    /// source range.
    copy_buttons: Vec<(Rect, Range<usize>)>,
    /// Most recently copied fenced code block and when it was copied, for brief
    /// "Copied" feedback on the button.
    copied_block: Option<(Range<usize>, Instant)>,
    /// Created on the first frame, when an egui context is at hand.
    images: Option<ImageCache>,
    /// Tab that owns the images this view has asked for.
    image_user: u64,
    /// Formula drawings for the live pane. The document bytes are not rewritten.
    math: crate::math::MathCache,
    /// Context of the frame being drawn, so a formula texture can be uploaded.
    ctx: Option<egui::Context>,
    pub font_size: f32,
    pub line_height: f32,
    /// Shortcuts, shared with the code pane and the app shell.
    keys: keys::KeyMap,
    frame_placed: HashMap<Range<usize>, Rc<Placed>>,
    frame_placed_guard: Option<(u64, Selection, bool, u32)>,
    parse_revision: u64,
    table_cache: HashMap<TableCacheKey, Rc<Grid>>,
    cell_cache: CellCache,
}

impl LiveView {
    pub fn new(ctx: &egui::Context, id: Id) -> Self {
        Self::with_fonts(inkmark_text::Fonts::shared(ctx), id)
    }

    pub fn with_fonts(fonts: SharedFonts, id: Id) -> Self {
        Self {
            id,
            text: TextRenderer::with_fonts(fonts),
            lines: LineIndex::new(),
            selection: Selection::default(),
            preferred_x: None,
            reveal_caret: 0,
            scrolled: false,
            focused: false,
            dragging: false,
            preedit: String::new(),
            show_minimap: true,
            format_tables_on_leave: false,
            seal_undo: false,
            hint: None,
            follow: None,
            table_visit: None,
            theme: std::sync::Arc::new(Theme::dark()),
            upstream_at: None,
            hit_upstream: false,
            selection_current: false,
            pending_scroll: None,
            remeasure: Vec::new(),
            checkboxes: Vec::new(),
            copy_buttons: Vec::new(),
            copied_block: None,
            images: None,
            image_user: 0,
            math: crate::math::MathCache::default(),
            ctx: None,
            font_size: 16.0,
            line_height: 26.0,
            keys: keys::KeyMap::builtin(),
            frame_placed: HashMap::new(),
            frame_placed_guard: None,
            parse_revision: 0,
            table_cache: HashMap::new(),
            cell_cache: CellCache::default(),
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

    /// A link click since the last call. `pin` is a middle click.
    pub fn take_follow(&mut self) -> Option<crate::LinkClick> {
        self.follow.take()
    }

    /// Why the last key did nothing, if it's not obvious. Taken once.
    pub fn take_hint(&mut self) -> Option<&'static str> {
        self.hint.take()
    }

    pub fn selection(&self) -> Selection {
        self.selection
    }

    /// The height currently stored for `line`.
    pub fn measured_height(&self, line: usize) -> f32 {
        if line < self.lines.heights.len() {
            self.lines.heights.height(line)
        } else {
            0.0
        }
    }

    /// Whether `line` has a laid-out height rather than an estimate.
    pub fn line_measured(&self, line: usize) -> bool {
        line < self.lines.heights.len() && self.lines.heights.is_measured(line)
    }

    /// The top of the view: a source line and how far into its stored
    /// height the view starts, in points.
    pub fn view_top(&self) -> (usize, f32) {
        (self.lines.anchor.line, self.lines.anchor.offset)
    }

    pub fn set_selection(&mut self, selection: Selection) {
        self.selection = selection;
        self.selection_current = true;
        self.preferred_x = None;
        self.reveal_caret = REVEAL_FRAMES;
    }

    /// Shows `selection` without scrolling to it (mirroring the other pane).
    pub fn mirror_selection(&mut self, selection: Selection) {
        self.selection = selection;
        self.selection_current = true;
    }

    /// Uses `cache` instead of starting another decoder thread. `user` is
    /// this tab, so closing it can drop images nobody else is showing.
    pub fn share_images(&mut self, cache: ImageCache, user: u64) {
        self.images = Some(cache);
        self.image_user = user;
    }

    /// Drops shaped lines. The scroll anchor and measured heights stay.
    pub fn release_line_cache(&mut self) {
        self.text.release_line_cache();
        self.clear_table_caches();
    }

    fn clear_table_caches(&mut self) {
        self.table_cache.clear();
        self.cell_cache.clear();
    }

    fn sync_parse_revision(&mut self, state: &ParseState) {
        let rev = state.revision();
        if rev != self.parse_revision {
            self.parse_revision = rev;
            self.table_cache.clear();
        }
    }

    /// Estimated bytes in the shaped-line cache.
    pub fn cached_line_bytes(&self) -> usize {
        self.text.cached_line_bytes()
    }

    pub fn reset(&mut self) {
        self.lines.reset();
        self.remeasure.clear();
        self.checkboxes.clear();
        self.copy_buttons.clear();
        self.copied_block = None;
        self.table_visit = None;
        self.selection = Selection::default();
        self.preferred_x = None;
        self.preedit.clear();
        self.dragging = false;
        self.scrolled = false;
        self.seal_undo = false;
        self.hint = None;
        self.follow = None;
        self.upstream_at = None;
        self.hit_upstream = false;
        self.selection_current = false;
        self.pending_scroll = None;
        // A leftover reveal would scroll the new text to the caret and drop
        // a scroll position restored after this reset.
        self.reveal_caret = 0;
        self.frame_placed_guard = None;
        self.frame_placed.clear();
        self.parse_revision = 0;
        self.clear_table_caches();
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
    /// Returns `false` when a table action does not apply at the current caret.
    pub fn execute_action(
        &mut self,
        doc: &mut Document,
        parse: &ParseOutput,
        action: Action,
    ) -> bool {
        let mut from_table = false;
        self.run_editor_action(doc, parse, action, false, &mut from_table)
            .is_some()
    }

    pub fn has_focus(&self, ctx: &egui::Context) -> bool {
        ctx.memory(|m| m.has_focus(self.id))
    }

    /// Total height of the document as laid out so far (unmeasured lines
    /// are estimates), in points.
    pub fn content_height(&self) -> f64 {
        self.lines.heights.total()
    }

    /// Where `line` sits in the minimap. Layout replaces a line's height
    /// in the scroll cache, and this offset does not follow that, so the
    /// overview stays put while the pane scrolls.
    pub fn overview_offset(&self, line: usize) -> f64 {
        self.lines.heights.estimate_offset_of(line)
    }

    pub fn take_scrolled(&mut self) -> bool {
        std::mem::take(&mut self.scrolled)
    }

    /// Where the view is scrolled to, in source lines: a position inside a
    /// block counts proportionally through the block's lines.
    pub fn scroll_pos(&self, doc: &Document, parse: &ParseOutput) -> ScrollPos {
        if let Some(pos) = self.pending_scroll {
            return pos;
        }
        self.source_at(doc, parse, self.lines.anchor)
    }

    /// `anchor` as a source line and a fraction through that line. Inside a
    /// block the height sits on the first line once laid out, and on every
    /// line's estimate before that; the fraction walks the block's lines
    /// either way.
    fn source_at(&self, doc: &Document, parse: &ParseOutput, anchor: ScrollAnchor) -> ScrollPos {
        let heights = &self.lines.heights;
        if anchor.line >= heights.len() {
            return ScrollPos::default();
        }
        match leaf_lines(doc, parse, anchor.line) {
            Some((first, last)) => {
                let top = heights.offset_of(first);
                let height = (heights.offset_of(last + 1) - top).max(1.0);
                let progress = ((heights.anchor_y(anchor) - top) / height).clamp(0.0, 1.0) as f32;
                let lines = progress * (last - first + 1) as f32;
                ScrollPos {
                    line: (first + lines as usize).min(last),
                    frac: lines.fract(),
                }
            }
            _ => ScrollPos {
                line: anchor.line,
                frac: anchor.offset / heights.height(anchor.line).max(1.0),
            },
        }
    }

    /// `pos` in the estimate space the minimap is drawn in.
    fn estimate_y(&self, pos: ScrollPos) -> f64 {
        let heights = &self.lines.heights;
        if pos.line >= heights.len() {
            return heights.estimate_total();
        }
        let h = f64::from(heights.estimate(pos.line));
        heights.estimate_offset_of(pos.line) + f64::from(pos.frac.clamp(0.0, 1.0)) * h
    }

    /// The minimap for this frame. Bars and the viewport box are both in
    /// estimate space, so a block laid out while scrolling does not slide
    /// the overview under the box.
    fn overview(
        &self,
        doc: &Document,
        parse: &ParseOutput,
        rect: Rect,
        viewport: f32,
    ) -> inkmark_minimap::Minimap {
        let heights = &self.lines.heights;
        let total = heights.estimate_total();
        if heights.is_empty() {
            return inkmark_minimap::Minimap::new(rect, 0.0, viewport, 0.0);
        }
        let top = self.source_at(doc, parse, self.lines.anchor);
        let bottom_y = heights.anchor_y(self.lines.anchor) + f64::from(viewport);
        let bottom = self.source_at(doc, parse, heights.line_at(bottom_y));
        let y0 = self.estimate_y(top);
        let y1 = self.estimate_y(bottom).max(y0);
        let min_box = f64::from(heights.estimate(top.line).max(1.0));
        let span = (y1 - y0).max(min_box.min(total.max(1.0)));
        inkmark_minimap::Minimap::new(rect, total, span as f32, y0)
    }

    /// Scrolls to `pos`, the inverse of [`scroll_pos`](Self::scroll_pos).
    /// The position is current for the document as it is now; it's applied
    /// once the view has caught up with the document (so a pane that was
    /// hidden doesn't shift it through the same edits again).
    pub fn set_scroll_pos(&mut self, _doc: &Document, _parse: &ParseOutput, pos: ScrollPos) {
        self.pending_scroll = Some(pos);
    }

    fn apply_scroll_pos(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        pos: ScrollPos,
        width: f32,
    ) {
        self.checkboxes.clear();
        self.copy_buttons.clear();
        if pos.line >= self.lines.heights.len() {
            return;
        }
        let Some(leaf) = leaf_at_line(doc, parse, pos.line) else {
            let heights = &self.lines.heights;
            let y = heights.offset_of(pos.line) + f64::from(pos.frac * heights.height(pos.line));
            self.lines.anchor = heights.line_at(y);
            return;
        };
        // Lay the block out first, so the position inside it uses its real
        // height rather than estimates that drawing would then collapse.
        let p = self.place_cached(doc, parse, leaf, width);
        self.record_block(p.first_line, p.first_line, p.last_line, p.height);
        let progress =
            ((pos.line - p.first_line) as f32 + pos.frac) / (p.last_line - p.first_line + 1) as f32;
        self.lines.anchor = ScrollAnchor {
            line: p.first_line,
            offset: progress.clamp(0.0, 1.0) * p.height,
        };
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        doc: &mut Document,
        parse: Option<&mut ParseState>,
        changes: Option<&LineChanges>,
    ) -> Response {
        let new_theme = theme::current(ui.ctx());
        if !std::sync::Arc::ptr_eq(&self.theme, &new_theme) {
            if *self.theme != *new_theme {
                self.clear_table_caches();
            }
            self.theme = new_theme;
        }
        let rect = ui.available_rect_before_wrap();
        ui.advance_cursor_after_rect(rect);
        let (bar, text_right, minimap) = self.pane_bounds(rect);
        let available = (text_right - rect.left() - 2.0 * PADDING).max(80.0);
        let frame = Frame {
            rect,
            left: rect.left() + PADDING,
            width: available,
        };
        let text_rect = Rect::from_min_max(rect.min, pos2(text_right, rect.bottom()));
        let response = ui.interact(text_rect, self.id, Sense::click_and_drag());
        if response.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::Text);
        }
        if response.clicked() || response.drag_started() {
            response.request_focus();
        }
        lines::lock_focus(ui, self.id);
        self.focused = response.has_focus();

        self.ctx = Some(ui.ctx().clone());
        let ppp = ui.ctx().pixels_per_point();
        let config_for = |width: f32| TextConfig {
            monospace: false,
            font_size: self.font_size,
            line_height: self.line_height,
            wrap_width: Some(width),
        };
        let rewrapped = self.text.begin_frame(config_for(available), ppp);
        if rewrapped {
            self.lines.invalidate();
            self.checkboxes.clear();
            self.copy_buttons.clear();
            self.clear_table_caches();
        }
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, self.theme.background);
        if self.images.is_none() {
            self.images = Some(ImageCache::new(ui.ctx()));
        }
        let Some(state) = parse else {
            return response;
        };
        if let Some(wait) = state.update(doc) {
            ui.ctx().request_repaint_after(wait);
        }
        self.sync_parse_revision(state);
        if state.output().map.len() != doc.len() {
            return response;
        }
        self.math.begin_frame();
        if let Some(images) = &self.images {
            images.begin_frame();
        }
        // A new wrap, font or zoom drops every height, and the anchor's
        // offset into its block would then be read against the block's new
        // estimate. Take the view as a source line and fraction while the
        // old heights still hold, and lay that block out again at the new
        // width. Not across an edit, whose heights no longer match the lines.
        let keep = (rewrapped && self.pending_scroll.is_none() && self.lines.synced_to(doc))
            .then(|| self.scroll_pos(doc, state.output()));
        self.sync(doc, true);
        if self.lines.converging() {
            ui.ctx().request_repaint();
        }
        if let Some(pos) = self.pending_scroll.take().or(keep) {
            self.apply_scroll_pos(doc, state.output(), pos, frame.width);
        }

        // A click on a task checkbox toggles it (a one-byte source patch)
        // instead of moving the caret. Gate on `response.hovered()` so clicks
        // on overlays above the pane never toggle underlying checkboxes, and
        // verify the target bytes are still a task box marker.
        let pointer = response
            .hovered()
            .then(|| ui.input(|i| i.pointer.interact_pos()))
            .flatten();
        let on_box = pointer.and_then(|p| {
            self.checkboxes
                .iter()
                .find(|(r, ..)| r.contains(p))
                .copied()
        });
        let on_copy = if on_box.is_none() {
            pointer.and_then(|p| {
                self.copy_buttons
                    .iter()
                    .find(|(r, _)| r.contains(p))
                    .cloned()
            })
        } else {
            None
        };
        if on_box.is_some() || on_copy.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let mut box_clicked = false;
        if let Some((_, at, _)) = on_box
            && ui.input(|i| i.pointer.primary_pressed())
        {
            let replacement = if at + 3 <= doc.len()
                && doc.is_char_boundary(at)
                && doc.is_char_boundary(at + 3)
            {
                match doc.slice(at..at + 3).as_ref() {
                    "[ ]" => Some("x"),
                    "[x]" | "[X]" => Some(" "),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(ch) = replacement {
                let edit = Edit::replace(at + 1..at + 2, ch);
                if doc
                    .apply(vec![edit], self.selection, self.selection, EditKind::Other)
                    .is_ok()
                {
                    self.after_edit(doc);
                    self.reveal_caret = 0;
                    if let Some(wait) = state.update(doc) {
                        ui.ctx().request_repaint_after(wait);
                    }
                    self.sync_parse_revision(state);
                }
                box_clicked = true;
            }
        }
        if let Some((_, block_range)) = on_copy
            && ui.input(|i| i.pointer.primary_pressed())
        {
            if block_range.end <= doc.len()
                && doc.is_char_boundary(block_range.start)
                && doc.is_char_boundary(block_range.end)
            {
                let body = fenced_code_body(doc, state.output(), block_range.clone());
                ui.ctx().copy_text(body);
                self.copied_block = Some((block_range, Instant::now()));
                ui.ctx().request_repaint_after(Duration::from_millis(1500));
            }
            box_clicked = true;
        }

        if self.focused {
            self.handle_events(ui, doc, state, frame);
            self.sync_parse_revision(state);
        } else {
            self.preedit.clear();
        }
        let parse = state.output();
        let pinned = {
            let mut offset_at = |pos| self.offset_at(doc, parse, frame, pos);
            crate::middle_clicked_link(&response, Some(parse), &mut offset_at)
        };
        let mut followed = false;
        if let Some(at) = pinned {
            self.follow = Some(crate::LinkClick { at, pin: true });
            followed = true;
        }
        let link = {
            let mut offset_at = |pos| self.offset_at(doc, parse, frame, pos);
            crate::link_under_pointer(ui, &response, Some(parse), &mut offset_at)
        };
        // Over a link with Ctrl held, clicks follow it and nothing else
        // (not even the release half of a double click).
        match link {
            Some((at, pressed)) => {
                if pressed && !followed {
                    self.follow = Some(crate::LinkClick { at, pin: false });
                }
            }
            None if !box_clicked && !followed => {
                self.handle_pointer(ui, &response, doc, parse, frame)
            }
            None => {}
        }
        if self.context_menu(&response, doc, state, frame) {
            ui.ctx().request_repaint();
        }
        self.repad_left_table(doc, state);
        self.sync_parse_revision(state);
        let parse = state.output();
        self.frame_placed.clear();
        self.frame_placed_guard = Some((
            doc.epoch(),
            self.selection,
            self.focused,
            frame.width.to_bits(),
        ));
        let viewport = rect.height();
        if self.reading_scroll(ui, doc, parse, &response, frame) {
            self.scrolled = true;
        }
        if self.reveal_caret > 0 && self.scroll_caret_into_view(ui, doc, parse, frame) {
            self.scrolled = true;
            self.settle(doc, parse, frame.width, viewport, 0.0);
        }
        let caret = self.paint(&painter, doc, parse, changes, frame);
        self.frame_placed_guard = None;
        self.frame_placed.clear();
        self.lines.paint_scrollbar(&painter, bar, &self.theme);
        if let Some(r) = minimap {
            self.paint_minimap(&painter, ui, doc, parse, r, rect.height());
        }
        if self.focused {
            let to_global = ui
                .ctx()
                .layer_transform_to_global(ui.layer_id())
                .unwrap_or_default();
            let cursor = caret.unwrap_or(Rect::from_min_size(rect.min, vec2(1.0, 1.0)));
            ui.output_mut(|o| {
                o.ime = Some(IMEOutput {
                    purpose: IMEPurpose::Normal,
                    rect: to_global * rect,
                    cursor_rect: to_global * cursor,
                    should_interrupt_composition: false,
                })
            });
        }
        response
    }

    /// Brings heights (and, for edits made elsewhere, the selection) up to
    /// date with `doc`.
    fn sync(&mut self, doc: &Document, map_selection: bool) {
        let text = &self.text;
        // A selection set from outside is already in current offsets.
        let map_selection = map_selection && !std::mem::take(&mut self.selection_current);
        match self.lines.sync(doc, |chars| text.estimate_height(chars)) {
            Synced::Rebuilt => {
                self.remeasure.clear();
                self.checkboxes.clear();
                self.copy_buttons.clear();
                self.table_cache.clear();
            }
            Synced::Changed(changes) => {
                self.checkboxes.clear();
                self.copy_buttons.clear();
                // A rebuild that still had edits to map clears every
                // measurement and reports Changed: nothing to re-measure.
                // A splice leaves the lines around the edit measured, so
                // the blocks at each end of an edit are laid out again.
                if self.lines.heights.measured_count() == 0 {
                    self.remeasure.clear();
                } else {
                    for c in &changes {
                        let l = c.lines;
                        for line in &mut self.remeasure {
                            if *line > l.start + l.removed {
                                *line = *line - l.removed + l.inserted;
                            } else if *line > l.start {
                                *line = l.start;
                            }
                        }
                        self.remeasure.push(l.start);
                        self.remeasure.push(l.start + l.inserted);
                    }
                    self.remeasure.sort_unstable();
                    self.remeasure.dedup();
                }
                if map_selection {
                    for c in &changes {
                        self.selection.anchor = c.map(self.selection.anchor, Bias::Left);
                        self.selection.head = c.map(self.selection.head, Bias::Left);
                    }
                }
            }
            Synced::Unchanged => {}
        }
        self.selection.anchor = self.selection.anchor.min(doc.len());
        self.selection.head = self.selection.head.min(doc.len());
    }

    /// A source line outside any leaf, as the live pane shows it: the line,
    /// or the long-line notice for one too long to shape (before the first
    /// parse every line is outside a leaf, a 1 MB one included).
    fn raw_line_text(doc: &Document, line: usize) -> std::borrow::Cow<'_, str> {
        let range = doc.line_range(line);
        if range.len() > crate::long_line::LONG_LINE {
            crate::long_line::notice(range.len()).into()
        } else {
            doc.slice(range)
        }
    }

    /// Height of one source line that is not part of a leaf, matching paint.
    fn raw_line_height(&mut self, text: &str) -> f32 {
        let blank = text
            .trim_start_matches(|c: char| c.is_whitespace() || c == '>')
            .is_empty();
        if blank {
            self.text.row_height() * BLANK_LINE
        } else {
            self.text.line_height(text)
        }
    }

    /// Records a leaf the way paint does: the whole height on the first
    /// line, and the rest of its lines at zero. A second leaf that starts
    /// on `walked`'s line stacks under the height already stored there.
    fn record_block(&mut self, walked: usize, first: usize, last: usize, height: f32) {
        let len = self.lines.heights.len();
        if first >= len {
            return;
        }
        if first < walked {
            let prev = self.lines.heights.height(first);
            self.lines.heights.set_measured(first, prev + height);
        } else {
            self.lines.heights.set_measured(first, height);
        }
        for l in first + 1..=last {
            if l < len {
                self.lines.heights.set_measured(l, 0.0);
            }
        }
    }

    /// Lays out the block on `line` and stores its height. Returns the
    /// first line after that block.
    fn store_block(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        line: usize,
        width: f32,
    ) -> usize {
        if line >= self.lines.heights.len() {
            return line;
        }
        let Some(leaf) = leaf_at_line(doc, parse, line) else {
            let text = Self::raw_line_text(doc, line);
            let height = self.raw_line_height(&text);
            self.lines.heights.set_measured(line, height);
            return line + 1;
        };
        let placed = self.place_cached(doc, parse, leaf, width);
        // `line` can sit in the middle of the leaf after an edit. The height
        // lives on the first line, so record from there and replace what was
        // stored. Paint stacks a second leaf on that line by walking past it.
        self.record_block(
            placed.first_line,
            placed.first_line,
            placed.last_line,
            placed.height,
        );
        placed.last_line.max(line) + 1
    }

    /// If the anchor sits in a block that is still estimated, remember how
    /// many points into that estimate it was, measure the block, and keep
    /// that distance. A fraction of the estimate snaps the view back to the
    /// top, because the estimate is taller than the laid-out block.
    fn collapse_anchor_block(&mut self, doc: &Document, parse: &ParseOutput, width: f32) {
        let line = self.lines.anchor.line;
        if line >= self.lines.heights.len() {
            return;
        }
        if let Some((first, last)) = leaf_lines(doc, parse, line) {
            if self.lines.heights.is_measured(first) {
                return;
            }
            let top = self.lines.heights.offset_of(first);
            let y = self.lines.heights.anchor_y(self.lines.anchor);
            // Pixels into the block, not a fraction of the estimate. The
            // estimate is often far taller than the laid-out block, and the
            // fraction then snaps a real scroll back to the top of it.
            let into = (y - top).max(0.0);
            self.store_block(doc, parse, first, width);
            let real = f64::from(self.lines.heights.height(first));
            let past = (into - real).max(0.0);
            if past == 0.0 {
                self.lines.anchor = ScrollAnchor {
                    line: first,
                    offset: into as f32,
                };
            } else {
                let after = self
                    .lines
                    .heights
                    .offset_of((last + 1).min(self.lines.heights.len()));
                self.lines.anchor = self.lines.heights.line_at(after + past);
            }
            return;
        }
        if self.lines.heights.is_measured(line) {
            return;
        }
        let old = self.lines.heights.height(line).max(0.001);
        let frac = (self.lines.anchor.offset / old).clamp(0.0, 1.0);
        let text = Self::raw_line_text(doc, line);
        let height = self.raw_line_height(&text);
        self.lines.heights.set_measured(line, height);
        self.lines.anchor.offset = frac * height;
    }

    /// The first line of the block that holds `line`: its leaf's first
    /// line, or `line` itself outside any leaf.
    fn block_start(doc: &Document, parse: &ParseOutput, line: usize) -> usize {
        leaf_lines(doc, parse, line).map_or(line, |(first, _)| first)
    }

    /// Whether any line of the block that starts at `start` and runs up to
    /// (not including) `end` still has an estimate, or a height from
    /// before an edit.
    fn block_unmeasured(&self, start: usize, end: usize) -> bool {
        let len = self.lines.heights.len();
        (start..end.max(start + 1).min(len)).any(|l| !self.lines.heights.is_measured(l))
    }

    /// Lays out again the blocks an edit changed since the last settle,
    /// above or below the view. A block in view is laid out again by
    /// `remeasure_visible` anyway, and a block whose lines are all estimates
    /// is left alone: nothing there is stale.
    fn remeasure_edited(&mut self, doc: &Document, parse: &ParseOutput, width: f32, viewport: f32) {
        let len = doc.line_count().min(self.lines.heights.len());
        if len == 0 {
            self.remeasure.clear();
            return;
        }
        let heights = &self.lines.heights;
        let view_top = Self::block_start(doc, parse, self.lines.anchor.line.min(len - 1));
        let view_bottom = heights
            .line_at(heights.anchor_y(self.lines.anchor) + f64::from(viewport))
            .line;
        for line in std::mem::take(&mut self.remeasure) {
            if line >= len {
                continue;
            }
            let (first, last) = leaf_lines(doc, parse, line).unwrap_or((line, line));
            if first <= view_bottom && last >= view_top {
                continue;
            }
            let any_measured =
                (first..=last.min(len - 1)).any(|l| self.lines.heights.is_measured(l));
            if any_measured {
                self.store_block(doc, parse, line, width);
            }
        }
    }

    /// Measures the blocks from line `from` down until they cover `amount`
    /// points below `from`'s top. A block that starts inside that span is
    /// measured whole, including the part that hangs below it. Blocks
    /// already measured are left as they are.
    fn measure_below(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        from: usize,
        amount: f64,
        width: f32,
    ) {
        let count = doc.line_count().min(self.lines.heights.len());
        let mut line = from.min(count);
        while line < count {
            let heights = &self.lines.heights;
            if line > from && heights.offset_of(line) - heights.offset_of(from) >= amount {
                break;
            }
            if heights.is_measured(line) {
                line += 1;
                continue;
            }
            let next = self.store_block(doc, parse, line, width);
            if next <= line {
                break;
            }
            line = next;
        }
    }

    /// Measures the blocks above line `from` until they cover `amount`
    /// points: everything a scroll or a caret moving up by that much passes
    /// through. Nothing further up is touched, so the cost is one move's
    /// worth of layout however far down the document the view is.
    fn measure_above(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        from: usize,
        amount: f64,
        width: f32,
    ) {
        let from = from.min(self.lines.heights.len());
        let mut line = from;
        while line > 0 {
            let heights = &self.lines.heights;
            if heights.offset_of(from) - heights.offset_of(line) >= amount {
                break;
            }
            // A measured line needs nothing, and the rest of a measured
            // block's lines are measured at zero, so step over them without
            // looking the block up.
            if heights.is_measured(line - 1) {
                line -= 1;
                continue;
            }
            let start = Self::block_start(doc, parse, line - 1).min(line - 1);
            if self.block_unmeasured(start, line) {
                self.store_block(doc, parse, start, width);
            }
            line = start;
        }
    }

    /// Measures from the anchor's block through `extra` points past the
    /// bottom of the viewport. Blocks entirely below that stay estimated.
    fn measure_down(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        width: f32,
        viewport: f32,
        extra: f64,
    ) {
        let anchor = self.lines.anchor;
        if anchor.line >= self.lines.heights.len() {
            return;
        }
        let from = Self::block_start(doc, parse, anchor.line);
        let heights = &self.lines.heights;
        let amount =
            heights.anchor_y(anchor) - heights.offset_of(from) + f64::from(viewport) + extra;
        self.measure_below(doc, parse, from, amount, width);
    }

    /// Lays the visible blocks out again so a caret reveal matches paint.
    fn remeasure_visible(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        width: f32,
        viewport: f32,
    ) {
        let count = doc.line_count().min(self.lines.heights.len());
        if count == 0 {
            return;
        }
        let mut line = self.lines.anchor.line.min(count - 1);
        if let Some((first, _)) = leaf_lines(doc, parse, line) {
            line = first;
        }
        let mut steps = 0;
        while line < count && steps <= count {
            steps += 1;
            let limit = self.lines.heights.anchor_y(self.lines.anchor) + f64::from(viewport);
            if line > self.lines.anchor.line && self.lines.heights.offset_of(line) >= limit {
                break;
            }
            let next = self.store_block(doc, parse, line, width);
            if next <= line {
                break;
            }
            line = next;
        }
    }

    /// Measures what the view is about to show, then snaps the anchor the
    /// way paint does, so paint's own measurement does not move the view.
    /// `extra` is the scroll about to be applied: below the viewport when
    /// positive, above the anchor when negative, so every block it passes
    /// through has its real height before it can move the view. Blocks
    /// above the anchor that a scroll doesn't reach may stay estimated: the
    /// anchor is a line, so measuring them later can't shove the view.
    fn settle(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        width: f32,
        viewport: f32,
        extra: f64,
    ) {
        if self.lines.heights.is_empty() {
            return;
        }
        self.remeasure_edited(doc, parse, width, viewport);
        self.collapse_anchor_block(doc, parse, width);
        if extra < 0.0 {
            let from = Self::block_start(doc, parse, self.lines.anchor.line);
            self.measure_above(doc, parse, from, -extra, width);
        }
        self.measure_down(doc, parse, width, viewport, extra.max(0.0));
        self.remeasure_visible(doc, parse, width, viewport);
        let y = self.lines.heights.anchor_y(self.lines.anchor);
        self.lines.anchor = self.lines.heights.line_at(y);
        let line = self.lines.anchor.line;
        if line < self.lines.heights.len() && !self.lines.heights.is_measured(line) {
            self.store_block(doc, parse, line, width);
            self.remeasure_visible(doc, parse, width, viewport);
            let y = self.lines.heights.anchor_y(self.lines.anchor);
            self.lines.anchor = self.lines.heights.line_at(y);
        }
    }

    /// Measures the caret's block and a viewport's worth of blocks above
    /// it, so a caret above or below the view has real heights for
    /// everything the view will show once it moves there.
    fn measure_around_line(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        line: usize,
        width: f32,
        viewport: f32,
    ) {
        let count = doc.line_count().min(self.lines.heights.len());
        if count == 0 {
            return;
        }
        let first = Self::block_start(doc, parse, line.min(count - 1));
        let end = leaf_lines(doc, parse, first).map_or(first + 1, |(_, last)| last + 1);
        if self.block_unmeasured(first, end) {
            self.store_block(doc, parse, first, width);
        }
        self.measure_above(doc, parse, first, f64::from(viewport), width);
    }

    /// Scrollbar, the text column's right edge, and the minimap rect.
    fn pane_bounds(&self, rect: Rect) -> (Rect, f32, Option<Rect>) {
        let bar = Rect::from_min_max(pos2(rect.right() - SCROLLBAR_WIDTH, rect.top()), rect.max);
        let text_right = if self.show_minimap {
            bar.left() - inkmark_minimap::WIDTH
        } else {
            bar.left()
        };
        let minimap = self.show_minimap.then(|| {
            Rect::from_min_max(
                pos2(text_right, rect.top()),
                pos2(bar.left(), rect.bottom()),
            )
        });
        (bar, text_right, minimap)
    }

    /// Wheel, scrollbar, and minimap for the live pane. A wheel measures the
    /// lines it is about to reveal, and every path measures the viewport
    /// again before paint.
    fn reading_scroll(
        &mut self,
        ui: &Ui,
        doc: &Document,
        parse: &ParseOutput,
        response: &Response,
        frame: Frame,
    ) -> bool {
        let (bar, _, minimap) = self.pane_bounds(frame.rect);
        let viewport = frame.rect.height();
        let width = frame.width;
        let hovered = response.hovered();
        let mut scrolled = false;
        let mut minimap_hovered = false;
        if let Some(rect) = minimap {
            let hit = ui.interact(rect, self.id.with("minimap"), Sense::click_and_drag());
            lines::keep_focus(ui, self.id, &hit);
            minimap_hovered = hit.hovered();
            let map = self.overview(doc, parse, rect, viewport);
            // The minimap sits outside the text area, so the drag is `hit`'s.
            // `top` is in estimate space, the same space the bars are drawn in.
            let target = lines::minimap_target(ui, hit.id, &map, &hit);
            if let Some(top) = target
                && !self.lines.heights.is_empty()
            {
                let hit_line = self.lines.heights.estimate_line_at(top);
                let h = self.lines.heights.estimate(hit_line.line).max(0.001);
                self.apply_scroll_pos(
                    doc,
                    parse,
                    ScrollPos {
                        line: hit_line.line,
                        frac: (hit_line.offset / h).clamp(0.0, 1.0),
                    },
                    width,
                );
                self.lines.anchor = self
                    .lines
                    .heights
                    .scroll_by(self.lines.anchor, 0.0, viewport);
                scrolled = true;
            }
        }
        let bar_response = ui.interact(bar, self.id.with("scrollbar"), Sense::click_and_drag());
        lines::keep_focus(ui, self.id, &bar_response);
        if (bar_response.dragged() || bar_response.clicked())
            && let Some(pos) = bar_response.interact_pointer_pos()
        {
            let frac = ((pos.y - bar.top()) / bar.height()).clamp(0.0, 1.0);
            let target = f64::from(frac) * self.lines.heights.total() - f64::from(viewport) / 2.0;
            self.lines.anchor = self.lines.heights.line_at(target.max(0.0));
            self.lines.anchor = self
                .lines
                .heights
                .scroll_by(self.lines.anchor, 0.0, viewport);
            scrolled = true;
        }
        let wheel = if hovered || bar_response.hovered() || minimap_hovered {
            self.lines.wheel_y(ui)
        } else {
            0.0
        };
        if (hovered || bar_response.hovered() || minimap_hovered) && wheel != 0.0 {
            let delta = -wheel;
            self.settle(doc, parse, width, viewport, f64::from(delta));
            self.lines.anchor = self
                .lines
                .heights
                .scroll_by(self.lines.anchor, delta, viewport);
            scrolled = true;
        }
        self.settle(doc, parse, width, viewport, 0.0);
        scrolled
    }

    /// What raw syntax to show: around the caret, while focused.
    fn reveal(&self, doc: &Document) -> Option<Reveal> {
        self.focused.then(|| Reveal {
            line: doc.line_range(doc.byte_to_line(self.selection.head)),
            caret: self.selection.head,
            selection: self.selection.range(),
        })
    }

    /// `[label]`, or as much of the label as fits in `width` followed by
    /// an ellipsis.
    fn fit_marker(&mut self, label: &str, width: f32) -> String {
        fit_marker_with(label, |text| {
            self.text.geometry(text).caret_x(0, text.len()) <= width
        })
    }

    fn paint_for(&self, wrap: f32) -> crate::math::Paint {
        let max_side = self
            .ctx
            .as_ref()
            .map(|ctx| {
                u32::try_from(ctx.input(|i| i.max_texture_side)).unwrap_or(crate::math::MAX_SIDE)
            })
            .filter(|&s| s > 0)
            .map_or(crate::math::MAX_SIDE, |s| s.min(crate::math::MAX_SIDE));
        crate::math::Paint {
            wrap,
            color: self.theme.text,
            row: self.text.row_height().max(self.line_height).max(1.0),
            ppp: self.text.pixels_per_point().max(0.01),
            max_side,
        }
    }

    /// Build the leaf, then size each formula. A formula that does not parse
    /// is built again as its source. Failed ranges are only added, never dropped.
    fn prepare_layout(
        &mut self,
        doc: &Document,
        map: &SourceMap,
        leaf: &Leaf,
        reveal: Option<Reveal>,
        wrap: f32,
        math_caret: Option<usize>,
    ) -> LeafLayout {
        let mut shown: Vec<Range<usize>> = Vec::new();
        let mut paint = None;
        for _ in 0..4 {
            let mut layout = live_layout::build(
                doc,
                map,
                leaf,
                reveal.clone(),
                &self.theme,
                &shown,
                math_caret,
            );
            if layout.segments.iter().all(|s| s.maths.is_empty()) {
                return layout;
            }
            let paint = *paint.get_or_insert_with(|| self.paint_for(wrap));
            let failed =
                crate::math::MathCache::fit(&mut self.math, &mut self.text, &mut layout, &paint);
            if failed.is_empty() {
                return layout;
            }
            let before = shown.len();
            for src in failed {
                if !shown.contains(&src) {
                    shown.push(src);
                }
            }
            if shown.len() == before {
                return layout;
            }
        }
        live_layout::build(doc, map, leaf, reveal, &self.theme, &shown, math_caret)
    }

    /// Shape `layout` at `wrap`. Segment tops start at `origin`. When `count`
    /// is false the tops stay at `origin`: an image-only block hides its text.
    fn shape_segments(
        &mut self,
        layout: &LeafLayout,
        wrap: f32,
        origin: f32,
        count: bool,
    ) -> (Vec<f32>, Vec<LineGeometry>, f32) {
        let mut paint = None;
        let mut y = origin;
        let mut seg_tops = Vec::with_capacity(layout.segments.len());
        let mut geometry = Vec::with_capacity(layout.segments.len());
        for seg in &layout.segments {
            let mut g = self.text.rich_geometry(RichLine {
                text: &seg.text,
                runs: &seg.runs,
                wrap_width: Some(wrap),
            });
            if let Some(math) = seg.maths.iter().find(|m| m.display_style) {
                let paint = *paint.get_or_insert_with(|| self.paint_for(wrap));
                if let Some(size) = self.math.size(&math.tex, true, &paint) {
                    crate::math::raise_display(&mut g, size, wrap);
                }
            }
            seg_tops.push(y);
            if count {
                y += g.height();
            }
            geometry.push(g);
        }
        (seg_tops, geometry, y)
    }

    fn place_cached(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        leaf: Leaf,
        width: f32,
    ) -> Rc<Placed> {
        if let Some(expected) = self.frame_placed_guard {
            debug_assert_eq!(
                expected,
                (doc.epoch(), self.selection, self.focused, width.to_bits()),
                "frame_placed invalidated while active"
            );
            if let Some(p) = self.frame_placed.get(&leaf.block.range) {
                return Rc::clone(p);
            }
            let key = leaf.block.range.clone();
            let p = Rc::new(self.place(doc, parse, leaf, width));
            self.frame_placed.insert(key, Rc::clone(&p));
            p
        } else {
            Rc::new(self.place(doc, parse, leaf, width))
        }
    }

    fn cell_body<'a>(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        cell: &'a GridCell,
    ) -> &'a Body {
        let reveal = if cell.body.get().is_none() {
            self.reveal(doc)
        } else {
            None
        };
        cell.body
            .get_or_init(|| self.lay_cell(doc, parse, &cell.block, reveal, cell.wrap))
    }

    fn placed_caret_rect(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        p: &Placed,
        at: usize,
        upstream: bool,
    ) -> Rect {
        if let Some(grid) = &p.table {
            return match grid.cell_for(at) {
                Some(cell) => self
                    .cell_body(doc, parse, cell)
                    .caret_rect(at, upstream)
                    .translate(cell.origin + vec2(0.0, TABLE_PAD)),
                None => Rect::from_min_size(
                    pos2(0.0, TABLE_PAD),
                    vec2(CARET_WIDTH, self.text.row_height()),
                ),
            };
        }
        p.body.caret_rect(at, upstream)
    }

    fn placed_hit(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        p: &Placed,
        local: Vec2,
    ) -> (usize, bool) {
        if let Some(grid) = &p.table {
            let local_in_table = local - vec2(0.0, TABLE_PAD);
            return match grid.cell_at(local_in_table) {
                Some(cell) => self
                    .cell_body(doc, parse, cell)
                    .hit(local_in_table - cell.origin),
                None => (p.body.range.start, false),
            };
        }
        p.body.hit(local)
    }

    fn placed_row_edge(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        p: &Placed,
        at: usize,
        end: bool,
        upstream: bool,
    ) -> (usize, bool) {
        if let Some(grid) = &p.table {
            return match grid.cell_for(at) {
                Some(cell) => self.cell_body(doc, parse, cell).row_edge(at, end, upstream),
                None => (at, false),
            };
        }
        p.body.row_edge(at, end, upstream)
    }

    fn place(&mut self, doc: &Document, parse: &ParseOutput, leaf: Leaf, width: f32) -> Placed {
        let (map, link_defs) = (&parse.map, &parse.link_defs);
        let containers: f32 = leaf.containers.iter().map(container_indent).sum();
        let range = leaf.block.range.clone();
        let first_line = doc.byte_to_line(range.start);
        let last_line = doc.byte_to_line(range.end.saturating_sub(1).max(range.start));

        if matches!(leaf.block.kind, BlockKind::Table { .. }) {
            let wrap = (width - containers).max(40.0);
            let body = Body {
                layout: LeafLayout {
                    style: LeafStyle::Paragraph,
                    segments: Vec::new(),
                },
                seg_tops: Vec::new(),
                geometry: Vec::new(),
                range,
                wrap,
            };
            let grid = self.place_table(doc, parse, &leaf.block, width - containers);
            let height = grid.height() + 2.0 * TABLE_PAD;
            return Placed {
                first_line,
                last_line,
                indent: containers,
                height,
                leaf,
                body,
                table: Some(grid),
                text_hidden: false,
                images: Vec::new(),
            };
        }

        let row = self.text.row_height();
        let style = match leaf.block.kind {
            BlockKind::Heading(level) => LeafStyle::Heading(level),
            BlockKind::CodeBlock { .. } => LeafStyle::Code,
            BlockKind::HtmlBlock => LeafStyle::Html,
            BlockKind::ThematicBreak => LeafStyle::Rule,
            BlockKind::Frontmatter => LeafStyle::Frontmatter { revealed: false },
            _ => LeafStyle::Paragraph,
        };
        let (pad_top, pad_bottom, inner) = match style {
            LeafStyle::Heading(level) => {
                (row * if level <= 2 { 0.7 } else { 0.45 }, row * 0.25, 0.0)
            }
            LeafStyle::Code | LeafStyle::Html => (CODE_PAD, CODE_PAD, CODE_PAD),
            LeafStyle::Frontmatter { .. } => (CODE_PAD, CODE_PAD, CODE_PAD + 4.0),
            LeafStyle::Paragraph | LeafStyle::Rule => (0.0, 0.0, 0.0),
        };

        // A block with a very long line is drawn as a notice (see
        // `live_layout::long_notice`); its spans would only be scanned here.
        let spans = if crate::long_line::holds_long_line(doc, &range) {
            Vec::new()
        } else {
            map.spans_in(range.clone())
        };
        let has_image = spans.iter().any(|s| s.style.contains(Style::IMAGE));
        let image_only = has_image
            && spans.iter().all(|s| {
                s.style.contains(Style::IMAGE)
                    || matches!(
                        s.kind,
                        SpanKind::Whitespace
                            | SpanKind::SoftBreak
                            | SpanKind::Syntax(Syntax::QuotePrefix | Syntax::ListMarker)
                    )
            });
        let caret_line = doc.byte_to_line(self.selection.head);
        let text_hidden =
            image_only && !(self.focused && (first_line..=last_line).contains(&caret_line));

        let wrap = (width - containers - 2.0 * inner).max(40.0);
        let layout = self.prepare_layout(
            doc,
            map,
            &leaf,
            self.reveal(doc),
            wrap,
            Some(self.selection.head),
        );
        let (seg_tops, geometry, mut y) = self.shape_segments(&layout, wrap, pad_top, !text_hidden);

        let mut images = Vec::new();
        if has_image && let Some(cache) = &self.images {
            let base = doc.path().and_then(|p| p.parent());
            for image in leaf_images(doc, &leaf, link_defs) {
                let slot = cache.get(&image.dest, base, self.image_user);
                let size = match &slot {
                    ImageSlot::Ready { size, .. } if size.x > wrap => *size * (wrap / size.x),
                    ImageSlot::Ready { size, .. } => *size,
                    ImageSlot::Loading => vec2(wrap.min(320.0), 120.0),
                    ImageSlot::Failed(_) | ImageSlot::Remote => vec2(wrap, row * 2.0),
                };
                if !(text_hidden && images.is_empty()) {
                    y += IMAGE_GAP;
                }
                images.push(PlacedImage {
                    top: y,
                    size,
                    slot,
                    dest: image.dest,
                });
                y += size.y;
            }
        }
        let body = Body {
            layout,
            seg_tops,
            geometry,
            range,
            wrap,
        };
        Placed {
            first_line,
            last_line,
            indent: containers + inner,
            height: y + pad_bottom,
            leaf,
            body,
            table: None,
            text_hidden,
            images,
        }
    }

    /// Lays a GFM table out as a grid: each cell like a small paragraph,
    /// columns at their natural width, shrunk (and wrapped) to fit `avail`.
    fn place_table(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        table: &inkmark_parse::Block,
        avail: f32,
    ) -> Rc<Grid> {
        let reveal = self.reveal(doc);
        let reveal_in_table = reveal
            .as_ref()
            .filter(|r| r.line.start < table.range.end && r.line.end >= table.range.start)
            .map(|r| (r.line.start, r.line.end, r.caret));
        let math_caret_in_table = (table.range.start <= self.selection.head
            && self.selection.head <= table.range.end)
            .then_some(self.selection.head);
        let cache_key = TableCacheKey {
            epoch: doc.epoch(),
            doc_len: doc.len(),
            parse_revision: self.parse_revision,
            blocks_len: parse.blocks.len(),
            range_start: table.range.start,
            range_end: table.range.end,
            avail_bits: avail.to_bits(),
            reveal: reveal_in_table,
            math_caret: math_caret_in_table,
        };
        if let Some(grid) = self.table_cache.get(&cache_key) {
            return Rc::clone(grid);
        }

        let rows = parse.blocks.table_rows(table);
        let declared = match table.kind {
            BlockKind::Table { columns } => usize::from(columns),
            _ => 0,
        };
        let columns = rows
            .iter()
            .map(|r| r.1.len())
            .max()
            .unwrap_or(0)
            .max(declared)
            .max(1);
        let aligns = table_alignments(doc, &rows, columns);
        let row_height = self.text.row_height();

        struct PassACell {
            natural_width: f32,
            single_line_height: f32,
            cacheable: bool,
            plain: bool,
            body: Option<Body>,
        }

        // Each column's widest cell unwrapped (max) and its longest word
        // (min). Columns get their max if everything fits; otherwise the
        // space above the minimums is shared in proportion, so short
        // columns aren't broken mid-word to make room for long ones.
        // Formulas are sized at this width, so a formula cell is as wide as
        // its drawing rather than the one stand-in character.
        let mut max_w = vec![MIN_COLUMN; columns];
        let mut min_w = vec![MIN_COLUMN; columns];
        let mut pass_a: Vec<Vec<PassACell>> = Vec::with_capacity(rows.len());
        let mut total_cells = 0usize;
        let mut last_long: Option<(usize, usize, bool, f32, f32, f32)> = None;
        for (row_block, row_cells) in &rows {
            let is_head = row_block.kind == BlockKind::TableHead;
            let mut row_pa = Vec::with_capacity(row_cells.len().min(columns));
            for (c, cell) in row_cells.iter().take(columns).enumerate() {
                total_cells += 1;
                let (natural_width, max_word, single_line_height, cacheable, plain, body) = if cell
                    .range
                    .is_empty()
                {
                    (0.0, 0.0, row_height, false, false, None)
                } else if cell.range.len() > crate::long_line::LONG_LINE {
                    if let Some((ls, le, lh, nw, mw, sh)) = last_long
                        && ls == cell.range.start
                        && le == cell.range.end
                        && lh == is_head
                    {
                        (nw, mw, sh, false, false, None)
                    } else {
                        let body = self.lay_cell(doc, parse, cell, reveal.clone(), 100_000.0);
                        let natural_width = body.width();
                        let max_word = max_word_width(&body);
                        let single_line_height = body_height(&body);
                        last_long = Some((
                            cell.range.start,
                            cell.range.end,
                            is_head,
                            natural_width,
                            max_word,
                            single_line_height,
                        ));
                        (
                            natural_width,
                            max_word,
                            single_line_height,
                            false,
                            false,
                            Some(body),
                        )
                    }
                } else {
                    let raw = doc.slice(cell.range.clone());
                    let trimmed = trim_cell_ascii(raw.as_ref());
                    if trimmed.is_empty() {
                        (0.0, 0.0, row_height, false, false, None)
                    } else {
                        let revealed_in_cell = reveal.as_ref().is_some_and(|r| {
                            r.line.start <= cell.range.end && r.line.end >= cell.range.start
                        });
                        let plain = !revealed_in_cell && !is_head && is_plain_table_cell(trimmed);
                        let cacheable = !revealed_in_cell
                            && trimmed.len() <= CELL_CACHE_MAX_BYTES
                            && !trimmed.contains('[')
                            && !trimmed.contains('$');
                        if cacheable && let Some(&m) = self.cell_cache.map(is_head).get(trimmed) {
                            (
                                m.natural_width,
                                m.max_word,
                                m.single_line_height,
                                true,
                                plain,
                                None,
                            )
                        } else if plain {
                            let g = self.text.rich_geometry(RichLine {
                                text: trimmed,
                                runs: &[],
                                wrap_width: Some(100_000.0),
                            });
                            let natural_width = geometry_width(&g);
                            let max_word = geometry_max_word_width(trimmed, &g);
                            let single_line_height = g.height();
                            if cacheable {
                                let map = self.cell_cache.map_mut(is_head);
                                if map.len() >= CELL_CACHE_CAP {
                                    map.clear();
                                }
                                map.insert(
                                    trimmed.to_owned(),
                                    CellMetrics {
                                        natural_width,
                                        max_word,
                                        single_line_height,
                                        wrapped: None,
                                    },
                                );
                            }
                            (
                                natural_width,
                                max_word,
                                single_line_height,
                                cacheable,
                                true,
                                None,
                            )
                        } else {
                            let body = self.lay_cell(doc, parse, cell, reveal.clone(), 100_000.0);
                            let natural_width = body.width();
                            let max_word = max_word_width(&body);
                            let single_line_height = body_height(&body);
                            if cacheable {
                                let map = self.cell_cache.map_mut(is_head);
                                if map.len() >= CELL_CACHE_CAP {
                                    map.clear();
                                }
                                map.insert(
                                    trimmed.to_owned(),
                                    CellMetrics {
                                        natural_width,
                                        max_word,
                                        single_line_height,
                                        wrapped: None,
                                    },
                                );
                            }
                            (
                                natural_width,
                                max_word,
                                single_line_height,
                                cacheable,
                                false,
                                Some(body),
                            )
                        }
                    }
                };
                // A little slack: wrapping at exactly the measured width can
                // still break the line after pixel rounding.
                let width = natural_width + 2.0;
                max_w[c] = max_w[c].max(width + 2.0 * CELL_PAD_X);
                min_w[c] = min_w[c]
                    .max(max_word + 2.0 + 2.0 * CELL_PAD_X)
                    .min(max_w[c])
                    .min(avail.max(MIN_COLUMN));
                row_pa.push(PassACell {
                    natural_width,
                    single_line_height,
                    cacheable,
                    plain,
                    body,
                });
            }
            pass_a.push(row_pa);
        }
        let (sum_max, sum_min): (f32, f32) = (max_w.iter().sum(), min_w.iter().sum());
        let col_w: Vec<f32> = if sum_max <= avail {
            max_w
        } else if sum_min >= avail {
            min_w
        } else {
            let share = (avail - sum_min) / (sum_max - sum_min);
            min_w
                .iter()
                .zip(&max_w)
                .map(|(lo, hi)| lo + (hi - lo) * share)
                .collect()
        };
        let col_x: Vec<f32> = col_w
            .iter()
            .scan(0.0, |x, w| {
                let at = *x;
                *x += w;
                Some(at)
            })
            .collect();
        let row_min = row_height + 2.0 * CELL_PAD_Y;
        let mut cells = Vec::with_capacity(total_cells);
        let mut row_cells_ranges = Vec::with_capacity(rows.len());
        let mut row_y = Vec::with_capacity(rows.len());
        let mut row_h = Vec::with_capacity(rows.len());
        let mut y = 0.0;
        for ((row_block, row), row_pa) in rows.iter().zip(pass_a) {
            let is_head = row_block.kind == BlockKind::TableHead;
            let mut h = row_min;
            let start = cells.len();
            for (c, (cell, pa)) in row.iter().take(columns).zip(row_pa).enumerate() {
                let inner = col_w[c] - 2.0 * CELL_PAD_X;
                let wrap_inner = inner.max(8.0);
                let (text_w, text_h, wrap, body_cell) = if pa.natural_width <= wrap_inner {
                    let body_cell = match pa.body {
                        Some(b) => OnceCell::from(b),
                        None => OnceCell::new(),
                    };
                    (
                        pa.natural_width,
                        pa.single_line_height,
                        100_000.0,
                        body_cell,
                    )
                } else {
                    let wrap_bits = wrap_inner.to_bits();
                    let cached_wrapped = if pa.cacheable {
                        let raw = doc.slice(cell.range.clone());
                        self.cell_cache
                            .map(is_head)
                            .get(trim_cell_ascii(raw.as_ref()))
                            .and_then(|m| m.wrapped)
                            .filter(|w| w.inner_bits == wrap_bits)
                    } else {
                        None
                    };
                    if let Some(w) = cached_wrapped {
                        (w.width, w.height, wrap_inner, OnceCell::new())
                    } else if pa.plain {
                        let raw = doc.slice(cell.range.clone());
                        let trimmed = trim_cell_ascii(raw.as_ref());
                        let g = self.text.rich_geometry(RichLine {
                            text: trimmed,
                            runs: &[],
                            wrap_width: Some(wrap_inner),
                        });
                        let text_w = geometry_width(&g);
                        let text_h = g.height();
                        if pa.cacheable
                            && let Some(m) = self.cell_cache.map_mut(is_head).get_mut(trimmed)
                        {
                            m.wrapped = Some(WrappedMetrics {
                                inner_bits: wrap_bits,
                                width: text_w,
                                height: text_h,
                            });
                        }
                        (text_w, text_h, wrap_inner, OnceCell::new())
                    } else {
                        let body = match pa.body {
                            Some(b) if b.layout.segments.iter().all(|s| s.maths.is_empty()) => {
                                let (seg_tops, geometry, _) =
                                    self.shape_segments(&b.layout, wrap_inner, 0.0, true);
                                Body {
                                    layout: b.layout,
                                    seg_tops,
                                    geometry,
                                    range: b.range,
                                    wrap: wrap_inner,
                                }
                            }
                            _ => self.lay_cell(doc, parse, cell, reveal.clone(), wrap_inner),
                        };
                        let text_w = body.width();
                        let text_h = body_height(&body);
                        if pa.cacheable {
                            let raw = doc.slice(cell.range.clone());
                            if let Some(m) = self
                                .cell_cache
                                .map_mut(is_head)
                                .get_mut(trim_cell_ascii(raw.as_ref()))
                            {
                                m.wrapped = Some(WrappedMetrics {
                                    inner_bits: wrap_bits,
                                    width: text_w,
                                    height: text_h,
                                });
                            }
                        }
                        (text_w, text_h, wrap_inner, OnceCell::from(body))
                    }
                };
                h = h.max(text_h + 2.0 * CELL_PAD_Y);
                let slack = (inner - text_w).max(0.0);
                let dx = match aligns[c] {
                    Align::Left => 0.0,
                    Align::Center => slack / 2.0,
                    Align::Right => slack,
                };
                cells.push(GridCell {
                    block: cell.clone(),
                    body: body_cell,
                    origin: vec2(col_x[c] + CELL_PAD_X + dx, y + CELL_PAD_Y),
                    wrap,
                });
            }
            row_cells_ranges.push(start..cells.len());
            row_y.push(y);
            row_h.push(h);
            y += h;
        }
        let sorted_cells = cells
            .windows(2)
            .all(|w| w[0].block.range.end <= w[1].block.range.end);
        let grid = Rc::new(Grid {
            cells,
            row_cells: row_cells_ranges,
            col_x,
            col_w,
            row_y,
            row_h,
            has_head: rows
                .first()
                .is_some_and(|r| r.0.kind == BlockKind::TableHead),
            sorted_cells,
        });
        if self.table_cache.len() >= TABLE_CACHE_CAP {
            self.table_cache.clear();
        }
        self.table_cache.insert(cache_key, Rc::clone(&grid));
        grid
    }

    fn lay_cell(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        cell: &inkmark_parse::Block,
        reveal: Option<Reveal>,
        wrap: f32,
    ) -> Body {
        let leaf = Leaf {
            block: cell.clone(),
            containers: Vec::new(),
        };
        let layout = self.prepare_layout(
            doc,
            &parse.map,
            &leaf,
            reveal,
            wrap,
            Some(self.selection.head),
        );
        let (seg_tops, geometry, _) = self.shape_segments(&layout, wrap, 0.0, true);
        Body {
            layout,
            seg_tops,
            geometry,
            range: cell.range.clone(),
            wrap,
        }
    }

    fn place_line(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        line: usize,
        width: f32,
    ) -> Option<Rc<Placed>> {
        let leaf = leaf_at_line(doc, parse, line)?;
        Some(self.place_cached(doc, parse, leaf, width))
    }

    // ---- caret -----------------------------------------------------------------

    /// Geometry of a non-blank, non-long-line raw line outside any leaf
    /// (e.g. a link reference definition).
    fn raw_line_geometry(
        &mut self,
        doc: &Document,
        line: usize,
    ) -> Option<(Range<usize>, LineGeometry)> {
        let range = doc.line_range(line);
        if range.len() > crate::long_line::LONG_LINE {
            return None;
        }
        let text = doc.slice(range.clone());
        if text
            .trim_start_matches(|c: char| c.is_whitespace() || c == '>')
            .is_empty()
        {
            return None;
        }
        Some((range, self.text.geometry(&text)))
    }

    /// The caret in document coordinates: (top y, left x from content left, height).
    fn caret_doc(&mut self, doc: &Document, parse: &ParseOutput, frame: Frame) -> (f64, f32, f32) {
        let head = self.selection.head;
        let line = doc.byte_to_line(head);
        let upstream = self.upstream();
        match self.place_line(doc, parse, line, frame.width) {
            Some(p) => {
                let r = self.placed_caret_rect(doc, parse, &p, head, upstream);
                let top = self.lines.heights.offset_of(p.first_line) + f64::from(r.top());
                (top, p.indent + r.left(), r.height())
            }
            None => {
                let top = self.lines.heights.offset_of(line);
                if let Some((range, geom)) = self.raw_line_geometry(doc, line) {
                    let rel = head.saturating_sub(range.start).min(range.len());
                    let r = geom.caret_rect_affine(rel, CARET_WIDTH, upstream);
                    (top + f64::from(r.top()), r.left(), r.height())
                } else {
                    (top, 0.0, self.text.row_height())
                }
            }
        }
    }

    /// The source offset at document height `y`, content x `x`.
    fn offset_at_doc(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        frame: Frame,
        y: f64,
        x: f32,
    ) -> usize {
        let at = self.lines.heights.line_at(y.max(0.0));
        match self.place_line(doc, parse, at.line, frame.width) {
            Some(p) => {
                let local = (y - self.lines.heights.offset_of(p.first_line)) as f32;
                let (at, upstream) = self.placed_hit(doc, parse, &p, vec2(x - p.indent, local));
                self.hit_upstream = upstream;
                at
            }
            None => {
                if let Some((range, geom)) = self.raw_line_geometry(doc, at.line) {
                    let local = (y - self.lines.heights.offset_of(at.line)) as f32;
                    let (d, upstream) = geom.hit_affine(vec2(x, local));
                    self.hit_upstream = upstream;
                    range.start + d
                } else {
                    self.hit_upstream = false;
                    doc.line_to_byte(at.line)
                }
            }
        }
    }

    fn offset_at(&mut self, doc: &Document, parse: &ParseOutput, frame: Frame, pos: Pos2) -> usize {
        let y =
            self.lines.heights.anchor_y(self.lines.anchor) + f64::from(pos.y - frame.rect.top());
        self.offset_at_doc(doc, parse, frame, y, pos.x - frame.left)
    }

    /// Whether `offset` is a place the caret can show at, with the reveal
    /// state it would have there. When `offset` sits inside invisible table
    /// syntax or a hidden span, returns a jump target past that gap so `step`
    /// crosses arbitrarily long delimiter rows or hidden spans without
    /// scanning grapheme by grapheme.
    fn visibility_step(
        &self,
        doc: &Document,
        parse: &ParseOutput,
        offset: usize,
        forward: bool,
    ) -> StepVisibility {
        let line = doc.byte_to_line(offset);
        let Some(mut leaf) = leaf_at_line(doc, parse, line) else {
            return StepVisibility::Visible;
        };
        if matches!(leaf.block.kind, BlockKind::Table { .. }) {
            // In a table only places inside a cell's text are stops; pipes,
            // padding and the delimiter row aren't.
            let mut next_cell: Option<usize> = None;
            let mut prev_cell: Option<usize> = None;
            let mut inside = None;
            for (_, cells) in parse.blocks.table_rows(&leaf.block) {
                for cell in cells {
                    if cell.range.is_empty() {
                        continue;
                    }
                    if cell.range.start <= offset && offset <= cell.range.end {
                        inside = Some(cell);
                        break;
                    }
                    if forward && cell.range.start > offset && next_cell.is_none() {
                        next_cell = Some(cell.range.start);
                    }
                    if !forward && cell.range.end < offset {
                        prev_cell = Some(cell.range.end);
                    }
                }
                if inside.is_some() {
                    break;
                }
            }
            let Some(cell) = inside else {
                let jump = if forward {
                    next_cell
                        .or_else(|| (leaf.block.range.end > offset).then_some(leaf.block.range.end))
                } else {
                    prev_cell.or_else(|| {
                        (leaf.block.range.start < offset).then_some(leaf.block.range.start)
                    })
                };
                return jump.map_or(StepVisibility::Hidden, StepVisibility::Jump);
            };
            leaf = Leaf {
                block: cell,
                containers: Vec::new(),
            };
        }
        let layout = live_layout::build(
            doc,
            &parse.map,
            &leaf,
            Some(reveal_at(doc, offset)),
            &self.theme,
            &[],
            None,
        );
        let (seg, d) = layout.display_pos(offset);
        if layout.source_pos(seg, d) == offset {
            return StepVisibility::Visible;
        }
        // Jump across a hidden span on the same line without skipping any
        // span or line boundary that could change reveal state.
        let line_range = doc.line_range(line);
        let probe_end = offset.saturating_add(1).min(doc.len());
        if let Some(span) = parse
            .map
            .spans_in(offset..probe_end)
            .into_iter()
            .find(|s| s.range.start <= offset && offset < s.range.end)
        {
            let target = if forward {
                span.range.end.min(line_range.end)
            } else {
                span.range.start.max(line_range.start)
            };
            if (forward && target > offset) || (!forward && target < offset) {
                return StepVisibility::Jump(target);
            }
        }
        StepVisibility::Hidden
    }

    /// Steps `from` one unit left or right (using `one`), skipping hidden bytes.
    ///
    /// A long-line notice (see `live_layout::long_notice`) is crossed whole
    /// by a move, without reading the source it stands for. A selection
    /// stops at its edge rather than taking the whole block, and a delete at
    /// its edge takes one unit of the source, as the code pane would.
    fn step_from(
        &self,
        doc: &Document,
        parse: &ParseOutput,
        from: usize,
        forward: bool,
        one: impl Fn(usize) -> usize,
        purpose: Step,
    ) -> usize {
        // The edge facing the step, and the one across.
        let edges = |block: Range<usize>| {
            if forward {
                (block.start, block.end)
            } else {
                (block.end, block.start)
            }
        };
        if let Some(block) = notice_at(doc, parse, from) {
            let (near, far) = edges(block);
            if from == near {
                return match purpose {
                    Step::Move => far,
                    Step::Select => from,
                    Step::Delete => one(from),
                };
            }
        }
        const MAX_STEP_ITERS: usize = 4096;
        let mut at = from;
        let mut pending_jump: Option<usize> = None;
        for _ in 0..MAX_STEP_ITERS {
            let next = match pending_jump.take() {
                Some(target) => target,
                None => one(at),
            };
            if next == at {
                return at;
            }
            at = next;
            // Into a notice from outside it (a word step can): to the edge
            // across for a move, to the edge crossed otherwise.
            if let Some(block) = notice_at(doc, parse, at).filter(|b| b.start < at && at < b.end) {
                let (near, far) = edges(block);
                return if purpose == Step::Move { far } else { near };
            }
            match self.visibility_step(doc, parse, at, forward) {
                StepVisibility::Visible => return at,
                StepVisibility::Jump(target) => {
                    if (forward && target > at) || (!forward && target < at) {
                        pending_jump = Some(target);
                    }
                }
                StepVisibility::Hidden => {}
            }
        }
        debug_assert!(
            false,
            "LiveView::step_from exceeded {MAX_STEP_ITERS} iterations"
        );
        at
    }

    /// One step left or right (by grapheme or word), skipping hidden bytes.
    fn step(
        &self,
        doc: &Document,
        parse: &ParseOutput,
        forward: bool,
        word: bool,
        purpose: Step,
    ) -> usize {
        let one = |at| match (forward, word) {
            (true, false) => motion::next_grapheme(doc, at),
            (true, true) => motion::next_word(doc, at),
            (false, false) => motion::prev_grapheme(doc, at),
            (false, true) => motion::prev_word(doc, at),
        };
        self.step_from(doc, parse, self.selection.head, forward, one, purpose)
    }

    /// Moves an end of the selection that lies inside a long-line notice
    /// to the notice's end, where it is drawn, so an edit happens where the
    /// caret shows. (The code pane can leave it anywhere in the line.)
    fn settle_in_notice(&mut self, doc: &Document, parse: &ParseOutput) {
        let settle = |at: usize| match notice_at(doc, parse, at) {
            Some(block) if block.start < at && at < block.end => block.end,
            _ => at,
        };
        let (anchor, head) = (settle(self.selection.anchor), settle(self.selection.head));
        if (anchor, head) != (self.selection.anchor, self.selection.head) {
            self.selection = Selection { anchor, head };
            self.preferred_x = None;
        }
    }

    fn move_to(&mut self, target: usize, extend: bool) {
        if extend {
            self.selection.head = target;
        } else {
            self.selection = Selection::caret(target);
        }
        self.preferred_x = None;
        self.reveal_caret = REVEAL_FRAMES;
        // Moving the caret ends the typing group, even if it comes back to
        // the same spot (the code pane does the same).
        self.seal_undo = true;
    }

    fn move_vertical(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        frame: Frame,
        dy: f32,
        extend: bool,
    ) {
        // The caret moves by document height, so its own block and whatever
        // it crosses need their real heights first: the caret's y comes from
        // the block's layout, and the target is found in the height cache.
        // One move's worth, never the whole prefix.
        let caret_line = doc.byte_to_line(self.selection.head.min(doc.len()));
        let first = Self::block_start(doc, parse, caret_line);
        let end = leaf_lines(doc, parse, first).map_or(first + 1, |(_, last)| last + 1);
        if self.block_unmeasured(first, end) {
            self.store_block(doc, parse, first, frame.width);
        }
        let reach = f64::from(dy.abs() + self.text.row_height());
        if dy < 0.0 {
            self.measure_above(doc, parse, first, reach, frame.width);
        } else {
            let heights = &self.lines.heights;
            let block = heights.offset_of(end.min(heights.len())) - heights.offset_of(first);
            self.measure_below(doc, parse, first, block + reach, frame.width);
        }
        let (top, x, height) = self.caret_doc(doc, parse, frame);
        let x = self.preferred_x.unwrap_or(x);
        let mut y = if dy < 0.0 {
            top - 1.0 + f64::from(dy + 1.0).min(0.0)
        } else {
            top + f64::from(height) + 1.0 + f64::from(dy - 1.0).max(0.0)
        };
        // Padding around headings, tables, and code blocks maps back to the
        // same row (or behind the caret on a revealed image line); creep in
        // small steps first, then jump past the rest of any tall non-text
        // block so the caret never oscillates or gets trapped.
        let head = self.selection.head;
        let mut target = head;
        for step in 0..32 {
            if y < 0.0 {
                target = 0;
                break;
            }
            if y >= self.lines.heights.total() {
                target = doc.len();
                break;
            }
            let candidate = self.offset_at_doc(doc, parse, frame, y, x);
            let progressed = if dy > 0.0 {
                candidate > head
            } else {
                candidate < head
            };
            if progressed {
                target = candidate;
                break;
            }
            if step < 8 {
                y += 4.0f64.copysign(f64::from(dy));
            } else {
                let at = self.lines.heights.line_at(y.max(0.0));
                let (b_first, b_last) =
                    leaf_lines(doc, parse, at.line).unwrap_or((at.line, at.line));
                if dy > 0.0 {
                    let next_line = (b_last + 1).min(self.lines.heights.len());
                    if next_line < doc.line_count() && !self.lines.heights.is_measured(next_line) {
                        self.store_block(doc, parse, next_line, frame.width);
                    }
                    let b_end = self.lines.heights.offset_of(next_line);
                    y = (b_end + 1.0).max(y + 4.0);
                } else {
                    if b_first > 0 && !self.lines.heights.is_measured(b_first - 1) {
                        let prev = Self::block_start(doc, parse, b_first - 1);
                        self.store_block(doc, parse, prev, frame.width);
                    }
                    let b_start = self.lines.heights.offset_of(b_first);
                    y = (b_start - 1.0).min(y - 4.0);
                }
            }
        }
        // Into a long-line notice from outside it: on the edge facing the
        // caret, whichever of its glyphs is under x, as the code pane enters
        // the line's first or last row.
        if let Some(block) = notice_at(doc, parse, target)
            && !block.contains(&head)
            && head != block.end
        {
            target = if dy < 0.0 { block.end } else { block.start };
        }
        let upstream = self.hit_upstream && target != 0 && target != doc.len();
        self.move_to(target, extend);
        self.upstream_at = upstream.then_some(target);
        self.preferred_x = Some(x);
    }

    fn upstream(&self) -> bool {
        self.upstream_at == Some(self.selection.head)
    }

    /// Start or end of the caret's visual row, and whether that end is
    /// upstream (see `upstream_at`).
    fn row_edge(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        frame: Frame,
        end: bool,
    ) -> (usize, bool) {
        let head = self.selection.head;
        let line = doc.byte_to_line(head);
        let upstream = self.upstream();
        let Some(p) = self.place_line(doc, parse, line, frame.width) else {
            if let Some((range, geom)) = self.raw_line_geometry(doc, line) {
                let rel = head.saturating_sub(range.start).min(range.len());
                let row = geom.row_of_affine(rel, upstream);
                let (d, up) = if end {
                    geom.hit_row_affine(row, f32::INFINITY)
                } else {
                    (geom.rows[row].start, false)
                };
                return (range.start + d, up);
            }
            let range = doc.line_range(line);
            return (if end { range.end } else { range.start }, false);
        };
        self.placed_row_edge(doc, parse, &p, head, end, upstream)
    }

    // ---- input ---------------------------------------------------------------

    /// Keyboard, clipboard and IME input. Each edit is re-parsed before
    /// the next event, so navigation never reads a stale map.
    fn handle_events(&mut self, ui: &Ui, doc: &mut Document, state: &mut ParseState, frame: Frame) {
        let events = ui.input(|i| i.events.clone());
        for event in events {
            let parse = state.output();
            if !matches!(event, Event::Copy) {
                self.settle_in_notice(doc, parse);
            }
            let edited = match event {
                Event::Copy | Event::Cut => {
                    let range = self.selection.range();
                    if range.is_empty() {
                        false
                    } else {
                        ui.ctx().copy_text(doc.slice(range.clone()).into_owned());
                        matches!(event, Event::Cut) && self.delete(doc, range, EditKind::Other)
                    }
                }
                Event::Paste(text) => {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    let text = self.fit_to_cell(doc, parse, text);
                    self.replace_selection(doc, &text, EditKind::Other)
                }
                Event::Text(text) if self.preedit.is_empty() => {
                    let text = self.fit_to_cell(doc, parse, text);
                    self.replace_selection(doc, &text, EditKind::Typing)
                }
                Event::Ime(ImeEvent::Preedit { text, .. }) => {
                    // An unchanged echo, including the empty preedit fcitx
                    // sends every frame, must not arm reveal. That countdown
                    // would pull the caret back on screen and undo a scroll.
                    if text == self.preedit {
                        false
                    } else {
                        let starting = self.preedit.is_empty() && !text.is_empty();
                        self.preedit = text;
                        self.reveal_caret = REVEAL_FRAMES;
                        let range = self.selection.range();
                        starting && self.delete(doc, range, EditKind::Other)
                    }
                }
                Event::Ime(ImeEvent::Commit(text)) => {
                    self.preedit.clear();
                    let text = self.fit_to_cell(doc, parse, text);
                    self.replace_selection(doc, &text, EditKind::Typing)
                }
                Event::Ime(ImeEvent::DeleteSurrounding {
                    before_chars,
                    after_chars,
                }) => {
                    // Widens any active selection on both sides (matching the
                    // IME contract where DeleteSurrounding precedes a Commit),
                    // stepping over hidden live-view syntax and clamping to
                    // the current table cell so pipes are never deleted.
                    let orig = self.selection.range();
                    let mut range = orig.clone();
                    for _ in 0..before_chars {
                        range.start = self.step_from(
                            doc,
                            parse,
                            range.start,
                            false,
                            |at| doc.prev_char_boundary(at),
                            Step::Delete,
                        );
                    }
                    for _ in 0..after_chars {
                        range.end = self.step_from(
                            doc,
                            parse,
                            range.end,
                            true,
                            |at| doc.next_char_boundary(at),
                            Step::Delete,
                        );
                    }
                    if let Some(cell) = self.cell_text_range(doc, parse) {
                        range.start = range.start.max(cell.start).min(orig.start);
                        range.end = range.end.min(cell.end).max(orig.end);
                    }
                    self.delete(doc, range, EditKind::Other)
                }
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } if self.preedit.is_empty() => self.handle_key(doc, parse, frame, key, modifiers),
                _ => false,
            };
            if edited && let Some(wait) = state.update(doc) {
                ui.ctx().request_repaint_after(wait);
            }
        }
    }

    // ---- editing --------------------------------------------------------------

    fn after_edit(&mut self, doc: &Document) {
        self.sync(doc, false);
        self.preferred_x = None;
        self.reveal_caret = REVEAL_FRAMES;
    }

    fn apply_plan(&mut self, doc: &mut Document, plan: EditPlan) -> bool {
        if std::mem::take(&mut self.seal_undo) {
            doc.seal_undo_step();
        }
        if plan.edits.is_empty()
            || doc
                .apply(plan.edits, self.selection, plan.selection, plan.kind)
                .is_err()
        {
            return false;
        }
        self.selection = plan.selection;
        self.after_edit(doc);
        true
    }

    /// Right-click: the caret moves to the pointer (unless it's inside the
    /// selection), then a menu offers table commands. Returns whether an
    /// edit was made.
    fn context_menu(
        &mut self,
        response: &Response,
        doc: &mut Document,
        state: &mut ParseState,
        frame: Frame,
    ) -> bool {
        if response.secondary_clicked()
            && let Some(pos) = response.interact_pointer_pos()
        {
            let at = self.offset_at(doc, state.output(), frame, pos);
            if !self.selection.range().contains(&at) {
                self.move_to(at, false);
                self.preedit.clear();
            }
        }
        let mut chosen = None;
        response.context_menu(|ui| {
            let in_table = tables::table_start(doc, state.output(), self.selection.head).is_some();
            let mut item = |ui: &mut Ui, label: &str, hint: &str, command| {
                if ui
                    .add(egui::Button::new(label).shortcut_text(hint))
                    .clicked()
                {
                    chosen = Some(command);
                    ui.close();
                }
            };
            use tables::{Align, TableCommand::*, TableOp::*};
            let hint = |action: Action| self.keys.shortcut_text(action);
            if in_table {
                item(
                    ui,
                    "Insert row above",
                    &hint(Action::InsertRowAbove),
                    Edit(InsertRowAbove),
                );
                item(
                    ui,
                    "Insert row below",
                    &hint(Action::InsertRowBelow),
                    Edit(InsertRowBelow),
                );
                item(
                    ui,
                    "Insert column left",
                    &hint(Action::InsertColumnLeft),
                    Edit(InsertColumnLeft),
                );
                item(
                    ui,
                    "Insert column right",
                    &hint(Action::InsertColumnRight),
                    Edit(InsertColumnRight),
                );
                ui.separator();
                item(ui, "Delete row", &hint(Action::DeleteRow), Edit(DeleteRow));
                item(
                    ui,
                    "Delete column",
                    &hint(Action::DeleteColumn),
                    Edit(DeleteColumn),
                );
                ui.separator();
                item(ui, "Move row up", &hint(Action::MoveRowUp), Edit(MoveRowUp));
                item(
                    ui,
                    "Move row down",
                    &hint(Action::MoveRowDown),
                    Edit(MoveRowDown),
                );
                item(
                    ui,
                    "Move column left",
                    &hint(Action::MoveColumnLeft),
                    Edit(MoveColumnLeft),
                );
                item(
                    ui,
                    "Move column right",
                    &hint(Action::MoveColumnRight),
                    Edit(MoveColumnRight),
                );
                ui.separator();
                ui.menu_button("Align column", |ui| {
                    item(ui, "Left", "", Edit(Align(Align::Left)));
                    item(ui, "Center", "", Edit(Align(Align::Center)));
                    item(ui, "Right", "", Edit(Align(Align::Right)));
                    item(ui, "None", "", Edit(Align(Align::None)));
                });
                item(ui, "Format table", &hint(Action::FormatTable), Edit(Format));
            } else {
                item(ui, "Insert table", &hint(Action::InsertTable), Insert);
            }
        });
        let Some(command) = chosen else {
            return false;
        };
        let (plan, _) = tables::run(doc, state.output(), self.selection.head, command);
        let Some(plan) = plan else { return false };
        let edited = self.apply_plan(doc, plan);
        if edited {
            state.update(doc);
        }
        edited
    }

    /// Notices the caret leaving a table whose text it changed (edits
    /// undone don't count) and re-pads that table, as an undo step of its
    /// own, when `format_tables_on_leave` is enabled. A table only moved
    /// through is left as it is.
    fn repad_left_table(&mut self, doc: &mut Document, state: &mut ParseState) {
        if !self.format_tables_on_leave {
            self.table_visit = None;
            return;
        }
        // Only while this pane has the keyboard: a caret mirrored from the
        // code pane, and edits made there, aren't the live pane's.
        if !self.focused {
            self.table_visit = None;
            return;
        }
        let parse = state.output();
        let here = tables::table_start(doc, parse, self.selection.head);
        let visit = self.table_visit.take();
        let enter = |doc: &Document, start: usize| {
            tables::table_text(doc, parse, start).map(|text| (start, text))
        };
        let Some((start, entered)) = visit else {
            self.table_visit = here.and_then(|s| enter(doc, s));
            return;
        };
        if here == Some(start) {
            self.table_visit = Some((start, entered));
            return;
        }
        let changed = tables::table_text(doc, parse, start).is_some_and(|now| now != entered);
        let format = if changed {
            tables::format_table(doc, parse, start, self.selection)
        } else {
            None
        };
        if let Some((edit, after)) = format {
            doc.seal_undo_step();
            if doc
                .apply(vec![edit], self.selection, after, EditKind::Other)
                .is_ok()
            {
                doc.seal_undo_step();
                self.selection = after;
                self.after_edit(doc);
                state.update(doc);
            }
        }
        let parse = state.output();
        self.table_visit = tables::table_start(doc, parse, self.selection.head)
            .and_then(|s| tables::table_text(doc, parse, s).map(|t| (s, t)));
    }

    /// Replaces the selection with `text` (a source patch of exactly that).
    fn replace_selection(&mut self, doc: &mut Document, text: &str, kind: EditKind) -> bool {
        let range = self.selection.range();
        if range.is_empty() && text.is_empty() {
            return false;
        }
        let caret = range.start + text.len();
        self.apply_plan(
            doc,
            EditPlan {
                edits: vec![Edit::replace(range, text)],
                selection: Selection::caret(caret),
                kind,
            },
        )
    }

    fn delete(&mut self, doc: &mut Document, range: Range<usize>, kind: EditKind) -> bool {
        if range.is_empty() {
            return false;
        }
        let caret = range.start;
        self.apply_plan(
            doc,
            EditPlan {
                edits: vec![Edit::delete(range)],
                selection: Selection::caret(caret),
                kind,
            },
        )
    }

    fn undo(&mut self, doc: &mut Document, redo: bool) -> bool {
        let selection = if redo { doc.redo() } else { doc.undo() };
        let Some(selection) = selection else {
            return false;
        };
        self.selection = selection;
        self.after_edit(doc);
        true
    }

    /// The table around the caret: its rows (with cells), and the caret's
    /// row and column. `None` outside tables and on the delimiter row.
    fn table_at_caret(&self, doc: &Document, parse: &ParseOutput) -> Option<TableAt> {
        let head = self.selection.head;
        let line = doc.byte_to_line(head);
        let leaf = leaf_at_line(doc, parse, line)?;
        if !matches!(leaf.block.kind, BlockKind::Table { .. }) {
            return None;
        }
        let mut rows = parse.blocks.table_rows(&leaf.block);
        // pulldown-cmark pads short rows with zero-width cells at the next
        // line's start; they have no text to visit.
        for (_, cells) in &mut rows {
            cells.retain(|c| !c.range.is_empty());
        }
        let row = rows
            .iter()
            .position(|(r, _)| doc.byte_to_line(r.range.start) == line)?;
        let col = rows[row]
            .1
            .iter()
            .rposition(|c| c.range.start <= head)
            .unwrap_or(0);
        Some(TableAt { rows, row, col })
    }

    /// The editable text of the table cell holding the caret (its range
    /// without padding), or `None` outside tables.
    fn cell_text_range(&self, doc: &Document, parse: &ParseOutput) -> Option<Range<usize>> {
        let t = self.table_at_caret(doc, parse)?;
        let cell = t.rows[t.row].1.get(t.col)?;
        let text = doc.slice(cell.range.clone());
        let start = cell.range.start + (text.len() - text.trim_start().len());
        let end = cell.range.end - (text.len() - text.trim_end().len());
        Some(start..end.max(start))
    }

    /// Text going into a table cell can't split it: `|` is escaped and line
    /// breaks become spaces. Elsewhere `text` is unchanged.
    fn fit_to_cell(&self, doc: &Document, parse: &ParseOutput, text: String) -> String {
        if self.table_at_caret(doc, parse).is_none() {
            return text;
        }
        text.replace('|', "\\|").replace('\n', " ")
    }

    /// Tab / Shift+Tab / Enter inside a table. `None` when not in one.
    fn table_key(
        &mut self,
        doc: &mut Document,
        parse: &ParseOutput,
        key: Key,
        shift: bool,
    ) -> Option<bool> {
        let t = self.table_at_caret(doc, parse)?;
        let cells: Vec<(usize, usize)> = t
            .rows
            .iter()
            .enumerate()
            .flat_map(|(r, (_, cells))| (0..cells.len()).map(move |c| (r, c)))
            .collect();
        let here = cells.iter().position(|&rc| rc == (t.row, t.col))?;
        let goto = |this: &mut Self, (r, c): (usize, usize)| {
            let at = cell_text_start(doc, &t.rows[r].1[c]);
            this.move_to(at, false);
            false
        };
        Some(match key {
            Key::Tab if shift => here.checked_sub(1).is_some_and(|k| goto(self, cells[k])),
            Key::Tab if here + 1 < cells.len() => goto(self, cells[here + 1]),
            Key::Tab => self.add_table_row(doc, parse, &t),
            // A line break would end the row; Shift+Enter does nothing here.
            Key::Enter if shift => {
                self.hint = Some("A line break would end the table row");
                false
            }
            Key::Enter if t.row + 1 < t.rows.len() => {
                let below = &t.rows[t.row + 1].1;
                if below.is_empty() {
                    false
                } else {
                    goto(self, (t.row + 1, t.col.min(below.len() - 1)))
                }
            }
            Key::Enter => self.add_table_row(doc, parse, &t),
            _ => return None,
        })
    }

    /// Adds an empty row at the bottom of the table and puts the caret in its
    /// first cell. Inserts after the table's last source line (the delimiter
    /// row for header-only tables) and preserves container prefixes (`> `,
    /// list indentation).
    fn add_table_row(&mut self, doc: &mut Document, parse: &ParseOutput, t: &TableAt) -> bool {
        let columns = t.rows.iter().map(|r| r.1.len()).max().unwrap_or(1).max(1);
        let row = &t.rows[t.row].0;
        let row_line = doc.byte_to_line(row.range.end.saturating_sub(1).max(row.range.start));
        let last_line = leaf_lines(doc, parse, row_line).map_or(row_line, |(_, last)| last);
        let last_range = doc.line_range(last_line);
        let end = last_range.end;
        let prefix = tables::continuation_prefix(&doc.slice(last_range)).to_owned();
        let text = format!("\n{prefix}|{}", "  |".repeat(columns));
        // After "\n{prefix}| ", between the first cell's two spaces.
        let caret = end + 1 + prefix.len() + 2;
        self.apply_plan(
            doc,
            EditPlan {
                edits: vec![Edit::insert(end, text)],
                selection: Selection::caret(caret),
                kind: EditKind::Other,
            },
        )
    }

    /// Whether the caret is in a code, HTML, or frontmatter block, where Enter
    /// keeps indentation instead of starting a paragraph.
    fn in_code(&self, doc: &Document, parse: &ParseOutput) -> bool {
        leaf_at_line(doc, parse, doc.byte_to_line(self.selection.head)).is_some_and(|l| {
            matches!(
                l.block.kind,
                BlockKind::CodeBlock { .. } | BlockKind::HtmlBlock | BlockKind::Frontmatter
            )
        })
    }

    /// Returns whether the key edited the document.
    fn handle_key(
        &mut self,
        doc: &mut Document,
        parse: &ParseOutput,
        frame: Frame,
        key: Key,
        modifiers: Modifiers,
    ) -> bool {
        let mut from_table = false;
        if let Some((action, extend)) = self.keys.editor_gesture(key, modifiers)
            && let Some(edited) =
                self.run_editor_action(doc, parse, action, extend, &mut from_table)
        {
            return edited;
        }
        // A table chord that doesn't apply keeps the key's ordinary meaning,
        // so Ctrl+Alt+Left still moves by word. An unbound Ctrl chord does
        // not: word motion is itself a binding.
        let word = from_table && modifiers.command;
        let shift = modifiers.shift;
        // Plain Tab and Enter move between table cells. Their Ctrl and Alt
        // chords are actions, so they were already handled above.
        if !modifiers.command
            && !modifiers.alt
            && matches!(key, Key::Tab | Key::Enter)
            && let Some(edited) = self.table_key(doc, parse, key, shift)
        {
            return edited;
        }
        let sel = self.selection;
        let range = sel.range();
        match key {
            Key::Backspace | Key::Delete if !range.is_empty() => {
                return self.delete(doc, range, EditKind::Deleting);
            }
            Key::Backspace => {
                if !word && let Some(plan) = commands::smart_backspace(doc, sel) {
                    return self.apply_plan(doc, plan);
                }
                let start = self.step(doc, parse, false, word, Step::Delete);
                // In a table, deleting stops at the cell's edge: past it are
                // pipes, which would break the row.
                if let Some(text) = self.cell_text_range(doc, parse)
                    && start < text.start
                {
                    return false;
                }
                return self.delete(doc, start..sel.head, EditKind::Deleting);
            }
            Key::Delete => {
                let end = self.step(doc, parse, true, word, Step::Delete);
                if let Some(text) = self.cell_text_range(doc, parse)
                    && end > text.end
                {
                    return false;
                }
                return self.delete(doc, sel.head..end, EditKind::Deleting);
            }
            Key::Enter if shift => return self.apply_plan(doc, commands::hard_break(doc, sel)),
            Key::Enter => {
                let ctx = EnterContext {
                    in_code: self.in_code(doc, parse),
                };
                return self.apply_plan(doc, commands::smart_enter(doc, sel, ctx));
            }
            Key::Tab => {
                if let Some(plan) = commands::indent_list(doc, sel, shift) {
                    return self.apply_plan(doc, plan);
                }
                return !shift && self.replace_selection(doc, "    ", EditKind::Typing);
            }
            Key::ArrowLeft if !shift && !range.is_empty() => self.move_to(range.start, false),
            Key::ArrowRight if !shift && !range.is_empty() => self.move_to(range.end, false),
            Key::ArrowLeft | Key::ArrowRight => {
                let purpose = if shift { Step::Select } else { Step::Move };
                let target = self.step(doc, parse, key == Key::ArrowRight, word, purpose);
                self.move_to(target, shift);
            }
            Key::ArrowUp => self.move_vertical(doc, parse, frame, -1.0, shift),
            Key::ArrowDown => self.move_vertical(doc, parse, frame, 1.0, shift),
            Key::PageUp => self.move_vertical(doc, parse, frame, -frame.rect.height(), shift),
            Key::PageDown => self.move_vertical(doc, parse, frame, frame.rect.height(), shift),
            Key::Home => {
                let (target, _) = self.row_edge(doc, parse, frame, false);
                self.move_to(target, shift);
            }
            Key::End => {
                let (target, upstream) = self.row_edge(doc, parse, frame, true);
                self.move_to(target, shift);
                self.upstream_at = upstream.then_some(target);
            }
            Key::Escape if !range.is_empty() => self.move_to(sel.head, false),
            _ => {}
        }
        false
    }

    /// Runs a chord from the key table. `None` when a table action doesn't
    /// apply, so the key falls through; `from_table` says that's why.
    /// `Some` is whether the document changed (moving the caret does not).
    fn run_editor_action(
        &mut self,
        doc: &mut Document,
        parse: &ParseOutput,
        action: Action,
        extend: bool,
        from_table: &mut bool,
    ) -> Option<bool> {
        if let Some(command) = tables::command(action) {
            return match tables::run(doc, parse, self.selection.head, command) {
                (Some(plan), _) => Some(self.apply_plan(doc, plan)),
                (None, true) => Some(false),
                (None, false) => {
                    *from_table = true;
                    None
                }
            };
        }
        let sel = self.selection;
        let range = sel.range();
        let head = sel.head;
        if let Some(level) = action.heading_level() {
            return Some(self.apply_plan(doc, commands::set_heading(doc, sel, level)));
        }
        match action {
            Action::Undo => Some(self.undo(doc, false)),
            Action::Redo => Some(self.undo(doc, true)),
            Action::Bold => {
                Some(self.apply_plan(doc, commands::toggle_wrap(doc, sel, "**", &["__"])))
            }
            Action::Italic => {
                Some(self.apply_plan(doc, commands::toggle_wrap(doc, sel, "*", &["_"])))
            }
            Action::Code => Some(self.apply_plan(doc, commands::toggle_wrap(doc, sel, "`", &[]))),
            Action::Strikethrough => {
                Some(self.apply_plan(doc, commands::toggle_wrap(doc, sel, "~~", &["~"])))
            }
            Action::Link => Some(self.apply_plan(doc, commands::insert_link(doc, sel))),
            Action::ToggleTask => Some(self.apply_plan(doc, commands::toggle_task(doc, sel))),
            Action::SelectAll => {
                self.selection = Selection {
                    anchor: 0,
                    head: doc.len(),
                };
                Some(false)
            }
            // Ctrl+Left with a selection collapses it, same as Left. The
            // word jump waits until the caret is alone.
            Action::WordLeft | Action::WordRight if !extend && !range.is_empty() => {
                let at = if action == Action::WordLeft {
                    range.start
                } else {
                    range.end
                };
                self.move_to(at, false);
                Some(false)
            }
            Action::WordLeft | Action::WordRight => {
                let purpose = if extend { Step::Select } else { Step::Move };
                let forward = action == Action::WordRight;
                self.move_to(self.step(doc, parse, forward, true, purpose), extend);
                Some(false)
            }
            Action::DeleteWordLeft | Action::DeleteWordRight if !range.is_empty() => {
                Some(self.delete(doc, range, EditKind::Deleting))
            }
            Action::DeleteWordLeft => {
                let start = self.step(doc, parse, false, true, Step::Delete);
                if let Some(text) = self.cell_text_range(doc, parse)
                    && start < text.start
                {
                    return Some(false);
                }
                Some(self.delete(doc, start..head, EditKind::Deleting))
            }
            Action::DeleteWordRight => {
                let end = self.step(doc, parse, true, true, Step::Delete);
                if let Some(text) = self.cell_text_range(doc, parse)
                    && end > text.end
                {
                    return Some(false);
                }
                Some(self.delete(doc, head..end, EditKind::Deleting))
            }
            Action::DocumentStart => {
                self.move_to(0, extend);
                Some(false)
            }
            Action::DocumentEnd => {
                self.move_to(doc.len(), extend);
                Some(false)
            }
            // Structural selection is a code-pane command. Swallow the chord
            // so it does not fall through into typing.
            Action::SelectWord | Action::SelectParagraph | Action::MatchBracket => Some(false),
            _ => None,
        }
    }

    fn handle_pointer(
        &mut self,
        ui: &Ui,
        response: &Response,
        doc: &Document,
        parse: &ParseOutput,
        frame: Frame,
    ) {
        let (pressed, down, pos, shift) = ui.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.pointer.interact_pos(),
                i.modifiers.shift,
            )
        });
        if !down {
            self.dragging = false;
        }
        let Some(pos) = pos else { return };
        if pressed && response.hovered() {
            let at = self.offset_at(doc, parse, frame, pos);
            self.move_to(at, shift);
            self.upstream_at = self.hit_upstream.then_some(at);
            self.reveal_caret = 0;
            self.preedit.clear();
            self.dragging = true;
        } else if self.dragging && down {
            let at = self.offset_at(doc, parse, frame, pos);
            self.selection.head = at;
            self.upstream_at = self.hit_upstream.then_some(at);
        }
        if response.double_clicked() {
            let word = motion::word_at(doc, self.selection.head);
            self.selection = Selection {
                anchor: word.start,
                head: word.end,
            };
        }
    }

    /// Scrolls the caret on screen. Returns whether the anchor moved; the
    /// caller measures that new viewport before paint.
    fn scroll_caret_into_view(
        &mut self,
        ui: &Ui,
        doc: &Document,
        parse: &ParseOutput,
        frame: Frame,
    ) -> bool {
        self.reveal_caret -= 1;
        let caret_line = doc.byte_to_line(self.selection.head.min(doc.len()));
        self.measure_around_line(doc, parse, caret_line, frame.width, frame.rect.height());
        let (top, _, height) = self.caret_doc(doc, parse, frame);
        let bottom = top + f64::from(height);
        let viewport = f64::from(frame.rect.height());
        let view_top = self.lines.heights.anchor_y(self.lines.anchor);
        let new_top = if top < view_top {
            Some(top)
        } else if bottom > view_top + viewport {
            Some((bottom - viewport).max(0.0))
        } else {
            None
        };
        let Some(new_top) = new_top else {
            self.reveal_caret = 0;
            return false;
        };
        self.lines.anchor = self.lines.heights.line_at(new_top);
        if self.reveal_caret > 0 {
            ui.ctx().request_repaint();
        }
        true
    }

    // ---- painting ----------------------------------------------------------------

    /// Paints the visible blocks; returns the caret rect if it is on screen.
    fn paint(
        &mut self,
        painter: &egui::Painter,
        doc: &Document,
        parse: &ParseOutput,
        changes: Option<&LineChanges>,
        frame: Frame,
    ) -> Option<Rect> {
        let rect = frame.rect;
        self.checkboxes.clear();
        self.copy_buttons.clear();
        let heights_len = self.lines.heights.len();
        if heights_len == 0 {
            return None;
        }
        // Normalize the anchor so it never sits on a zero-height line.
        let view_top = self.lines.heights.anchor_y(self.lines.anchor);
        self.lines.anchor = self.lines.heights.line_at(view_top);
        let mut line = self.lines.anchor.line;
        if let Some((first, _)) = leaf_lines(doc, parse, line) {
            line = first;
        }
        let mut y = rect.top() + (self.lines.heights.offset_of(line) - view_top) as f32;
        let mut leaves = parse.blocks.leaves_from(doc.line_to_byte(line)).peekable();
        let mut meshes = GlyphMeshes::default();
        let mut caret = None;
        let caret_line = doc.byte_to_line(self.selection.head);
        let selection = self.selection.range();
        let row = self.text.row_height();

        while y < rect.bottom() && line < doc.line_count() {
            let next_first = leaves.peek().map(|l| doc.byte_to_line(l.block.range.start));
            if next_first.is_none_or(|f| f > line) {
                // A line outside any leaf: blank, or raw (e.g. a link definition).
                let range = doc.line_range(line);
                let is_long = range.len() > crate::long_line::LONG_LINE;
                let text = Self::raw_line_text(doc, line);
                let height = self.raw_line_height(&text);
                let blank = text
                    .trim_start_matches(|c: char| c.is_whitespace() || c == '>')
                    .is_empty();
                let sel_overlaps = !selection.is_empty()
                    && (selection.start.max(range.start) < selection.end.min(range.end)
                        || (selection.end > range.end && selection.start <= range.end));
                let raw_geom = (!blank && !is_long && (sel_overlaps || line == caret_line))
                    .then(|| self.text.geometry(&text));
                if let Some(geom) = &raw_geom
                    && !selection.is_empty()
                {
                    let sel_start = selection.start.max(range.start);
                    let sel_end = selection.end.min(range.end);
                    let through_newline = selection.end > range.end && selection.start <= range.end;
                    if sel_start < sel_end || through_newline {
                        let mut rects = Vec::new();
                        geom.selection_rects(
                            sel_start - range.start..sel_end - range.start,
                            through_newline,
                            NEWLINE_WIDTH,
                            &mut rects,
                        );
                        for r in rects {
                            painter.rect_filled(
                                r.translate(vec2(frame.left, y)),
                                0.0,
                                self.theme.selection,
                            );
                        }
                    }
                }
                if !blank {
                    self.text
                        .draw_line(&mut meshes, &text, pos2(frame.left, y), self.theme.markup);
                }
                if let Some(changes) = changes
                    && !changes.is_empty()
                {
                    crate::gutter::paint_change_mark(
                        painter,
                        rect.left() + 4.0,
                        y,
                        y + height,
                        rect,
                        changes.mark(line),
                        &self.theme,
                    );
                }
                self.lines.heights.set_measured(line, height);
                if line == caret_line {
                    caret = Some(if let Some(geom) = &raw_geom {
                        let rel = self
                            .selection
                            .head
                            .saturating_sub(range.start)
                            .min(range.len());
                        geom.caret_rect_affine(rel, CARET_WIDTH, self.upstream())
                            .translate(vec2(frame.left, y))
                    } else {
                        Rect::from_min_size(
                            pos2(frame.left, y),
                            vec2(CARET_WIDTH, height.max(row * 0.8)),
                        )
                    });
                }
                y += height;
                line += 1;
                continue;
            }
            let leaf = leaves.next().expect("peeked");
            let p = self.place_cached(doc, parse, leaf, frame.width);
            // A second leaf on this line stacks under the height already there.
            self.record_block(line, p.first_line, p.last_line, p.height);
            self.draw_leaf(
                painter,
                &mut meshes,
                doc,
                parse,
                &p,
                frame,
                y,
                &selection,
                true,
            );
            if let Some(changes) = changes
                && !changes.is_empty()
            {
                crate::gutter::paint_change_mark(
                    painter,
                    rect.left() + 4.0,
                    y,
                    y + p.height,
                    rect,
                    changes.summarize_range(p.first_line..=p.last_line),
                    &self.theme,
                );
            }
            if (p.first_line..=p.last_line).contains(&caret_line) {
                let upstream = self.upstream();
                let r = self.placed_caret_rect(doc, parse, &p, self.selection.head, upstream);
                caret = Some(r.translate(vec2(frame.left + p.indent, y)));
            }
            y += p.height;
            line = p.last_line + 1;
        }
        if let Some(c) = caret
            && !self.preedit.is_empty()
        {
            // Composition text sits over the line, underlined, until committed.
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
        self.text.end_frame(meshes, painter);
        if self.focused
            && let Some(c) = caret
        {
            painter.rect_filled(c, 0.0, self.theme.caret);
        }
        caret.filter(|c| rect.intersects(*c))
    }

    /// Block structure in the minimap's window: headings as thick bars,
    /// paragraphs as rows of ink, code blocks as tinted boxes.
    fn paint_minimap(
        &self,
        painter: &egui::Painter,
        ui: &Ui,
        doc: &Document,
        parse: &ParseOutput,
        rect: Rect,
        viewport: f32,
    ) {
        let heights = &self.lines.heights;
        if heights.is_empty() {
            return;
        }
        let m = self.overview(doc, parse, rect, viewport);
        m.paint_background(painter, self.theme.mini_background);
        let (top, bottom) = m.window();
        let row = f64::from(self.text.row_height());
        let start = heights.estimate_line_at(top).line;
        for leaf in parse.blocks.leaves_from(doc.line_to_byte(start)) {
            let r = &leaf.block.range;
            let first = doc.byte_to_line(r.start);
            let last = doc.byte_to_line(r.end.saturating_sub(1).max(r.start));
            let y = self.overview_offset(first);
            if y > bottom {
                break;
            }
            let h = self.overview_offset(last + 1) - y;
            let indent = (leaf
                .containers
                .iter()
                .filter(|c| !matches!(c.kind, BlockKind::List { .. }))
                .count() as f32
                * 0.07)
                .min(0.5);
            match leaf.block.kind {
                BlockKind::Heading(level) => {
                    let width = 1.0 - 0.12 * f32::from(level.saturating_sub(1));
                    m.bar(
                        painter,
                        y + h * 0.35,
                        h * 0.45,
                        (indent, width.max(indent + 0.2)),
                        self.theme.mini_heading,
                    );
                }
                BlockKind::CodeBlock { .. } | BlockKind::HtmlBlock | BlockKind::Frontmatter => {
                    m.bar(
                        painter,
                        y,
                        h,
                        (indent, 1.0),
                        self.theme.mini_code_background,
                    );
                    let rows = (h / row).round().max(1.0) as usize;
                    for i in 0..rows {
                        let w = 0.35 + 0.4 * ink(first + i);
                        m.bar(
                            painter,
                            y + (i as f64 + 0.3) * row,
                            row * 0.4,
                            (indent + 0.04, indent + w),
                            self.theme.mini_code,
                        );
                    }
                }
                BlockKind::ThematicBreak => {
                    m.bar(
                        painter,
                        y + h / 2.0,
                        8.0,
                        (indent, 1.0),
                        self.theme.mini_text,
                    );
                }
                _ => {
                    let rows = (h / row).round().max(1.0) as usize;
                    for i in 0..rows {
                        let w = if i + 1 == rows && rows > 1 {
                            0.3 + 0.4 * ink(first + i)
                        } else {
                            0.85 + 0.15 * ink(first + i)
                        };
                        m.bar(
                            painter,
                            y + (i as f64 + 0.3) * row,
                            row * 0.4,
                            (indent, (indent + w).min(1.0)),
                            self.theme.mini_text,
                        );
                    }
                }
            }
        }
        let fill = if ui.rect_contains_pointer(rect) {
            self.theme.mini_viewport_hover
        } else {
            self.theme.mini_viewport
        };
        m.paint_viewport(painter, fill, self.theme.mini_viewport_edge);
    }

    /// Draws `body`'s segments at `origin`, with selection highlights and
    /// strikethrough lines. `hidden` draws only the selection.
    fn draw_body(
        &mut self,
        painter: &egui::Painter,
        meshes: &mut GlyphMeshes,
        body: &Body,
        origin: Pos2,
        selection: &Range<usize>,
        hidden: bool,
    ) {
        let range = body.range.clone();
        let sel = selection.start.max(range.start)..selection.end.min(range.end);
        let (s_seg, s_d) = body.layout.display_pos(sel.start);
        let (e_seg, e_d) = body.layout.display_pos(sel.end);
        for (i, seg) in body.layout.segments.iter().enumerate() {
            let o = pos2(origin.x, origin.y + body.seg_tops[i]);
            if !selection.is_empty() && sel.start < sel.end && (s_seg..=e_seg).contains(&i) {
                let start = if i == s_seg { s_d } else { 0 };
                let end = if i == e_seg { e_d } else { seg.text.len() };
                let mut rects = Vec::new();
                body.geometry[i].selection_rects(
                    start..end,
                    i < e_seg || selection.end > range.end,
                    NEWLINE_WIDTH,
                    &mut rects,
                );
                for r in rects {
                    painter.rect_filled(r.translate(o.to_vec2()), 0.0, self.theme.selection);
                }
            }
            if hidden || (body.layout.style == LeafStyle::Rule && seg.text.is_empty()) {
                continue;
            }
            let skip: Vec<Range<usize>> = seg.maths.iter().map(|m| m.display.clone()).collect();
            self.text.draw_rich(
                meshes,
                RichLine {
                    text: &seg.text,
                    runs: &seg.runs,
                    wrap_width: Some(body.wrap),
                },
                o,
                self.theme.text,
                &seg.colors,
                &skip,
            );
            if let Some(ctx) = self.ctx.clone() {
                let paint = self.paint_for(body.wrap);
                for math in &seg.maths {
                    let Some((texture, size)) =
                        self.math
                            .texture(&ctx, &math.tex, math.display_style, &paint)
                    else {
                        continue;
                    };
                    let Some(rect) =
                        crate::math::formula_rect(&body.geometry[i], math.display.clone(), size)
                    else {
                        continue;
                    };
                    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                    painter.image(
                        texture.id(),
                        rect.translate(o.to_vec2()),
                        uv,
                        Color32::WHITE,
                    );
                }
            }
            for strike in &seg.strikes {
                let mut rects = Vec::new();
                body.geometry[i].selection_rects(strike.clone(), false, 0.0, &mut rects);
                for r in rects {
                    let r = r.translate(o.to_vec2());
                    painter.hline(
                        r.x_range(),
                        r.top() + r.height() * 0.55,
                        Stroke::new(1.3, self.theme.struck),
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_leaf(
        &mut self,
        painter: &egui::Painter,
        meshes: &mut GlyphMeshes,
        doc: &Document,
        parse: &ParseOutput,
        p: &Placed,
        frame: Frame,
        top: f32,
        selection: &Range<usize>,
        record_hits: bool,
    ) {
        let right = frame.left + frame.width;
        // Container decorations: quote bars and the item's bullet or number.
        let mut x = frame.left;
        for c in &p.leaf.containers {
            match c.kind {
                BlockKind::BlockQuote => {
                    let bar = Rect::from_min_max(pos2(x + 4.0, top), pos2(x + 7.0, top + p.height));
                    painter.rect_filled(bar, 1.0, self.theme.quote_bar);
                }
                BlockKind::Item if doc.byte_to_line(c.range.start) == p.first_line => {
                    let y = top + p.body.seg_tops.first().copied().unwrap_or(0.0);
                    let row = p
                        .body
                        .geometry
                        .first()
                        .and_then(|g| g.rows.first())
                        .map_or(self.text.row_height(), |r| r.height);
                    match task_marker(parse, c.range.start, p.leaf.block.range.start) {
                        Some((at, checked)) => {
                            let size = (row * 0.62).round();
                            let b = Rect::from_min_size(
                                pos2(x + 2.0, y + ((row - size) / 2.0).round()),
                                vec2(size, size),
                            );
                            if checked {
                                painter.rect_filled(b, 3.0, self.theme.checkbox_done);
                                let tick = [
                                    pos2(b.left() + size * 0.22, b.top() + size * 0.52),
                                    pos2(b.left() + size * 0.42, b.top() + size * 0.72),
                                    pos2(b.left() + size * 0.78, b.top() + size * 0.3),
                                ];
                                painter
                                    .line(tick.to_vec(), Stroke::new(2.0, self.theme.background));
                            } else {
                                painter.rect_stroke(
                                    b,
                                    3.0,
                                    Stroke::new(1.5, self.theme.list_marker),
                                    StrokeKind::Inside,
                                );
                            }
                            // The cheatsheet paints through this path and never
                            // calls `paint`, which is what clears `checkboxes`.
                            // Recording those hits would grow the list on every
                            // repaint, and the list would stay after the panel
                            // closed. A snippet is not a document to toggle.
                            if record_hits {
                                self.checkboxes.push((b.expand(3.0), at, checked));
                            }
                        }
                        None => {
                            let marker = list_marker(doc, parse, c, &p.leaf.containers);
                            self.text.draw_line(
                                meshes,
                                &marker,
                                pos2(x + 4.0, y),
                                self.theme.list_marker,
                            );
                        }
                    }
                }
                BlockKind::FootnoteDefinition => {
                    if let Some(label) = footnote_label(doc, parse, c, &p.leaf.block) {
                        let y = top + p.body.seg_tops.first().copied().unwrap_or(0.0);
                        let marker = self.fit_marker(&label, FOOTNOTE_INDENT - 6.0);
                        self.text.draw_line(
                            meshes,
                            &marker,
                            pos2(x + 2.0, y),
                            self.theme.list_marker,
                        );
                    }
                }
                _ => {}
            }
            x += container_indent(c);
        }
        match p.body.layout.style {
            LeafStyle::Code | LeafStyle::Html => {
                let bg = Rect::from_min_max(pos2(x, top + 2.0), pos2(right, top + p.height - 2.0));
                painter.rect_filled(bg, 4.0, self.theme.code_background);
                if record_hits
                    && matches!(p.leaf.block.kind, BlockKind::CodeBlock { fenced: true })
                    && bg.width() >= 72.0
                    && bg.height() >= 22.0
                {
                    let copied = self.copied_block.as_ref().is_some_and(|(r, at)| {
                        *r == p.leaf.block.range && at.elapsed() < Duration::from_millis(1500)
                    });
                    let label = if copied { "Copied" } else { "Copy" };
                    let btn_w = if copied { 50.0 } else { 40.0 };
                    let btn_h = 18.0;
                    let btn = Rect::from_min_size(
                        pos2(bg.right() - btn_w - 6.0, bg.top() + 5.0),
                        vec2(btn_w, btn_h),
                    );
                    if btn.intersects(frame.rect) {
                        let hovered = self
                            .ctx
                            .as_ref()
                            .and_then(|c| c.input(|i| i.pointer.hover_pos()))
                            .is_some_and(|pos| btn.contains(pos));
                        let stroke_color = if copied {
                            self.theme.task_done
                        } else if hovered {
                            self.theme.markup
                        } else {
                            self.theme.divider
                        };
                        let text_color = if copied {
                            self.theme.task_done
                        } else if hovered {
                            self.theme.text
                        } else {
                            self.theme.markup
                        };
                        painter.rect_filled(btn, 3.0, self.theme.background);
                        painter.rect_stroke(
                            btn,
                            3.0,
                            Stroke::new(1.0, stroke_color),
                            StrokeKind::Inside,
                        );
                        painter.text(
                            btn.center(),
                            Align2::CENTER_CENTER,
                            label,
                            FontId::proportional(11.0),
                            text_color,
                        );
                        self.copy_buttons.push((btn, p.leaf.block.range.clone()));
                    }
                }
            }
            LeafStyle::Frontmatter { revealed } => {
                let bg = Rect::from_min_max(pos2(x, top + 2.0), pos2(right, top + p.height - 2.0));
                painter.rect_filled(bg, 4.0, self.theme.code_background);
                let border = if revealed {
                    self.theme.quote_bar
                } else {
                    self.theme.divider
                };
                painter.rect_stroke(bg, 4.0, Stroke::new(1.0, border), StrokeKind::Inside);
                if !revealed {
                    let stripe = Rect::from_min_max(
                        pos2(bg.left(), bg.top()),
                        pos2(bg.left() + 3.0, bg.bottom()),
                    );
                    painter.rect_filled(stripe, 2.0, self.theme.link_markup);
                }
            }
            LeafStyle::Rule if p.body.layout.segments.iter().all(|s| s.text.is_empty()) => {
                let y = top + p.height / 2.0;
                painter.line_segment(
                    [pos2(x, y), pos2(right, y)],
                    Stroke::new(1.5, self.theme.rule),
                );
            }
            _ => {}
        }
        let text_left = frame.left + p.indent;
        if let Some(grid) = &p.table {
            let origin = pos2(text_left, top + TABLE_PAD);
            let r = Rect::from_min_size(origin, vec2(grid.width(), grid.height()));
            let view_top = frame.rect.top() - origin.y;
            let view_bottom = frame.rect.bottom() - origin.y;
            let row_count = grid.row_y.len();
            let mut first_row = grid
                .row_y
                .partition_point(|&y| y < view_top)
                .saturating_sub(1);
            if first_row < row_count && grid.row_y[first_row] + grid.row_h[first_row] <= view_top {
                first_row += 1;
            }
            let end_row = grid.row_y.partition_point(|&y| y < view_bottom);
            let first_row = first_row.min(end_row);

            if grid.has_head && first_row == 0 && end_row > 0 && !grid.row_h.is_empty() {
                let head = Rect::from_min_size(origin, vec2(grid.width(), grid.row_h[0]));
                painter.rect_filled(head, 0.0, self.theme.code_background);
            }
            let line = Stroke::new(1.0, self.theme.quote_bar);
            let hline_start = first_row.max(1).min(end_row);
            for &y in &grid.row_y[hline_start..end_row] {
                painter.hline(r.x_range(), origin.y + y, line);
            }
            for x in grid.col_x.iter().skip(1) {
                painter.vline(origin.x + x, r.y_range(), line);
            }
            painter.rect_stroke(r, 3.0, line, StrokeKind::Inside);
            for row_range in &grid.row_cells[first_row..end_row] {
                for cell in &grid.cells[row_range.clone()] {
                    let body = self.cell_body(doc, parse, cell);
                    self.draw_body(
                        painter,
                        meshes,
                        body,
                        origin + cell.origin,
                        selection,
                        false,
                    );
                }
            }
        } else {
            let hidden = p.text_hidden;
            self.draw_body(
                painter,
                meshes,
                &p.body,
                pos2(text_left, top),
                selection,
                hidden,
            );
        }
        for image in &p.images {
            let r = Rect::from_min_size(pos2(text_left, top + image.top), image.size);
            let label = match &image.slot {
                ImageSlot::Ready { texture, .. } => {
                    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                    painter.image(texture.id(), r, uv, Color32::WHITE);
                    continue;
                }
                ImageSlot::Loading => "Loading image…".to_owned(),
                ImageSlot::Failed(e) => format!("Can't show {}: {e}", image.dest),
                ImageSlot::Remote => format!("Remote image not loaded: {}", image.dest),
            };
            painter.rect_filled(r, 4.0, self.theme.code_background);
            painter.rect_stroke(
                r,
                4.0,
                Stroke::new(1.0, self.theme.quote_bar),
                StrokeKind::Inside,
            );
            let label_pos = pos2(r.left() + 10.0, r.center().y - self.text.row_height() / 2.0);
            self.text
                .draw_line(meshes, &label, label_pos, self.theme.markup);
        }
    }

    /// Paints `doc` the way the live pane would, with syntax hidden and no
    /// caret or scrollbar. The syntax cheatsheet uses this so a row matches
    /// the note beside it. The returned response does not take keyboard focus.
    pub(crate) fn show_snippet(
        &mut self,
        ui: &mut Ui,
        doc: &Document,
        parse: &ParseOutput,
    ) -> Response {
        let new_theme = theme::current(ui.ctx());
        if !std::sync::Arc::ptr_eq(&self.theme, &new_theme) {
            if *self.theme != *new_theme {
                self.clear_table_caches();
            }
            self.theme = new_theme;
        }
        // Snippets reuse one LiveView across distinct docs at epoch 0 without ParseState::revision.
        self.table_cache.clear();
        self.focused = false;
        self.preedit.clear();
        self.ctx = Some(ui.ctx().clone());
        let shows_image = parse
            .map
            .iter()
            .any(|span| span.style.contains(Style::IMAGE));
        if shows_image && self.images.is_none() {
            self.images = Some(ImageCache::new(ui.ctx()));
        }
        let width = ui.available_width().max(40.0);
        let rewrapped = self.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: self.font_size,
                line_height: self.line_height,
                wrap_width: Some(width),
            },
            ui.ctx().pixels_per_point(),
        );
        if rewrapped {
            self.lines.invalidate();
            self.checkboxes.clear();
            self.copy_buttons.clear();
            self.clear_table_caches();
        }
        if parse.map.len() != doc.len() {
            let (rect, response) =
                ui.allocate_exact_size(vec2(width, self.line_height), Sense::hover());
            let painter = ui.painter_at(rect);
            self.fill_snippet(&painter, rect);
            self.text.end_frame(GlyphMeshes::default(), &painter);
            return response;
        }
        self.math.begin_frame();
        let pieces = self.layout_snippet(doc, parse, width);
        let height = pieces
            .iter()
            .map(SnippetPiece::bottom)
            .fold(self.text.row_height(), f32::max)
            + 2.0;
        let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        let painter = ui.painter_at(rect);
        // The modal fills with `code_background` (see `Theme::visuals`). The
        // live pane fills `background` first, which is what separates a code
        // block and a table header from the surface they sit on.
        self.fill_snippet(&painter, rect);
        let mut meshes = GlyphMeshes::default();
        let selection = 0..0;
        let frame = Frame {
            rect,
            left: rect.left(),
            width: rect.width(),
        };
        for piece in &pieces {
            match piece {
                SnippetPiece::Raw {
                    top, text, blank, ..
                } => {
                    if *blank {
                        continue;
                    }
                    self.text.draw_line(
                        &mut meshes,
                        text,
                        pos2(rect.left(), rect.top() + *top),
                        self.theme.markup,
                    );
                }
                SnippetPiece::Leaf { top, placed } => {
                    self.draw_leaf(
                        &painter,
                        &mut meshes,
                        doc,
                        parse,
                        placed,
                        frame,
                        rect.top() + *top,
                        &selection,
                        false,
                    );
                }
            }
        }
        self.text.end_frame(meshes, &painter);
        response
    }

    /// The live pane's background, so a snippet matches the note beside it.
    fn fill_snippet(&self, painter: &egui::Painter, rect: Rect) {
        painter.rect_filled(rect, 0.0, self.theme.background);
    }

    /// The live pane's block walk, without scrolling: raw lines (link
    /// definitions) and leaves, stacked from the top of the sample.
    fn layout_snippet(
        &mut self,
        doc: &Document,
        parse: &ParseOutput,
        width: f32,
    ) -> Vec<SnippetPiece> {
        let mut pieces = Vec::new();
        let mut line = 0;
        let mut y = 0.0;
        let mut leaves = parse.blocks.leaves_from(0).peekable();
        while line < doc.line_count() {
            let next_first = leaves
                .peek()
                .map(|leaf| doc.byte_to_line(leaf.block.range.start));
            if next_first.is_none_or(|first| first > line) {
                let text = Self::raw_line_text(doc, line);
                let blank = text
                    .trim_start_matches(|c: char| c.is_whitespace() || c == '>')
                    .is_empty();
                let height = self.raw_line_height(&text);
                pieces.push(SnippetPiece::Raw {
                    top: y,
                    height,
                    text: text.into_owned(),
                    blank,
                });
                y += height;
                line += 1;
                continue;
            }
            let leaf = leaves.next().expect("peeked");
            let placed = self.place(doc, parse, leaf, width);
            let height = placed.height;
            let last = placed.last_line;
            pieces.push(SnippetPiece::Leaf {
                top: y,
                placed: Box::new(placed),
            });
            y += height;
            line = last + 1;
        }
        pieces
    }
}

/// One piece of a cheatsheet preview, measured from the top of the sample.
enum SnippetPiece {
    Raw {
        top: f32,
        height: f32,
        text: String,
        blank: bool,
    },
    Leaf {
        top: f32,
        placed: Box<Placed>,
    },
}

impl SnippetPiece {
    fn bottom(&self) -> f32 {
        match self {
            Self::Raw { top, height, .. } => top + height,
            Self::Leaf { top, placed } => top + placed.height,
        }
    }
}

fn body_height(body: &Body) -> f32 {
    body.seg_tops.last().copied().unwrap_or(0.0) + body.geometry.last().map_or(0.0, |g| g.height())
}

fn is_plain_table_cell(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.bytes().any(|b| {
            matches!(
                b,
                b'*' | b'_'
                    | b'`'
                    | b'~'
                    | b'\\'
                    | b'['
                    | b']'
                    | b'$'
                    | b'<'
                    | b'&'
                    | b'!'
                    | b'@'
                    | b'\n'
                    | b'\r'
                    | b'\t'
            )
        })
        && !raw.contains("http://")
        && !raw.contains("https://")
        && !raw.contains("www.")
}

fn geometry_width(geom: &LineGeometry) -> f32 {
    geom.rows
        .iter()
        .filter_map(|r| r.clusters.last().map(|c| c.x + c.w))
        .fold(0.0, f32::max)
}

fn trim_cell_ascii(s: &str) -> &str {
    s.trim_matches([' ', '\t'])
}

fn is_cjk_breakable(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3000..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

fn geometry_max_word_width(text: &str, geom: &LineGeometry) -> f32 {
    let mut max_w = 0.0f32;
    for row in &geom.rows {
        let mut word_start: Option<f32> = None;
        let mut word_end = 0.0f32;
        for c in &row.clusters {
            let slice = text.get(c.start..c.end).unwrap_or("");
            let is_ws = !slice.is_empty() && slice.chars().all(char::is_whitespace);
            if is_ws {
                if let Some(start_x) = word_start.take() {
                    max_w = max_w.max(word_end - start_x);
                }
            } else if slice.chars().any(is_cjk_breakable) {
                if let Some(start_x) = word_start.take() {
                    max_w = max_w.max(word_end - start_x);
                }
                max_w = max_w.max(c.w);
            } else {
                match word_start {
                    Some(start_x) => {
                        word_start = Some(start_x.min(c.x));
                        word_end = word_end.max(c.x + c.w);
                    }
                    None => {
                        word_start = Some(c.x);
                        word_end = c.x + c.w;
                    }
                }
            }
        }
        if let Some(start_x) = word_start {
            max_w = max_w.max(word_end - start_x);
        }
    }
    max_w
}

fn max_word_width(body: &Body) -> f32 {
    body.layout
        .segments
        .iter()
        .zip(&body.geometry)
        .map(|(seg, geom)| geometry_max_word_width(seg.text.as_str(), geom))
        .fold(0.0, f32::max)
}

/// The caret's place in a table (see `LiveView::table_at_caret`).
struct TableAt {
    rows: Vec<(inkmark_parse::Block, Vec<inkmark_parse::Block>)>,
    row: usize,
    col: usize,
}

/// Where typing in `cell` should start: its first non-space byte, or just
/// inside the padding of an empty cell.
fn cell_text_start(doc: &Document, cell: &inkmark_parse::Block) -> usize {
    let text = doc.slice(cell.range.clone());
    let lead = text.len() - text.trim_start().len();
    if lead == text.len() {
        cell.range.start + text.len().min(1)
    } else {
        cell.range.start + lead
    }
}

/// Column alignments from a table's delimiter row (`:--`, `:-:`, `--:`),
/// the line after the header.
fn table_alignments(
    doc: &Document,
    rows: &[(inkmark_parse::Block, Vec<inkmark_parse::Block>)],
    columns: usize,
) -> Vec<Align> {
    let mut aligns = vec![Align::Left; columns];
    let Some((head, _)) = rows.first() else {
        return aligns;
    };
    let line = doc.byte_to_line(head.range.end.saturating_sub(1).max(head.range.start)) + 1;
    if line >= doc.line_count() {
        return aligns;
    }
    let text = doc.slice(doc.line_range(line)).into_owned();
    let trimmed = text.trim().trim_start_matches('|').trim_end_matches('|');
    for (i, part) in trimmed.split('|').take(columns).enumerate() {
        let part = part.trim();
        aligns[i] = match (part.starts_with(':'), part.ends_with(':')) {
            (true, true) => Align::Center,
            (false, true) => Align::Right,
            _ => Align::Left,
        };
    }
    aligns
}

/// The GFM task marker of the item starting at `item_start`, if any:
/// (offset of `[`, checked). It sits between the bullet and the text.
fn task_marker(parse: &ParseOutput, item_start: usize, text_start: usize) -> Option<(usize, bool)> {
    parse
        .map
        .spans_in(item_start..text_start.max(item_start + 1))
        .into_iter()
        .find_map(|s| match s.kind {
            SpanKind::Syntax(Syntax::TaskMarker(checked)) => Some((s.range.start, checked)),
            _ => None,
        })
}

/// A stable pseudo-random 0..1 per row, so paragraph ink looks ragged like
/// text without changing from frame to frame.
fn ink(seed: usize) -> f32 {
    let mut x = seed as u64 ^ 0x9e37_79b9_7f4a_7c15;
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    (x % 1000) as f32 / 1000.0
}

fn container_indent(c: &inkmark_parse::Block) -> f32 {
    match c.kind {
        BlockKind::BlockQuote => QUOTE_INDENT,
        BlockKind::Item => ITEM_INDENT,
        BlockKind::FootnoteDefinition => FOOTNOTE_INDENT,
        _ => 0.0,
    }
}

fn reveal_at(doc: &Document, caret: usize) -> Reveal {
    Reveal {
        line: doc.line_range(doc.byte_to_line(caret)),
        caret,
        selection: caret..caret,
    }
}

/// The leaf block shown on source `line`, if any.
fn leaf_at_line(doc: &Document, parse: &ParseOutput, line: usize) -> Option<Leaf> {
    let leaf = parse.blocks.leaves_from(doc.line_to_byte(line)).next()?;
    (doc.byte_to_line(leaf.block.range.start) <= line).then_some(leaf)
}

/// What a step over a long-line notice is for (see `LiveView::step`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Move,
    Select,
    Delete,
}

/// Result of checking whether a candidate caret offset is visible during
/// `LiveView::step`.
enum StepVisibility {
    Visible,
    Jump(usize),
    Hidden,
}

/// The source a long-line notice stands for (see
/// `long_line::notice_source`), when `at` is in it or on an edge: the
/// block's, or in a table the cell's.
fn notice_at(doc: &Document, parse: &ParseOutput, at: usize) -> Option<Range<usize>> {
    let leaf = leaf_at_line(doc, parse, doc.byte_to_line(at))?;
    let block = if matches!(leaf.block.kind, BlockKind::Table { .. }) {
        parse
            .blocks
            .table_rows(&leaf.block)
            .into_iter()
            .flat_map(|(_, cells)| cells)
            .find(|c| c.range.start <= at && at <= c.range.end)?
    } else {
        leaf.block
    };
    if !crate::long_line::shows_notice(doc, &block) {
        return None;
    }
    let source = crate::long_line::notice_source(doc, block.range);
    (source.start <= at && at <= source.end).then_some(source)
}

/// First and last source line of the leaf on `line`.
fn leaf_lines(doc: &Document, parse: &ParseOutput, line: usize) -> Option<(usize, usize)> {
    let leaf = leaf_at_line(doc, parse, line)?;
    let r = leaf.block.range;
    Some((
        doc.byte_to_line(r.start),
        doc.byte_to_line(r.end.saturating_sub(1).max(r.start)),
    ))
}

/// A footnote definition's label, as written, when `leaf` is its first leaf
/// (the margin marker goes beside that one only). Read from the `[^label]:`
/// that opens the definition; the first block may itself be a list or a
/// quote, and a label may contain escaped brackets (`[^a\]b]`).
fn footnote_label(
    doc: &Document,
    parse: &ParseOutput,
    def: &inkmark_parse::Block,
    leaf: &inkmark_parse::Block,
) -> Option<String> {
    let first = parse.blocks.leaves_from(def.range.start).next()?;
    if first.block.range.start != leaf.range.start {
        return None;
    }
    let line_end = doc
        .line_range(doc.byte_to_line(def.range.start))
        .end
        .min(def.range.end);
    let head = doc.slice(def.range.start..line_end);
    inkmark_parse::definition_label(&head).map(str::to_owned)
}

/// "•" (by nesting depth) for bullet items. Ordered items count up from
/// the list's start number, as CommonMark renders them ("1. 1. 1." shows
/// 1, 2, 3), keeping the source's "." or ")".
fn list_marker(
    doc: &Document,
    parse: &ParseOutput,
    item: &inkmark_parse::Block,
    containers: &[inkmark_parse::Block],
) -> String {
    let list = containers
        .iter()
        .rev()
        .find(|c| matches!(c.kind, BlockKind::List { .. }) && c.range.start <= item.range.start);
    if let Some(
        list @ inkmark_parse::Block {
            kind:
                BlockKind::List {
                    ordered: true,
                    start,
                },
            ..
        },
    ) = list
    {
        let line_end = doc.line_range(doc.byte_to_line(item.range.start)).end;
        let source = doc.slice(item.range.start..line_end);
        let delimiter = source
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .chars()
            .next()
            .filter(|c| *c == ')')
            .unwrap_or('.');
        let n = start + parse.blocks.item_index(list, item.range.start) as u64;
        return format!("{n}{delimiter}");
    }
    let depth = containers
        .iter()
        .filter(|c| matches!(c.kind, BlockKind::List { .. }))
        .count();
    ["•", "◦", "▪"][depth.saturating_sub(1) % 3].to_owned()
}

/// Maximum prefix grapheme clusters and bytes considered for a footnote gutter
/// marker so 999-byte footnote labels (including long combining-mark sequences)
/// cannot thrash the line cache (`CRO-204`).
const MAX_MARKER_GRAPHEMES: usize = 64;
const MAX_MARKER_BYTES: usize = 256;

fn fit_marker_with(label: &str, mut fits: impl FnMut(&str) -> bool) -> String {
    use unicode_segmentation::UnicodeSegmentation;

    let grapheme_ends: Vec<usize> = label
        .grapheme_indices(true)
        .map(|(i, g)| i + g.len())
        .take(MAX_MARKER_GRAPHEMES)
        .take_while(|&end| end <= MAX_MARKER_BYTES)
        .collect();
    let truncated = grapheme_ends.last().copied().unwrap_or(0) < label.len();
    if !truncated {
        let full = format!("[{label}]");
        if fits(&full) {
            return full;
        }
    }
    let mut hi = if truncated {
        grapheme_ends.len()
    } else {
        grapheme_ends.len().saturating_sub(1)
    };
    let mut lo = 1usize;
    let mut best = 0usize;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let short = format!("[{}…]", &label[..grapheme_ends[mid - 1]]);
        if fits(&short) {
            best = mid;
            lo = mid + 1;
        } else {
            hi = mid - 1;
        }
    }
    if best == 0 {
        "[…]".into()
    } else {
        format!("[{}…]", &label[..grapheme_ends[best - 1]])
    }
}

/// Extracts the code content inside a fenced code block (excluding fence lines
/// and any outer blockquote/list prefixes), stripping a single trailing newline.
fn fenced_code_body(doc: &Document, parse: &ParseOutput, range: Range<usize>) -> String {
    let mut out = String::new();
    for span in parse.map.spans_in(range.clone()) {
        if matches!(span.kind, SpanKind::Text | SpanKind::Replaced(_)) {
            let r = span.range.start.max(range.start)..span.range.end.min(range.end);
            if !r.is_empty() {
                out.push_str(&doc.slice(r));
            }
        }
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use inkmark_parse::{MarkdownParser, PulldownParser};

    use super::*;

    fn markers(src: &str) -> Vec<String> {
        let doc = Document::from_text(src);
        let parse = PulldownParser.parse(src);
        parse
            .blocks
            .leaves_from(0)
            .map(|leaf| {
                let item = leaf.containers.last().expect("in an item").clone();
                list_marker(&doc, &parse, &item, &leaf.containers)
            })
            .collect()
    }

    /// The margin label drawn beside each leaf of `src`, if any.
    fn footnote_labels(src: &str) -> Vec<Option<String>> {
        use inkmark_parse::GfmParser;

        let doc = Document::from_text(src);
        let parse = GfmParser.parse(src);
        parse
            .blocks
            .leaves_from(0)
            .map(|leaf| {
                let def = leaf
                    .containers
                    .iter()
                    .find(|c| c.kind == BlockKind::FootnoteDefinition)?;
                footnote_label(&doc, &parse, def, &leaf.block)
            })
            .collect()
    }

    #[test]
    fn a_footnote_label_is_read_from_the_definitions_start() {
        // Review of #23: a first block that is a list or quote, or a label
        // with an escaped bracket, used to lose its margin label.
        let one = || Some("1".to_owned());
        assert_eq!(footnote_labels("[^1]: Note\n"), vec![one()]);
        assert_eq!(footnote_labels("[^1]: - item\n"), vec![one()]);
        assert_eq!(footnote_labels("[^1]: 1. item\n"), vec![one()]);
        assert_eq!(footnote_labels("[^1]: > quote\n"), vec![one()]);
        assert_eq!(
            footnote_labels("[^foo\\]bar]: note\n"),
            vec![Some("foo\\]bar".to_owned())]
        );
        // Beside the first leaf only.
        assert_eq!(
            footnote_labels("[^1]: First\n\n    Second\n"),
            vec![one(), None]
        );
        assert_eq!(footnote_labels("[^1]: - a\n    - b\n"), vec![one(), None]);
    }

    #[test]
    fn ordered_items_count_up_from_the_start_number() {
        assert_eq!(markers("7. a\n7. b\n7. c\n"), vec!["7.", "8.", "9."]);
        assert_eq!(markers("1) a\n1) b\n"), vec!["1)", "2)"]);
        assert_eq!(markers("- a\n  - b\n"), vec!["•", "◦"]);
    }

    #[test]
    fn a_table_wider_than_the_pane_shares_the_width_out() {
        use inkmark_parse::GfmParser;

        let ctx = egui::Context::default();
        let mut view = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("t"));
        let width = 360.0;
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(width),
            },
            1.0,
        );
        let long = "a long cell with many words in it ".repeat(4);
        let src = format!("| one | {long} | three |\n|---|---|---|\n| x | y | z |\n");
        let doc = Document::from_text(&src);
        let parse = GfmParser.parse(&src);
        let leaf = parse.blocks.leaves_from(0).next().unwrap();
        let placed = view.place(&doc, &parse, leaf, width);
        let grid = placed.table.expect("a table");
        assert!(
            grid.width() <= width + 1.0,
            "fits: {} in {width}",
            grid.width()
        );
        // The long column wraps instead of squeezing the short ones to
        // nothing: each keeps room for its longest word.
        assert!(
            grid.col_w[1] > grid.col_w[0] && grid.col_w[1] > grid.col_w[2],
            "{:?}",
            grid.col_w
        );
        assert!(grid.col_w.iter().all(|w| *w > 20.0), "{:?}", grid.col_w);
        assert!(grid.row_h[0] > grid.row_h[1], "the long row wraps taller");
    }

    #[test]
    fn a_formula_is_drawn_and_the_source_stays() {
        use inkmark_parse::GfmParser;

        let ctx = egui::Context::default();
        let mut view = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("math"));
        let width = 600.0;
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(width),
            },
            1.0,
        );
        let src = "Energy $E=mc^2$ today.\n\n$$\\frac{1}{2}$$\n\n$\\frac{$\n";
        let doc = Document::from_text(src);
        let parse = GfmParser.parse(src);
        let inline = view.place(
            &doc,
            &parse,
            parse.blocks.leaves_from(0).next().unwrap(),
            width,
        );
        let text = inline.body.layout.segments[0].text.as_str();
        assert!(!text.contains("E=mc"), "{text}");
        assert!(text.contains('M'), "{text}");
        assert!(
            text.starts_with("Energy ") && text.ends_with(" today."),
            "{text}"
        );
        assert_eq!(inline.body.layout.segments[0].maths[0].tex, "E=mc^2");
        assert_eq!(doc.slice(0..doc.len()).as_ref(), src);
        // The code pane can hold the caret inside the formula. The live pane
        // then shows those bytes, focused or not, so the caret stays on them.
        view.selection = Selection::caret(src.find("mc").unwrap());
        let shown = view.place(
            &doc,
            &parse,
            parse.blocks.leaves_from(0).next().unwrap(),
            width,
        );
        let shown_text: String = shown
            .body
            .layout
            .segments
            .iter()
            .map(|s| s.text.as_str())
            .collect();
        assert!(shown_text.contains("$E=mc^2$"), "{shown_text}");
        view.selection = Selection::caret(0);

        let display = view.place(
            &doc,
            &parse,
            parse
                .blocks
                .leaves_from(src.find("frac").unwrap())
                .next()
                .unwrap(),
            width,
        );
        assert!(
            display
                .body
                .layout
                .segments
                .iter()
                .any(|s| { s.maths.iter().any(|m| m.display_style) && !s.text.contains("frac") })
        );
        let row = view.text.row_height();
        assert_eq!(display.body.layout.segments.len(), 1);
        assert_eq!(display.body.geometry.len(), 1);
        assert_eq!(display.body.geometry[0].rows.len(), 1);
        let drawn = display.body.geometry[0].height();
        assert!(drawn > row, "display row {drawn} vs text {row}");
        let end = display.body.layout.segments[0].maths[0].source.end;
        assert_eq!(display.body.layout.display_pos(end).0, 0);

        let bad = view.place(
            &doc,
            &parse,
            parse
                .blocks
                .leaves_from(src.rfind('$').unwrap())
                .next()
                .unwrap(),
            width,
        );
        let bad_text: String = bad
            .body
            .layout
            .segments
            .iter()
            .map(|s| s.text.as_str())
            .collect();
        assert!(bad_text.contains("frac"), "{bad_text}");
        assert!(bad.body.layout.segments.iter().all(|s| s.maths.is_empty()));

        let table_src = "| $E=mc^2$ | a |\n|---|---|\n| b | c |\n";
        let doc = Document::from_text(table_src);
        let parse = GfmParser.parse(table_src);
        let placed = view.place(
            &doc,
            &parse,
            parse.blocks.leaves_from(0).next().unwrap(),
            width,
        );
        let grid = placed.table.expect("table");
        assert!(grid.col_w[0] > grid.col_w[1], "{:?}", grid.col_w);
        let cell = &view.cell_body(&doc, &parse, &grid.cells[0]).layout.segments[0].text;
        assert!(cell.contains('M') && !cell.contains("mc"), "{cell}");
    }

    #[test]
    fn a_wide_formula_stays_on_one_line() {
        use inkmark_parse::GfmParser;

        let ctx = egui::Context::default();
        let mut view = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("wide"));
        let width = 220.0;
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(width),
            },
            1.0,
        );
        let src = format!("${}$\n", "x+".repeat(39) + "x");
        view.selection = Selection::caret(src.len());
        let doc = Document::from_text(&src);
        let parse = GfmParser.parse(&src);
        let placed = view.place(
            &doc,
            &parse,
            parse.blocks.leaves_from(0).next().unwrap(),
            width,
        );
        assert!(placed.body.geometry.iter().all(|g| g.rows.len() == 1));
        assert!(
            placed.body.width() <= width + 1.0,
            "{}",
            placed.body.width()
        );
        assert_eq!(doc.slice(0..doc.len()).as_ref(), src);
    }

    /// Task rows go through `draw_leaf`, which records checkbox hits for the
    /// live pane. A snippet is painted by a view that never calls `paint`,
    /// so those hits must not accumulate across repaints.
    #[test]
    fn a_snippet_does_not_collect_checkbox_hits() {
        use inkmark_parse::GfmParser;

        let ctx = egui::Context::default();
        let mut view = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("hits"));
        let src = "- [ ] open\n- [x] done\n";
        let doc = Document::from_text(src);
        let parse = GfmParser.parse(src);
        let mut time = 0.0;
        let mut saw_mark = false;
        for _ in 0..4 {
            time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_max(Pos2::ZERO, pos2(800.0, 600.0))),
                time: Some(time),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                view.show_snippet(ui, &doc, &parse);
            });
            out.textures_delta.clear();
            saw_mark |= out.shapes.iter().any(|clipped| match &clipped.shape {
                egui::Shape::Mesh(mesh) => !mesh.vertices.is_empty(),
                egui::Shape::Vec(shapes) => shapes.iter().any(
                    |shape| matches!(shape, egui::Shape::Mesh(mesh) if !mesh.vertices.is_empty()),
                ),
                _ => false,
            });
            assert_eq!(view.checkboxes.len(), 0);
        }
        assert!(saw_mark, "the task sample did not paint");
    }

    #[test]
    fn fit_marker_caps_and_binary_searches_long_labels() {
        // CRO-204: 999-char footnote labels must never linearly shape every
        // prefix or blow up the line cache.
        let long_ascii = "a".repeat(999);
        let mut probes = 0usize;
        let out = fit_marker_with(&long_ascii, |s| {
            probes += 1;
            s.chars().count() <= 6
        });
        assert_eq!(out, "[aaa…]");
        assert!(
            probes <= 7,
            "expected O(log 64) probes on 999-char label, got {probes}"
        );

        // Short label that fits returns `[label]` in a single probe.
        let mut short_probes = 0usize;
        assert_eq!(
            fit_marker_with("fn1", |s| {
                short_probes += 1;
                s.chars().count() <= 6
            }),
            "[fn1]"
        );
        assert_eq!(short_probes, 1);

        // Truncation respects grapheme cluster boundaries (never splits
        // combining marks or ZWJ sequences), and a giant combining-mark
        // cluster is rejected without invoking shaping.
        use unicode_segmentation::UnicodeSegmentation;
        assert_eq!(
            fit_marker_with("e\u{0301}abc", |s| s.graphemes(true).count() <= 4),
            "[e\u{0301}…]"
        );
        assert_eq!(
            fit_marker_with("👨\u{200d}👩\u{200d}👧\u{200d}👦ab", |s| {
                s.graphemes(true).count() <= 4
            }),
            "[👨\u{200d}👩\u{200d}👧\u{200d}👦…]"
        );
        let giant_cluster = format!("a{}", "\u{0301}".repeat(500));
        let mut cluster_probes = 0usize;
        assert_eq!(
            fit_marker_with(&giant_cluster, |_| {
                cluster_probes += 1;
                true
            }),
            "[…]"
        );
        assert_eq!(cluster_probes, 0);

        // Verify with real TextRenderer shaping on ASCII and multibyte UTF-8.
        let ctx = egui::Context::default();
        let mut view = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("fn"));
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(400.0),
            },
            1.0,
        );
        let width = FOOTNOTE_INDENT - 6.0;
        assert_eq!(view.fit_marker("1", width), "[1]");
        for label in [long_ascii, "界".repeat(999)] {
            let marker = view.fit_marker(&label, width);
            assert!(
                marker.starts_with('[') && marker.ends_with("…]"),
                "{marker}"
            );
            if marker != "[…]" {
                let drawn = view.text.geometry(&marker).caret_x(0, marker.len());
                assert!(drawn <= width, "marker {marker} width {drawn} > {width}");
                // One more character must exceed width, confirming exact fit.
                let prefix_chars = marker.chars().count() - 3; // strip `[`, `…`, `]`
                let next_prefix: String = label.chars().take(prefix_chars + 1).collect();
                let next = format!("[{next_prefix}…]");
                let next_w = view.text.geometry(&next).caret_x(0, next.len());
                assert!(
                    next_w > width,
                    "expected {next} ({next_w}) to exceed {width} (chose {marker})"
                );
            }
        }
    }

    #[test]
    fn wrapped_click_below_inline_formula_does_not_hijack_caret() {
        // CRO-219: clicking a wrapped row below an inline formula at the same
        // x-coordinate must place the caret on the clicked row, not jump into
        // the formula on the row above.
        use inkmark_parse::GfmParser;

        let ctx = egui::Context::default();
        let mut view = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("hit"));
        let width = 180.0;
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(width),
            },
            1.0,
        );
        let src = "See $E=mc^2$ and then plenty of wrapped prose on the second line here.\n";
        view.selection = Selection::caret(src.len());
        let doc = Document::from_text(src);
        let parse = GfmParser.parse(src);
        let placed = view.place(
            &doc,
            &parse,
            parse.blocks.leaves_from(0).next().unwrap(),
            width,
        );
        let seg = &placed.body.layout.segments[0];
        let geo = &placed.body.geometry[0];
        assert!(geo.rows.len() >= 2, "expected wrapped paragraph");
        let math = &seg.maths[0];
        let formula_box =
            crate::math::formula_rect(geo, math.display.clone(), vec2(10.0, 10.0)).expect("rect");
        let row1 = &geo.rows[1];
        let click_row1 = vec2(formula_box.center().x, row1.top + row1.height * 0.5);
        let (offset, _) = placed.body.hit(click_row1);
        assert!(
            offset > math.source.end,
            "click on wrapped row 1 landed inside/before row 0 formula: offset={offset}, formula={:?}",
            math.source
        );
    }

    #[test]
    fn stale_checkboxes_do_not_corrupt_bytes_or_fire_through_overlay() {
        use egui::{PointerButton, RawInput};
        use inkmark_parse::GfmParser;
        use std::sync::Arc;

        let ctx = egui::Context::default();
        let mut view = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("cb"));
        let mut doc = Document::from_text("- [ ] task\n");
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        while !state.is_settled() {
            state.update(&doc);
            std::thread::yield_now();
        }
        let run_frame = |ctx: &egui::Context,
                         view: &mut LiveView,
                         doc: &mut Document,
                         state: &mut ParseState,
                         events: Vec<Event>,
                         width: f32,
                         show_modal: bool| {
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 300.0))),
                    events,
                    ..RawInput::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        view.show(ui, doc, Some(state), None);
                    });
                    if show_modal {
                        egui::Modal::new(Id::unique("blocking-overlay")).show(ui.ctx(), |ui| {
                            ui.label("overlay");
                        });
                    }
                },
            );
            out.textures_delta.clear();
        };

        let click = |ctx: &egui::Context,
                     view: &mut LiveView,
                     doc: &mut Document,
                     state: &mut ParseState,
                     pos: Pos2,
                     width: f32,
                     show_modal: bool| {
            run_frame(
                ctx,
                view,
                doc,
                state,
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: Modifiers::NONE,
                    },
                ],
                width,
                show_modal,
            );
            run_frame(
                ctx,
                view,
                doc,
                state,
                vec![Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                }],
                width,
                show_modal,
            );
        };

        // Paint once to populate `checkboxes`.
        run_frame(&ctx, &mut view, &mut doc, &mut state, vec![], 500.0, false);
        assert_eq!(view.checkboxes.len(), 1);

        // `reset()` clears stale checkbox hitboxes.
        view.reset();
        assert!(view.checkboxes.is_empty());

        // 1. Pins `sync()` clearing `checkboxes` independently of the `[ ]`
        // marker guard: bytes 2..5 in `"xx[ ] plain text\n"` are still `[ ]`,
        // so only clearing `checkboxes` on `Synced::Changed` stops the toggle.
        run_frame(&ctx, &mut view, &mut doc, &mut state, vec![], 500.0, false);
        assert_eq!(view.checkboxes.len(), 1);
        let box_pos = view.checkboxes[0].0.center();
        let len = doc.len();
        doc.apply(
            vec![Edit::replace(0..len, "xx[ ] plain text\n")],
            Selection::caret(0),
            Selection::caret(0),
            EditKind::Other,
        )
        .unwrap();
        click(&ctx, &mut view, &mut doc, &mut state, box_pos, 500.0, false);
        assert_eq!(
            doc.slice(0..doc.len()).as_ref(),
            "xx[ ] plain text\n",
            "stale checkbox click after external edit must not overwrite matching `[ ]` bytes"
        );

        // 2. Pins `rewrapped` clearing `checkboxes` independently of `sync()`
        // and the `[ ]` guard: document is unchanged, only viewport width
        // shrinks so the checkbox moves away from its previous rect.
        let mut wrap_doc = Document::from_text(&format!("{}\n\n- [ ] below\n", "word ".repeat(30)));
        let mut wrap_state = ParseState::new(Arc::new(GfmParser), &wrap_doc, || {});
        while !wrap_state.is_settled() {
            wrap_state.update(&wrap_doc);
            std::thread::yield_now();
        }
        view.reset();
        run_frame(
            &ctx,
            &mut view,
            &mut wrap_doc,
            &mut wrap_state,
            vec![],
            600.0,
            false,
        );
        assert_eq!(view.checkboxes.len(), 1);
        let old_pos = view.checkboxes[0].0.center();
        let before_wrap = wrap_doc.slice(0..wrap_doc.len()).into_owned();
        click(
            &ctx,
            &mut view,
            &mut wrap_doc,
            &mut wrap_state,
            old_pos,
            200.0,
            false,
        );
        assert_eq!(
            wrap_doc.slice(0..wrap_doc.len()).as_ref(),
            before_wrap,
            "click at pre-rewrap checkbox position must not toggle moved checkbox"
        );

        // 3. Pins the live-bytes / UTF-8 boundary check independently of
        // clears: `doc` is unchanged (`Synced::Unchanged`), while cached
        // `checkboxes` carries a stale `checked` bool or mid-UTF-8 offset.
        let mut doc = Document::from_text("- [x] task\n");
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        while !state.is_settled() {
            state.update(&doc);
            std::thread::yield_now();
        }
        view.reset();
        run_frame(&ctx, &mut view, &mut doc, &mut state, vec![], 500.0, false);
        assert_eq!(view.checkboxes.len(), 1);
        let cb_pos = view.checkboxes[0].0.center();
        view.checkboxes[0].2 = false; // Stale `checked` flag; live bytes are `[x]`.
        click(&ctx, &mut view, &mut doc, &mut state, cb_pos, 500.0, false);
        assert_eq!(
            doc.slice(0..doc.len()).as_ref(),
            "- [ ] task\n",
            "toggle must derive replacement from current `[x]` bytes, not stale bool"
        );

        let mut utf8_doc = Document::from_text("日本語\n");
        let mut utf8_state = ParseState::new(Arc::new(GfmParser), &utf8_doc, || {});
        while !utf8_state.is_settled() {
            utf8_state.update(&utf8_doc);
            std::thread::yield_now();
        }
        view.reset();
        run_frame(
            &ctx,
            &mut view,
            &mut utf8_doc,
            &mut utf8_state,
            vec![],
            500.0,
            false,
        );
        view.checkboxes.push((
            Rect::from_min_size(pos2(10.0, 10.0), vec2(20.0, 20.0)),
            1,
            false,
        ));
        click(
            &ctx,
            &mut view,
            &mut utf8_doc,
            &mut utf8_state,
            pos2(20.0, 20.0),
            500.0,
            false,
        );
        assert_eq!(utf8_doc.slice(0..utf8_doc.len()).as_ref(), "日本語\n");

        // 4. Modal overlay covering the checkbox absorbs the click.
        let mut doc = Document::from_text("- [ ] task\n");
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        while !state.is_settled() {
            state.update(&doc);
            std::thread::yield_now();
        }
        view.reset();
        run_frame(&ctx, &mut view, &mut doc, &mut state, vec![], 500.0, false);
        assert_eq!(view.checkboxes.len(), 1);
        let cb_rect = view.checkboxes[0].0;
        // Paint two frames with the modal open so egui finishes centering and
        // registers its backdrop layer before the user clicks on it.
        run_frame(&ctx, &mut view, &mut doc, &mut state, vec![], 500.0, true);
        run_frame(&ctx, &mut view, &mut doc, &mut state, vec![], 500.0, true);
        click(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            cb_rect.center(),
            500.0,
            true,
        );
        assert_eq!(
            doc.slice(0..doc.len()).as_ref(),
            "- [ ] task\n",
            "click on an overlay above a checkbox must not toggle it"
        );
    }

    #[test]
    fn repad_left_table_keeps_selection_anchor_on_valid_utf8_boundary() {
        use inkmark_parse::GfmParser;
        use std::sync::Arc;

        // Over-padded table that *shrinks* when re-padded; previously, raw
        // byte offsets inside `日本語` landed mid-UTF-8 and panicked in ropey.
        let src = "| a    | b |\n|---------|---|\n| 1       | 日本語 |\n\nafter\n";
        let edited_table_end = {
            let mut d = Document::from_text(src);
            let one = src.find('1').unwrap();
            d.apply(
                vec![Edit::insert(one + 1, "xy")],
                Selection::caret(one + 1),
                Selection::caret(one + 3),
                EditKind::Typing,
            )
            .unwrap();
            d.slice(0..d.len()).find("\n\nafter").unwrap()
        };

        let ctx = egui::Context::default();
        let edited_src = {
            let mut d = Document::from_text(src);
            let one = src.find('1').unwrap();
            d.apply(
                vec![Edit::insert(one + 1, "xy")],
                Selection::caret(one + 1),
                Selection::caret(one + 3),
                EditKind::Typing,
            )
            .unwrap();
            d.slice(0..d.len()).into_owned()
        };

        // Test every valid UTF-8 boundary inside the shrinking table.
        for (anchor, ch) in edited_src[..edited_table_end].char_indices() {
            let mut view =
                LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("repad"));
            view.text.begin_frame(
                TextConfig {
                    monospace: false,
                    font_size: view.font_size,
                    line_height: view.line_height,
                    wrap_width: Some(500.0),
                },
                1.0,
            );
            let mut doc = Document::from_text(src);
            let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
            while !state.is_settled() {
                state.update(&doc);
                std::thread::yield_now();
            }
            view.sync(&doc, false);
            view.focused = true;
            view.format_tables_on_leave = true;

            view.selection = Selection::caret(src.find('1').unwrap());
            view.repad_left_table(&mut doc, &mut state);
            let one = src.find('1').unwrap();
            doc.apply(
                vec![Edit::insert(one + 1, "xy")],
                Selection::caret(one + 1),
                Selection::caret(one + 3),
                EditKind::Typing,
            )
            .unwrap();
            while !state.is_settled() {
                state.update(&doc);
                std::thread::yield_now();
            }
            view.sync(&doc, false);

            view.selection = Selection {
                anchor,
                head: doc.len(),
            };
            view.repad_left_table(&mut doc, &mut state);
            assert!(
                doc.is_char_boundary(view.selection.anchor),
                "anchor {} (from {anchor}, {ch:?}) is mid-UTF-8",
                view.selection.anchor
            );
            assert!(
                doc.is_char_boundary(view.selection.head),
                "head {} is mid-UTF-8",
                view.selection.head
            );
            // Slicing the resulting selection must not panic.
            let sliced = doc.slice(view.selection.range()).into_owned();
            if matches!(ch, '日' | '本' | '語') {
                assert!(
                    sliced.starts_with(ch),
                    "expected anchor to stay on {ch:?}, got {sliced:?}"
                );
            }
        }
    }

    #[test]
    fn add_table_row_preserves_header_only_and_nested_tables() {
        use inkmark_parse::GfmParser;

        let ctx = egui::Context::default();
        for (src, caret_needle, key, expected) in [
            (
                "| A | B |\n|---|---|\n",
                "B",
                Key::Tab,
                "| A | B |\n|---|---|\n|  |  |\n",
            ),
            (
                "| A | B |\n|---|---|\n",
                "A",
                Key::Enter,
                "| A | B |\n|---|---|\n|  |  |\n",
            ),
            (
                "> | A | B |\n> |---|---|\n> | 1 | 2 |\n",
                "2",
                Key::Tab,
                "> | A | B |\n> |---|---|\n> | 1 | 2 |\n> |  |  |\n",
            ),
            (
                "- | A | B |\n  |---|---|\n",
                "B",
                Key::Enter,
                "- | A | B |\n  |---|---|\n  |  |  |\n",
            ),
        ] {
            let mut view =
                LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("tbl-add"));
            view.text.begin_frame(
                TextConfig {
                    monospace: false,
                    font_size: view.font_size,
                    line_height: view.line_height,
                    wrap_width: Some(500.0),
                },
                1.0,
            );
            let mut doc = Document::from_text(src);
            let parse = GfmParser.parse(src);
            view.sync(&doc, false);
            view.selection = Selection::caret(src.find(caret_needle).unwrap());
            let edited = view.table_key(&mut doc, &parse, key, false);
            assert_eq!(edited, Some(true), "expected row insert for {src:?}");
            assert_eq!(doc.slice(0..doc.len()).as_ref(), expected);
        }
    }

    fn settle_parse(state: &mut ParseState, doc: &Document) {
        while !state.is_settled() {
            state.update(doc);
            std::thread::yield_now();
        }
    }

    fn run_live_frame(
        ctx: &egui::Context,
        view: &mut LiveView,
        doc: &mut Document,
        state: &mut ParseState,
        events: Vec<Event>,
        size: Vec2,
    ) -> (f32, egui::FullOutput) {
        let mut avail = 0.0;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                events,
                ..egui::RawInput::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let rect = ui.available_rect_before_wrap();
                    let (_, text_right, _) = view.pane_bounds(rect);
                    avail = (text_right - rect.left() - 2.0 * PADDING).max(80.0);
                    view.show(ui, doc, Some(state), None);
                });
            },
        );
        out.textures_delta.clear();
        (avail, out)
    }

    fn assert_tables_match_fresh(
        ctx: &egui::Context,
        view: &mut LiveView,
        doc: &Document,
        parse: &ParseOutput,
        avail: f32,
        step: &str,
    ) {
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(avail),
            },
            1.0,
        );
        let mut fresh = LiveView::with_fonts(inkmark_text::Fonts::shared(ctx), Id::unique("fresh"));
        fresh.font_size = view.font_size;
        fresh.line_height = view.line_height;
        fresh.theme = view.theme.clone();
        fresh.focused = view.focused;
        fresh.selection = view.selection;
        fresh.parse_revision = view.parse_revision;
        fresh.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: fresh.font_size,
                line_height: fresh.line_height,
                wrap_width: Some(avail),
            },
            1.0,
        );
        fresh.math.begin_frame();
        fresh.sync(doc, false);

        let mut tables_checked = 0usize;
        for leaf in parse.blocks.leaves_from(0) {
            if !matches!(leaf.block.kind, BlockKind::Table { .. }) {
                continue;
            }
            tables_checked += 1;
            let cached_p = view.place(doc, parse, leaf.clone(), avail);
            let fresh_p = fresh.place(doc, parse, leaf, avail);
            let cg = cached_p.table.as_ref().expect("cached table grid");
            let fg = fresh_p.table.as_ref().expect("fresh table grid");
            assert_eq!(cg.col_w.len(), fg.col_w.len(), "{step}: col_w len");
            for (i, (a, b)) in cg.col_w.iter().zip(&fg.col_w).enumerate() {
                assert!(
                    (a - b).abs() <= 0.01,
                    "{step}: col_w[{i}] cached={a} fresh={b}"
                );
            }
            assert_eq!(cg.row_h.len(), fg.row_h.len(), "{step}: row_h len");
            for (i, (a, b)) in cg.row_h.iter().zip(&fg.row_h).enumerate() {
                assert!(
                    (a - b).abs() <= 0.01,
                    "{step}: row_h[{i}] cached={a} fresh={b}"
                );
            }
            assert_eq!(cg.cells.len(), fg.cells.len(), "{step}: cells len");
            for (ci, (cc, fc)) in cg.cells.iter().zip(&fg.cells).enumerate() {
                assert!(
                    (cc.origin.x - fc.origin.x).abs() <= 0.01
                        && (cc.origin.y - fc.origin.y).abs() <= 0.01,
                    "{step}: cell[{ci}] origin cached={:?} fresh={:?}",
                    cc.origin,
                    fc.origin
                );
                let cb = view.cell_body(doc, parse, cc);
                let fb = fresh.cell_body(doc, parse, fc);
                assert_eq!(
                    cb.layout.segments.len(),
                    fb.layout.segments.len(),
                    "{step}: cell[{ci}] segment count"
                );
                for (si, (cs, fs)) in cb
                    .layout
                    .segments
                    .iter()
                    .zip(&fb.layout.segments)
                    .enumerate()
                {
                    assert_eq!(
                        cs.text, fs.text,
                        "{step}: cell[{ci}] seg[{si}] text mismatch"
                    );
                    let cw = cb.geometry[si]
                        .rows
                        .iter()
                        .filter_map(|r| r.clusters.last().map(|c| c.x + c.w))
                        .fold(0.0f32, f32::max);
                    let fw = fb.geometry[si]
                        .rows
                        .iter()
                        .filter_map(|r| r.clusters.last().map(|c| c.x + c.w))
                        .fold(0.0f32, f32::max);
                    assert!(
                        (cw - fw).abs() <= 0.01,
                        "{step}: cell[{ci}] seg[{si}] width cached={cw} fresh={fw}"
                    );
                }
                assert!(
                    (cb.width() - fb.width()).abs() <= 0.01,
                    "{step}: cell[{ci}] body width cached={} fresh={}",
                    cb.width(),
                    fb.width()
                );
            }
        }
        assert!(tables_checked > 0, "{step}: expected at least one table");
    }

    #[test]
    fn table_cache_matches_fresh_view_across_edits_zoom_theme_resize_and_scroll() {
        use inkmark_parse::GfmParser;
        use std::sync::Arc;

        let src = concat!(
            "Intro paragraph.\n\n",
            "| Plain | Formatted | Space |\n",
            "|---|---|---|\n",
            "| alpha | **bold** text | \u{3000}\u{3000}wide |\n",
            "| beta | *em* phrase | \u{00A0}\u{00A0}nbsp |\n",
            "| gamma | plain cell | foo |\n\n",
            "Middle paragraph.\n\n",
            "| Second | Table |\n",
            "|---|---|\n",
            "| one | two |\n",
            "| \u{3000}\u{3000}\u{3000}three | **four** |\n",
        );
        let ctx = egui::Context::default();
        theme::set(&ctx, Theme::dark());
        let mut view =
            LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("oracle"));
        let mut doc = Document::from_text(src);
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        settle_parse(&mut state, &doc);

        // 1. Initial render.
        let (avail, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(900.0, 320.0),
        );
        assert_tables_match_fresh(&ctx, &mut view, &doc, state.output(), avail, "initial");

        // 2. Focus and type inside a cell.
        view.request_focus(&ctx);
        let alpha_end = doc.slice(0..doc.len()).find("alpha").unwrap() + "alpha".len();
        view.set_selection(Selection::caret(alpha_end));
        let _ = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![Event::Text("_edited".to_owned())],
            vec2(900.0, 320.0),
        );
        settle_parse(&mut state, &doc);
        let (avail, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(900.0, 320.0),
        );
        assert!(doc.slice(0..doc.len()).contains("alpha_edited"));
        assert_tables_match_fresh(&ctx, &mut view, &doc, state.output(), avail, "after edit");

        // 3. Move caret with arrows and selection into formatted cells.
        let bold_pos = doc.slice(0..doc.len()).find("bold").unwrap();
        view.set_selection(Selection::caret(bold_pos));
        let (avail, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![
                Event::Key {
                    key: Key::ArrowRight,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::SHIFT,
                },
                Event::Key {
                    key: Key::ArrowDown,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            vec2(900.0, 320.0),
        );
        assert_tables_match_fresh(
            &ctx,
            &mut view,
            &doc,
            state.output(),
            avail,
            "after caret/selection move",
        );

        // 4. Resize width: 900 -> 320 -> 700.
        for (label, w) in [("resize 320", 320.0), ("resize 700", 700.0)] {
            let (avail, _) = run_live_frame(
                &ctx,
                &mut view,
                &mut doc,
                &mut state,
                vec![],
                vec2(w, 320.0),
            );
            assert_tables_match_fresh(&ctx, &mut view, &doc, state.output(), avail, label);
        }

        // 5. Zoom font_size: 16.0 -> 22.0 -> 14.0.
        for (label, size) in [("zoom 22", 22.0), ("zoom 14", 14.0)] {
            view.font_size = size;
            view.line_height = (size * 1.625).round();
            let (avail, _) = run_live_frame(
                &ctx,
                &mut view,
                &mut doc,
                &mut state,
                vec![],
                vec2(700.0, 320.0),
            );
            assert_tables_match_fresh(&ctx, &mut view, &doc, state.output(), avail, label);
        }

        // 6. Theme switch: dark -> light -> dark.
        theme::set(&ctx, Theme::light());
        let (avail, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(700.0, 320.0),
        );
        assert_tables_match_fresh(&ctx, &mut view, &doc, state.output(), avail, "theme light");

        theme::set(&ctx, Theme::dark());
        let (avail, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(700.0, 320.0),
        );
        assert_tables_match_fresh(&ctx, &mut view, &doc, state.output(), avail, "theme dark");

        // 7. Scroll down toward the second table and back up.
        let second_line = doc.byte_to_line(doc.slice(0..doc.len()).find("Second").unwrap());
        view.set_scroll_pos(
            &doc,
            state.output(),
            ScrollPos {
                line: second_line,
                frac: 0.25,
            },
        );
        let (avail, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(700.0, 200.0),
        );
        assert_tables_match_fresh(&ctx, &mut view, &doc, state.output(), avail, "scroll down");

        view.set_scroll_pos(&doc, state.output(), ScrollPos { line: 0, frac: 0.0 });
        let (avail, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(700.0, 200.0),
        );
        assert_tables_match_fresh(&ctx, &mut view, &doc, state.output(), avail, "scroll top");
    }

    #[test]
    fn cell_cache_keeps_unicode_whitespace_distinct() {
        use inkmark_parse::GfmParser;

        let ctx = egui::Context::default();
        let width = 900.0;
        let make_view = || {
            let mut v = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("ws"));
            v.focused = false;
            v.text.begin_frame(
                TextConfig {
                    monospace: false,
                    font_size: v.font_size,
                    line_height: v.line_height,
                    wrap_width: Some(width),
                },
                1.0,
            );
            v
        };

        let foo_only_src = "| h |\n|---|\n| foo |\n";
        let foo_only_w = {
            let mut v = make_view();
            let doc = Document::from_text(foo_only_src);
            let parse = GfmParser.parse(foo_only_src);
            let leaf = parse.blocks.leaves_from(0).next().unwrap();
            v.place(&doc, &parse, leaf, width).table.unwrap().col_w[0]
        };

        for (label, src) in [
            (
                "ideographic space",
                "| h |\n|---|\n| foo |\n| \u{3000}\u{3000}\u{3000}\u{3000}foo |\n",
            ),
            ("nbsp", "| h |\n|---|\n| foo |\n| \u{00A0}\u{00A0}foo |\n"),
        ] {
            let doc = Document::from_text(src);
            let parse = GfmParser.parse(src);
            let leaf = parse.blocks.leaves_from(0).next().unwrap();
            let mut cached = make_view();
            let cached_w = cached
                .place(&doc, &parse, leaf.clone(), width)
                .table
                .unwrap()
                .col_w[0];
            let mut fresh = make_view();
            let fresh_w = fresh.place(&doc, &parse, leaf, width).table.unwrap().col_w[0];
            assert!(
                cached_w > foo_only_w + 1.0,
                "{label}: expected {cached_w} > {foo_only_w}"
            );
            assert!(
                (cached_w - fresh_w).abs() <= 0.01,
                "{label}: cached={cached_w} fresh={fresh_w}"
            );
        }

        // Across two tables on the same view: warm `foo` in table 1, then
        // measure `\u{3000}\u{3000}\u{3000}\u{3000}foo` in table 2.
        let two_tables =
            "| h |\n|---|\n| foo |\n\n| h |\n|---|\n| \u{3000}\u{3000}\u{3000}\u{3000}foo |\n";
        let doc = Document::from_text(two_tables);
        let parse = GfmParser.parse(two_tables);
        let tables: Vec<_> = parse
            .blocks
            .leaves_from(0)
            .filter(|l| matches!(l.block.kind, BlockKind::Table { .. }))
            .collect();
        assert_eq!(tables.len(), 2);
        let mut shared = make_view();
        let t1_w = shared
            .place(&doc, &parse, tables[0].clone(), width)
            .table
            .unwrap()
            .col_w[0];
        let t2_w = shared
            .place(&doc, &parse, tables[1].clone(), width)
            .table
            .unwrap()
            .col_w[0];
        let mut fresh_t2 = make_view();
        let fresh_t2_w = fresh_t2
            .place(&doc, &parse, tables[1].clone(), width)
            .table
            .unwrap()
            .col_w[0];
        assert!(t2_w > t1_w + 1.0, "two tables: t2={t2_w} vs t1={t1_w}");
        assert!(
            (t2_w - fresh_t2_w).abs() <= 0.01,
            "two tables: cached={t2_w} fresh={fresh_t2_w}"
        );

        // Identical text in body vs header cell must not share metrics
        // (header cells are bold).
        let body_then_head = "| h |\n|---|\n| samecell |\n\n| samecell |\n|---|\n| x |\n";
        let doc = Document::from_text(body_then_head);
        let parse = GfmParser.parse(body_then_head);
        let tables: Vec<_> = parse
            .blocks
            .leaves_from(0)
            .filter(|l| matches!(l.block.kind, BlockKind::Table { .. }))
            .collect();
        let mut shared = make_view();
        let body_w = shared
            .place(&doc, &parse, tables[0].clone(), width)
            .table
            .unwrap()
            .col_w[0];
        let head_w = shared
            .place(&doc, &parse, tables[1].clone(), width)
            .table
            .unwrap()
            .col_w[0];
        let mut fresh_head = make_view();
        let fresh_head_w = fresh_head
            .place(&doc, &parse, tables[1].clone(), width)
            .table
            .unwrap()
            .col_w[0];
        assert!(
            (head_w - fresh_head_w).abs() <= 0.01,
            "header vs body: cached={head_w} fresh={fresh_head_w}"
        );
        assert!(
            head_w >= body_w,
            "bold header ({head_w}) should be at least as wide as regular body ({body_w})"
        );
    }

    #[test]
    fn narrow_pane_wraps_cjk_and_long_code_url_within_avail() {
        use inkmark_parse::GfmParser;

        let ctx = egui::Context::default();
        let avail = 240.0;
        for (label, src) in [
            (
                "cjk",
                "| h |\n|---|\n| これは日本語の長いテスト文章でテーブルの列幅がペイン幅を超えないことを確認します |\n",
            ),
            (
                "code url",
                "| h |\n|---|\n| `https://example.com/a/very/long/path/segment/that/must/wrap/index.html` |\n",
            ),
        ] {
            let mut view =
                LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("narrow"));
            view.text.begin_frame(
                TextConfig {
                    monospace: false,
                    font_size: view.font_size,
                    line_height: view.line_height,
                    wrap_width: Some(avail),
                },
                1.0,
            );
            let doc = Document::from_text(src);
            let parse = GfmParser.parse(src);
            let leaf = parse.blocks.leaves_from(0).next().unwrap();
            let grid = view.place(&doc, &parse, leaf, avail).table.unwrap();
            assert!(
                grid.width() <= avail + 0.5,
                "{label}: grid width {} exceeded {avail}",
                grid.width()
            );
            assert!(
                grid.row_h[1] > grid.row_h[0],
                "{label}: expected body row to wrap taller ({} vs header {})",
                grid.row_h[1],
                grid.row_h[0]
            );
        }
    }

    #[test]
    fn table_zoom_updates_column_widths_and_row_heights() {
        use inkmark_parse::GfmParser;
        use std::sync::Arc;

        let src = "| Column A | Column B |\n|---|---|\n| hello world | second cell |\n";
        let ctx = egui::Context::default();
        let mut view = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("zoom"));
        let mut doc = Document::from_text(src);
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        settle_parse(&mut state, &doc);

        view.font_size = 16.0;
        view.line_height = (16.0_f32 * 1.625).round();
        let (avail_16, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(800.0, 300.0),
        );
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(avail_16),
            },
            1.0,
        );
        let leaf = state.output().blocks.leaves_from(0).next().unwrap();
        let grid_16 = view
            .place(&doc, state.output(), leaf.clone(), avail_16)
            .table
            .unwrap();

        view.font_size = 24.0;
        view.line_height = (24.0_f32 * 1.625).round();
        let (avail_24, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(800.0, 300.0),
        );
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(avail_24),
            },
            1.0,
        );
        let grid_24 = view
            .place(&doc, state.output(), leaf, avail_24)
            .table
            .unwrap();

        assert_eq!(grid_16.col_w.len(), grid_24.col_w.len());
        for (i, (w16, w24)) in grid_16.col_w.iter().zip(&grid_24.col_w).enumerate() {
            assert!(w24 > w16, "col_w[{i}] did not grow on zoom: {w16} -> {w24}");
        }
        assert_eq!(grid_16.row_h.len(), grid_24.row_h.len());
        for (i, (h16, h24)) in grid_16.row_h.iter().zip(&grid_24.row_h).enumerate() {
            assert!(h24 > h16, "row_h[{i}] did not grow on zoom: {h16} -> {h24}");
        }
    }

    #[test]
    fn caret_entering_and_leaving_table_row_updates_reveal_widths() {
        use inkmark_parse::GfmParser;

        let src = "outside\n\n| a | b |\n|---|---|\n| &amp;boldtext | x |\n";
        let ctx = egui::Context::default();
        let mut view =
            LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("reveal"));
        let width = 600.0;
        view.focused = true;
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(width),
            },
            1.0,
        );
        let doc = Document::from_text(src);
        let parse = GfmParser.parse(src);
        let table_leaf = parse
            .blocks
            .leaves_from(0)
            .find(|l| matches!(l.block.kind, BlockKind::Table { .. }))
            .unwrap();

        // Caret outside table: entity is collapsed to `&`.
        view.selection = Selection::caret(0);
        let hidden_grid = view
            .place(&doc, &parse, table_leaf.clone(), width)
            .table
            .unwrap();
        let hidden_w = hidden_grid.col_w[0];
        let hidden_text = view
            .cell_body(&doc, &parse, &hidden_grid.cells[2])
            .layout
            .segments[0]
            .text
            .clone();
        assert_eq!(hidden_text, "&boldtext");

        // Caret touching `&amp;`: source reveals and cell widens.
        view.selection = Selection::caret(src.find("&amp;").unwrap() + 1);
        let revealed_grid = view
            .place(&doc, &parse, table_leaf.clone(), width)
            .table
            .unwrap();
        let revealed_w = revealed_grid.col_w[0];
        let revealed_text = view
            .cell_body(&doc, &parse, &revealed_grid.cells[2])
            .layout
            .segments[0]
            .text
            .clone();
        assert_eq!(revealed_text, "&amp;boldtext");
        assert!(
            revealed_w > hidden_w,
            "expected revealed width {revealed_w} > hidden width {hidden_w}"
        );

        // Caret back outside: width reverts to hidden width.
        view.selection = Selection::caret(0);
        let reverted_grid = view.place(&doc, &parse, table_leaf, width).table.unwrap();
        let reverted_w = reverted_grid.col_w[0];
        let reverted_text = view
            .cell_body(&doc, &parse, &reverted_grid.cells[2])
            .layout
            .segments[0]
            .text
            .clone();
        assert_eq!(reverted_text, "&boldtext");
        assert!(
            (reverted_w - hidden_w).abs() <= 0.01,
            "expected reverted width {reverted_w} == hidden width {hidden_w}"
        );
    }

    #[test]
    fn culled_tall_table_hit_caret_selection_and_no_header_fill() {
        use inkmark_parse::GfmParser;
        use std::fmt::Write as _;
        use std::sync::Arc;

        fn shape_has_fill_rect(shape: &egui::Shape, fill: Color32) -> bool {
            match shape {
                egui::Shape::Rect(r) => r.fill == fill,
                egui::Shape::Vec(v) => v.iter().any(|s| shape_has_fill_rect(s, fill)),
                _ => false,
            }
        }

        let mut src = String::from("| header0 | header1 |\n|---|---|\n");
        for i in 1..60 {
            let _ = writeln!(src, "| row{i:02}_a | row{i:02}_b |");
        }

        let ctx = egui::Context::default();
        let mut view = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("cull"));
        let mut doc = Document::from_text(&src);
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        settle_parse(&mut state, &doc);

        let viewport = vec2(500.0, 200.0);
        // Baseline at scroll top: row 0 is visible, so header fill IS painted.
        let (_, top_out) = run_live_frame(&ctx, &mut view, &mut doc, &mut state, vec![], viewport);
        let head_fill = view.theme.code_background;
        assert!(
            top_out
                .shapes
                .iter()
                .any(|cs| shape_has_fill_rect(&cs.shape, head_fill)),
            "expected header background rect when row 0 is on-screen"
        );

        // Scroll deep into the table so row 0 is culled off-screen.
        let mid_line = doc.byte_to_line(src.find("row30_a").unwrap());
        view.set_scroll_pos(
            &doc,
            state.output(),
            ScrollPos {
                line: mid_line,
                frac: 0.0,
            },
        );
        // Selection spanning from culled row 0 to culled row 55.
        let row0_off = src.find("header0").unwrap();
        let row55_off = src.find("row55_b").unwrap();
        view.set_selection(Selection {
            anchor: row0_off,
            head: row55_off,
        });
        let (avail, culled_out) =
            run_live_frame(&ctx, &mut view, &mut doc, &mut state, vec![], viewport);
        assert!(
            !culled_out
                .shapes
                .iter()
                .any(|cs| shape_has_fill_rect(&cs.shape, head_fill)),
            "header background rect must not be painted when row 0 is off-screen"
        );

        let parse = state.output();
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(avail),
            },
            1.0,
        );
        let leaf = parse.blocks.leaves_from(0).next().unwrap();
        let placed = view.place(&doc, parse, leaf, avail);
        let grid = placed.table.as_ref().unwrap();

        // Hit-test and caret rect on a visible row near the culled boundary.
        let vis_row = 30usize;
        let row_range = grid.row_cells[vis_row].clone();
        let first_cell = &grid.cells[row_range.start];
        let last_cell = &grid.cells[row_range.end - 1];
        let local_pt = vec2(
            grid.col_x[0] + 10.0,
            TABLE_PAD + grid.row_y[vis_row] + grid.row_h[vis_row] * 0.5,
        );
        let (hit_off, _) = view.placed_hit(&doc, parse, &placed, local_pt);
        assert!(
            hit_off >= first_cell.block.range.start && hit_off <= last_cell.block.range.end,
            "placed_hit on visible row {vis_row} returned {hit_off}, outside {}..={}",
            first_cell.block.range.start,
            last_cell.block.range.end
        );

        let caret_off = src.find("row30_a").unwrap() + 2;
        let caret = view.placed_caret_rect(&doc, parse, &placed, caret_off, false);
        assert!(
            caret.min.x.is_finite()
                && caret.min.y.is_finite()
                && caret.max.x.is_finite()
                && caret.max.y.is_finite(),
            "caret rect not finite: {caret:?}"
        );
        assert!(caret.width() > 0.0 && caret.height() > 0.0, "{caret:?}");
        let row_top = TABLE_PAD + grid.row_y[vis_row];
        let row_bot = row_top + grid.row_h[vis_row];
        assert!(
            caret.top() >= row_top - 1.0 && caret.bottom() <= row_bot + 1.0,
            "caret {caret:?} outside row bounds {row_top}..{row_bot}"
        );
    }

    #[test]
    fn table_math_cell_updates_when_caret_enters_and_leaves_formula() {
        use inkmark_parse::GfmParser;

        let src = "outside\n\n| h |\n|---|\n| $x^2 + y^2$ |\n";
        let ctx = egui::Context::default();
        let mut view = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("tmath"));
        let width = 600.0;
        view.focused = true;
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(width),
            },
            1.0,
        );
        let doc = Document::from_text(src);
        let parse = GfmParser.parse(src);
        let table_leaf = parse
            .blocks
            .leaves_from(0)
            .find(|l| matches!(l.block.kind, BlockKind::Table { .. }))
            .unwrap();

        // Caret outside formula: stand-in 'M' is shown.
        view.selection = Selection::caret(0);
        let grid = view
            .place(&doc, &parse, table_leaf.clone(), width)
            .table
            .unwrap();
        let text = view.cell_body(&doc, &parse, &grid.cells[1]).layout.segments[0]
            .text
            .clone();
        assert!(
            text.contains('M') && !text.contains("x^2"),
            "expected stand-in 'M', got {text:?}"
        );

        // Caret inside `$x^2 + y^2$`: raw source is shown.
        view.selection = Selection::caret(src.find("x^2").unwrap());
        let grid = view
            .place(&doc, &parse, table_leaf.clone(), width)
            .table
            .unwrap();
        let text = view.cell_body(&doc, &parse, &grid.cells[1]).layout.segments[0]
            .text
            .clone();
        assert!(
            text.contains("$x^2 + y^2$"),
            "expected raw formula source, got {text:?}"
        );

        // Caret back outside: stand-in 'M' is shown again.
        view.selection = Selection::caret(0);
        let grid = view.place(&doc, &parse, table_leaf, width).table.unwrap();
        let text = view.cell_body(&doc, &parse, &grid.cells[1]).layout.segments[0]
            .text
            .clone();
        assert!(
            text.contains('M') && !text.contains("x^2"),
            "expected stand-in 'M' after leaving, got {text:?}"
        );
    }

    #[test]
    fn math_standin_width_follows_font_size_change() {
        use inkmark_parse::GfmParser;
        use std::sync::Arc;

        let src = "$a + b + c + d$\n";
        let ctx = egui::Context::default();
        let mut view = LiveView::with_fonts(inkmark_text::Fonts::shared(&ctx), Id::unique("mzoom"));
        let mut doc = Document::from_text(src);
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        settle_parse(&mut state, &doc);
        // Place caret outside the formula (at trailing newline) so stand-in is used.
        view.set_selection(Selection::caret(src.len()));

        view.font_size = 14.0;
        view.line_height = (14.0_f32 * 1.625).round();
        let (avail_14, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(600.0, 200.0),
        );
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(avail_14),
            },
            1.0,
        );
        let leaf = state.output().blocks.leaves_from(0).next().unwrap();
        let p14 = view.place(&doc, state.output(), leaf.clone(), avail_14);
        assert!(
            p14.body.layout.segments[0].text.contains('M'),
            "expected math stand-in at 14px, got {:?}",
            p14.body.layout.segments[0].text
        );
        let w14 = p14.body.width();

        view.font_size = 28.0;
        view.line_height = (28.0_f32 * 1.625).round();
        let (avail_28, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(600.0, 200.0),
        );
        view.text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: view.font_size,
                line_height: view.line_height,
                wrap_width: Some(avail_28),
            },
            1.0,
        );
        let p28 = view.place(&doc, state.output(), leaf, avail_28);
        assert!(
            p28.body.layout.segments[0].text.contains('M'),
            "expected math stand-in at 28px, got {:?}",
            p28.body.layout.segments[0].text
        );
        let w28 = p28.body.width();

        assert!(
            w28 > w14 * 1.3,
            "expected stand-in width to grow substantially on 14->28 zoom: {w14} -> {w28}"
        );
    }

    #[test]
    fn reset_clears_per_document_transient_state() {
        let ctx = egui::Context::default();
        let mut view = LiveView::new(&ctx, Id::unique("live-reset-state"));
        view.preedit = "nihao".to_owned();
        view.dragging = true;
        view.scrolled = true;
        view.seal_undo = true;
        view.hint = Some("hint");
        view.follow = Some(crate::LinkClick { at: 4, pin: false });
        view.table_visit = Some((0, "| a |".to_owned()));
        view.upstream_at = Some(3);
        view.hit_upstream = true;
        view.selection_current = true;
        view.pending_scroll = Some(ScrollPos { line: 2, frac: 0.5 });
        view.parse_revision = 7;
        view.reveal_caret = 3;
        view.remeasure.push(1);
        view.checkboxes.push((
            Rect::from_min_size(pos2(0.0, 0.0), vec2(10.0, 10.0)),
            2,
            false,
        ));

        view.reset();

        assert!(view.preedit.is_empty());
        assert!(!view.dragging);
        assert!(!view.scrolled);
        assert!(!view.seal_undo);
        assert!(view.hint.is_none());
        assert!(view.follow.is_none());
        assert!(view.table_visit.is_none());
        assert!(view.upstream_at.is_none());
        assert!(!view.hit_upstream);
        assert!(!view.selection_current);
        assert!(view.pending_scroll.is_none());
        assert_eq!(view.parse_revision, 0);
        assert_eq!(view.reveal_caret, 0);
        assert!(view.remeasure.is_empty());
        assert!(view.checkboxes.is_empty());
    }

    #[test]
    fn step_crosses_long_table_delimiter_row_without_entering_syntax() {
        use inkmark_parse::{GfmParser, MarkdownParser};

        let ctx = egui::Context::default();
        let mut view = LiveView::new(&ctx, Id::unique("live-long-delim"));
        let dashes = "-".repeat(320);
        let src = format!("| a | b |\n| {dashes} | --- |\n| c | d |\n");
        let doc = Document::from_text(&src);
        let parse = GfmParser.parse(&src);

        let b_end = src.find('b').unwrap() + 1;
        let c_start = src.find("| c").unwrap() + 2;
        view.selection = Selection::caret(b_end);
        let forward = view.step(&doc, &parse, true, false, Step::Move);
        assert_eq!(
            forward, c_start,
            "stepping forward across >256-byte delimiter row must land at next cell"
        );
        let forward_del = view.step(&doc, &parse, true, false, Step::Delete);
        assert_eq!(forward_del, c_start);

        view.selection = Selection::caret(c_start);
        let backward = view.step(&doc, &parse, false, false, Step::Move);
        assert_eq!(
            backward, b_end,
            "stepping backward across >256-byte delimiter row must land at previous cell"
        );

        // Stepping forward past the last cell leaves the table cleanly.
        let d_end = src.rfind('d').unwrap() + 1;
        view.selection = Selection::caret(d_end);
        let after_table = view.step(&doc, &parse, true, false, Step::Move);
        assert_eq!(after_table, src.len());
    }

    #[test]
    fn raw_non_leaf_line_supports_caret_hit_end_and_selection() {
        use inkmark_parse::GfmParser;
        use std::sync::Arc;

        let ctx = egui::Context::default();
        let mut view = LiveView::new(&ctx, Id::unique("live-raw-non-leaf"));
        let mut doc = Document::from_text("[ref]: https://example.com\n");
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        settle_parse(&mut state, &doc);
        let (avail, _) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(600.0, 200.0),
        );
        let frame = Frame {
            rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 200.0)),
            left: 16.0,
            width: avail,
        };
        assert!(leaf_at_line(&doc, state.output(), 0).is_none());

        // Caret mid-line must sit at x > 0.
        view.selection = Selection::caret(10);
        let (top, x, _) = view.caret_doc(&doc, state.output(), frame);
        assert!(
            x > 0.0,
            "caret on raw non-leaf line must not be stuck at x=0"
        );

        // Hit-testing at that x must return a non-zero offset near 10.
        let hit = view.offset_at_doc(&doc, state.output(), frame, top + 2.0, x);
        assert_eq!(hit, 10);

        // End on a raw non-leaf line must reach the end of the line, not col 0.
        let (end_off, _) = view.row_edge(&doc, state.output(), frame, true);
        assert_eq!(end_off, doc.line_range(0).end);

        // Painting with a selection on the raw line must emit a selection fill rect.
        view.selection = Selection {
            anchor: 0,
            head: 10,
        };
        let (_, output) = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(600.0, 200.0),
        );
        let has_sel_fill = output.shapes.iter().any(|s| {
            matches!(
                &s.shape,
                egui::Shape::Rect(r) if r.fill == view.theme.selection && r.rect.width() > 0.0
            )
        });
        assert!(
            has_sel_fill,
            "selection on a raw non-leaf line must be painted"
        );
    }

    #[test]
    fn ime_delete_surrounding_updates_document_and_clamps_to_table_cell() {
        use inkmark_parse::GfmParser;
        use std::sync::Arc;

        let ctx = egui::Context::default();
        let mut view = LiveView::new(&ctx, Id::unique("live-ime-del"));
        let mut doc = Document::from_text("hello world!");
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        settle_parse(&mut state, &doc);
        let original = Selection {
            anchor: 6,
            head: 11,
        };
        view.set_selection(original);
        view.request_focus(&ctx);
        let _ = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(600.0, 200.0),
        );

        let _ = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![Event::Ime(ImeEvent::DeleteSurrounding {
                before_chars: 1,
                after_chars: 1,
            })],
            vec2(600.0, 200.0),
        );
        assert_eq!(doc.slice(0..doc.len()).as_ref(), "hello");
        assert_eq!(view.selection(), Selection::caret(5));

        assert!(view.undo(&mut doc, false));
        assert_eq!(doc.slice(0..doc.len()).as_ref(), "hello world!");
        assert_eq!(view.selection(), original);

        // Inside a table cell, DeleteSurrounding must not delete pipes or cross cells.
        let src = "| a | b |\n| - | - |\n";
        let mut doc = Document::from_text(src);
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        settle_parse(&mut state, &doc);
        let mut view = LiveView::new(&ctx, Id::unique("live-ime-table"));
        let b_end = src.find('b').unwrap() + 1;
        view.set_selection(Selection::caret(b_end));
        view.request_focus(&ctx);
        let _ = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(600.0, 200.0),
        );
        let _ = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![Event::Ime(ImeEvent::DeleteSurrounding {
                before_chars: 5,
                after_chars: 5,
            })],
            vec2(600.0, 200.0),
        );
        assert_eq!(doc.slice(0..doc.len()).as_ref(), "| a |  |\n| - | - |\n");
    }

    #[test]
    fn primary_click_clears_live_preedit() {
        use inkmark_parse::GfmParser;
        use std::sync::Arc;

        let ctx = egui::Context::default();
        let mut view = LiveView::new(&ctx, Id::unique("live-click-preedit"));
        let mut doc = Document::from_text("hello world!");
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        settle_parse(&mut state, &doc);
        view.request_focus(&ctx);
        let _ = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(600.0, 200.0),
        );

        view.preedit = "comp".to_owned();
        let _ = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![
                Event::PointerMoved(pos2(40.0, 30.0)),
                Event::PointerButton {
                    pos: pos2(40.0, 30.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            vec2(600.0, 200.0),
        );
        assert!(
            view.preedit.is_empty(),
            "clicking in LiveView must clear active preedit"
        );
    }

    #[test]
    fn frontmatter_enter_keeps_indentation_and_reveals_at_cursor() {
        use inkmark_parse::GfmParser;
        use std::sync::Arc;

        let src = "---\nname: demo\nglobs:\n  - \"*.rs\"\n---\n\n# Title\n";
        let ctx = egui::Context::default();
        let mut view = LiveView::new(&ctx, Id::unique("live-frontmatter"));
        let mut doc = Document::from_text(src);
        let mut state = ParseState::new(Arc::new(GfmParser), &doc, || {});
        settle_parse(&mut state, &doc);

        // Place caret on `# Title` and paint: frontmatter renders as a card.
        let title_at = src.find("# Title").unwrap();
        view.set_selection(Selection::caret(title_at));
        view.request_focus(&ctx);
        let _ = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(600.0, 300.0),
        );
        let parse = state.output();
        let fm_leaf = parse.blocks.leaves_from(0).next().unwrap();
        assert_eq!(fm_leaf.block.kind, BlockKind::Frontmatter);
        let card = view.place(&doc, parse, fm_leaf.clone(), 500.0);
        assert_eq!(
            card.body.layout.style,
            LeafStyle::Frontmatter { revealed: false }
        );

        // Move caret to the end of `  - "*.rs"` and press Enter: raw YAML is
        // revealed and Enter keeps the 2-space indentation without adding `\n\n`.
        let glob_end = src.find("*.rs\"").unwrap() + 5;
        view.set_selection(Selection::caret(glob_end));
        let revealed = view.place(&doc, parse, fm_leaf, 500.0);
        assert_eq!(
            revealed.body.layout.style,
            LeafStyle::Frontmatter { revealed: true }
        );

        let _ = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            vec2(600.0, 300.0),
        );
        assert_eq!(
            doc.slice(0..doc.len()).as_ref(),
            "---\nname: demo\nglobs:\n  - \"*.rs\"\n  \n---\n\n# Title\n"
        );
    }

    #[test]
    fn fenced_code_copy_button_copies_body_without_moving_caret() {
        let src = "Intro\n\n> ```rust\n> let a = 1;\n> println!(\"{a}\");\n> ```\n";
        let mut doc = Document::from_text(src);
        let mut state = ParseState::new(std::sync::Arc::new(inkmark_parse::GfmParser), &doc, || {});
        settle_parse(&mut state, &doc);
        let ctx = egui::Context::default();
        let mut view = LiveView::new(&ctx, Id::unique("copy-btn"));
        view.set_selection(Selection::caret(0));

        // First frame draws the fenced code block and records its Copy button.
        let _ = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![],
            vec2(600.0, 300.0),
        );
        assert_eq!(view.copy_buttons.len(), 1);
        let btn_pos = view.copy_buttons[0].0.center();
        let block_range = view.copy_buttons[0].1.clone();

        // Click the Copy button: copies the exact code body (no fences, no `> `),
        // keeps the caret at 0, and records `copied_block`.
        let out = run_live_frame(
            &ctx,
            &mut view,
            &mut doc,
            &mut state,
            vec![
                Event::PointerMoved(btn_pos),
                Event::PointerButton {
                    pos: btn_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            vec2(600.0, 300.0),
        );
        let copied: Vec<String> = out
            .1
            .platform_output
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                egui::OutputCommand::CopyText(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(copied, vec!["let a = 1;\nprintln!(\"{a}\");".to_string()]);
        assert_eq!(view.selection().head, 0);
        assert_eq!(
            view.copied_block.as_ref().map(|(r, _)| r.clone()),
            Some(block_range)
        );
        assert_eq!(doc.slice(0..doc.len()).as_ref(), src);
    }
}
