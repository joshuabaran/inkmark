use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use cosmic_text::{
    Attrs, AttrsList, BufferLine, Ellipsize, Family, FontSystem, Hinting, LineEnding, Metrics,
    ShapeRunCache, Shaping, Style, Weight, Wrap,
};
use egui::{Color32, Mesh, Painter, Pos2, Rect, Shape, pos2, vec2};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::atlas::{AtlasStats, GlyphAtlas};
use crate::fallback::{FallbackMatch, FallbackResolver, MISSING_FAMILY_A, MISSING_FAMILY_B};
use crate::geometry::{ClusterSpan, LineGeometry, Row};

const TAB_WIDTH: u16 = 4;
/// Laid-out lines kept between frames before unused ones are dropped.
const LINE_CACHE_CAPACITY: usize = 4096;
/// Bounds on monospace wide-character font scaling so a degenerate fallback
/// glyph advance cannot request an enormous swash rasterization.
const WIDE_SCALE_MIN: f32 = 0.1;
const WIDE_SCALE_MAX: f32 = 4.0;
const WIDE_SCALE_CACHE_LIMIT: usize = 8192;

/// Layout settings for a pane. Sizes are in points; changing any of them
/// invalidates every cached layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextConfig {
    pub monospace: bool,
    pub font_size: f32,
    pub line_height: f32,
    /// Soft-wrap width, or `None` for no wrapping.
    pub wrap_width: Option<f32>,
}

/// Font choices that change layout (colors don't; they apply at paint time).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FontStyle {
    pub mono: bool,
    pub bold: bool,
    pub italic: bool,
    /// Size relative to the pane's font size, in percent.
    pub scale: u16,
}

impl Default for FontStyle {
    fn default() -> Self {
        Self {
            mono: false,
            bold: false,
            italic: false,
            scale: 100,
        }
    }
}

/// A line with styled runs. Bytes outside `runs` use the pane's default font.
#[derive(Clone, Copy, Debug)]
pub struct RichLine<'a> {
    pub text: &'a str,
    pub runs: &'a [(Range<usize>, FontStyle)],
    /// Wrap width in points; `None` uses the pane's.
    pub wrap_width: Option<f32>,
}

impl<'a> RichLine<'a> {
    pub fn plain(text: &'a str) -> Self {
        Self {
            text,
            runs: &[],
            wrap_width: None,
        }
    }

    fn key_hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.text.hash(&mut h);
        self.runs.hash(&mut h);
        self.wrap_width.map(f32::to_bits).hash(&mut h);
        h.finish()
    }

    fn matches(&self, key: &LineKey) -> bool {
        key.text == self.text
            && key.runs == self.runs
            && key.wrap_width == self.wrap_width.map(f32::to_bits)
    }
}

struct LineKey {
    text: String,
    runs: Vec<(Range<usize>, FontStyle)>,
    wrap_width: Option<u32>,
}

struct CachedLine {
    key: LineKey,
    line: BufferLine,
    last_used: u64,
    /// Both copies of the source plus the shaped glyphs.
    bytes: usize,
}

/// Bytes a cached line is estimated to hold. `BufferLine` keeps its own
/// copy of the source, and the shape cache holds another glyph array that
/// this crate cannot see, so the laid-out glyphs are counted twice.
fn account(key: &LineKey, line: &BufferLine, line_height_px: f32) -> usize {
    let mut bytes = key.text.len()
        + line.text().len()
        + key.runs.capacity() * std::mem::size_of::<(Range<usize>, FontStyle)>();
    let glyph = std::mem::size_of::<cosmic_text::LayoutGlyph>() * 2;
    for run in line.layout_runs(None, line_height_px) {
        bytes += std::mem::size_of::<cosmic_text::LayoutLine>();
        bytes += run.glyphs.len() * glyph;
    }
    bytes
}

/// The font database and glyph atlas, shared by every pane's renderer.
pub struct Fonts {
    ctx: egui::Context,
    font_system: FontSystem,
    fallback: FallbackResolver,
    atlas: GlyphAtlas,
    /// egui pass the atlas was last prepared for.
    pass: Option<u64>,
    /// Number of egui passes seen, for periodic `shape_run_cache` trimming.
    pass_count: u64,
    /// Cold line shapes since last `shape_run_cache` trim (keeps memory
    /// bounded even when `cumulative_pass_nr` does not advance).
    shapes_since_trim: u32,
    /// Bumped when the font families change, so renderers re-shape.
    generation: u64,
}

pub type SharedFonts = Rc<RefCell<Fonts>>;

impl Fonts {
    pub fn shared(ctx: &egui::Context) -> SharedFonts {
        Self::from_font_system(ctx, FontSystem::new())
    }

    fn from_font_system(ctx: &egui::Context, font_system: FontSystem) -> SharedFonts {
        Rc::new(RefCell::new(Self {
            ctx: ctx.clone(),
            font_system,
            fallback: FallbackResolver::default(),
            atlas: GlyphAtlas::new(ctx),
            pass: None,
            pass_count: 0,
            shapes_since_trim: 0,
            generation: 0,
        }))
    }

    /// Whether a font family with this name is installed (any case).
    pub fn has_family(&self, name: &str) -> bool {
        self.installed_family(name).is_some()
    }

    /// The installed family `name` refers to, spelled as the font names
    /// itself: font lookups compare names exactly, so a name typed in
    /// another case must be stored in this spelling. Exact matches win.
    pub fn installed_family(&self, name: &str) -> Option<String> {
        let mut folded = None;
        for face in self.font_system.db().faces() {
            for (family, _) in &face.families {
                if family == name {
                    return Some(family.clone());
                }
                if folded.is_none() && family.eq_ignore_ascii_case(name) {
                    folded = Some(family.clone());
                }
            }
        }
        folded
    }

    /// The families code (monospace) and plain text (sans-serif) use now.
    pub fn families(&self) -> (String, String) {
        use cosmic_text::fontdb::Family as F;
        let db = self.font_system.db();
        (
            db.family_name(&F::Monospace).to_owned(),
            db.family_name(&F::SansSerif).to_owned(),
        )
    }

    /// The families plain text and code use (`None` leaves one as it is).
    /// Names that aren't installed are skipped and returned, so the caller
    /// can say so.
    pub fn set_families(&mut self, monospace: Option<&str>, sans: Option<&str>) -> Vec<String> {
        let mut missing = Vec::new();
        let mut changed = false;
        for (name, mono) in [(monospace, true), (sans, false)] {
            let Some(name) = name else { continue };
            let Some(name) = self.installed_family(name) else {
                missing.push(name.to_owned());
                continue;
            };
            let db = self.font_system.db_mut();
            if mono {
                db.set_monospace_family(name);
            } else {
                db.set_sans_serif_family(name);
            }
            changed = true;
        }
        if changed {
            self.generation += 1;
            self.fallback.invalidate_primaries();
            self.font_system.shape_run_cache = ShapeRunCache::default();
            self.shapes_since_trim = 0;
        }
        missing
    }

    /// Prepares the atlas once per egui pass, however many panes draw.
    fn begin_pass(&mut self) {
        let pass = self.ctx.cumulative_pass_nr();
        if self.pass != Some(pass) {
            self.pass = Some(pass);
            self.pass_count += 1;
            if self.pass_count.is_multiple_of(32) {
                self.font_system.shape_run_cache.trim(8);
                self.shapes_since_trim = 0;
            }
            self.atlas.begin_frame();
        }
    }

    fn note_cold_shape(&mut self) {
        self.shapes_since_trim += 1;
        if self.shapes_since_trim >= 4096 {
            self.font_system.shape_run_cache.trim(2);
            self.shapes_since_trim = 0;
        }
    }
}

/// Lays out lines with cosmic-text and paints them through the glyph atlas.
///
/// Everything is laid out in physical pixels with metrics hinting, then
/// converted to points at paint time, so glyphs land on the pixel grid at any
/// scale factor. Layouts are cached by content (text, runs, wrap width), so
/// inserting or deleting lines doesn't invalidate the lines around them.
pub struct TextRenderer {
    fonts: SharedFonts,
    config: Option<TextConfig>,
    pixels_per_point: f32,
    /// Line height rounded to whole physical pixels.
    line_height_px: f32,
    /// Average advance of typical text, for height estimates.
    avg_advance_px: f32,
    lines: HashMap<u64, CachedLine>,
    /// Monospace wide-char scales cached per `(char, FontStyle)` for the
    /// current `(config, pixels_per_point, font_generation)`.
    wide_scale_cache: HashMap<(char, FontStyle), Option<f32>>,
    /// Running total of [`CachedLine::bytes`]. Trim reads this instead of
    /// walking every pane's lines on every frame.
    cached_bytes: usize,
    frame: u64,
    /// `Fonts::generation` the cached lines were shaped with.
    font_generation: u64,
}

/// One mesh per atlas page, filled by [`TextRenderer::draw_line`].
#[derive(Default)]
pub struct GlyphMeshes {
    meshes: Vec<Mesh>,
}

impl GlyphMeshes {
    fn mesh(&mut self, atlas: &GlyphAtlas, page: usize) -> &mut Mesh {
        while self.meshes.len() <= page {
            self.meshes
                .push(Mesh::with_texture(atlas.texture_id(self.meshes.len())));
        }
        &mut self.meshes[page]
    }

    pub fn vertex_count(&self) -> usize {
        self.meshes.iter().map(|m| m.vertices.len()).sum()
    }
}

impl TextRenderer {
    /// A renderer with its own fonts; prefer [`with_fonts`](Self::with_fonts)
    /// when several panes are on screen.
    pub fn new(ctx: &egui::Context) -> Self {
        Self::with_fonts(Fonts::shared(ctx))
    }

    pub fn with_fonts(fonts: SharedFonts) -> Self {
        Self {
            fonts,
            config: None,
            pixels_per_point: 1.0,
            line_height_px: 0.0,
            avg_advance_px: 0.0,
            lines: HashMap::new(),
            wide_scale_cache: HashMap::new(),
            cached_bytes: 0,
            frame: 0,
            font_generation: 0,
        }
    }

    /// Starts a frame. Returns `true` if layout was invalidated, in which case
    /// callers must re-estimate their line heights.
    pub fn begin_frame(&mut self, config: TextConfig, pixels_per_point: f32) -> bool {
        self.frame += 1;
        let generation = {
            let mut fonts = self.fonts.borrow_mut();
            fonts.begin_pass();
            fonts.generation
        };
        if self.config == Some(config)
            && self.pixels_per_point == pixels_per_point
            && self.font_generation == generation
        {
            return false;
        }
        self.font_generation = generation;
        self.config = Some(config);
        self.pixels_per_point = pixels_per_point;
        self.line_height_px = (config.line_height * pixels_per_point).round().max(1.0);
        // Drop the table, not only its entries, so a font change does not
        // keep the buckets from thousands of old lines.
        self.lines = HashMap::new();
        self.wide_scale_cache.clear();
        self.cached_bytes = 0;
        self.avg_advance_px = self.measure_avg_advance();
        true
    }

    fn config(&self) -> TextConfig {
        self.config.expect("begin_frame not called")
    }

    fn is_mono_style(&self, style: FontStyle) -> bool {
        style.mono || (self.config().monospace && style == FontStyle::default())
    }

    fn attrs(&self, style: FontStyle) -> Attrs<'static> {
        let config = self.config();
        let family = if self.is_mono_style(style) {
            Family::Monospace
        } else {
            Family::SansSerif
        };
        let scale = f32::from(style.scale) / 100.0;
        let ppp = self.pixels_per_point;
        Attrs::new()
            .family(family)
            .weight(if style.bold {
                Weight::BOLD
            } else {
                Weight::NORMAL
            })
            .style(if style.italic {
                Style::Italic
            } else {
                Style::Normal
            })
            .metrics(Metrics::new(
                config.font_size * scale * ppp,
                (config.line_height * scale * ppp).round(),
            ))
    }

    /// A line to shape. `wide` scales the wide characters starting at those
    /// byte offsets (see `wide_scales`), sorted by offset.
    fn new_line(&self, line: RichLine, wide: &[(usize, f32)]) -> BufferLine {
        let default_attrs = self.attrs(FontStyle::default());
        let mut attrs = AttrsList::new(&default_attrs);
        for (range, style) in line.runs {
            attrs.add_span(range.clone(), &self.attrs(*style));
        }
        if line.text.is_ascii() {
            return BufferLine::new(line.text, LineEnding::None, attrs, Shaping::Advanced);
        }

        let config = self.config();
        let ppp = self.pixels_per_point;
        let mut fonts = self.fonts.borrow_mut();
        let Fonts {
            font_system,
            fallback,
            ..
        } = &mut *fonts;

        #[derive(PartialEq, Eq)]
        struct PendingKey {
            style: FontStyle,
            family: Option<Arc<str>>,
            scale_bits: Option<u32>,
        }

        let flush = |attrs: &mut AttrsList, pending: &mut Option<(Range<usize>, PendingKey)>| {
            let Some((range, key)) = pending.take() else {
                return;
            };
            let mut span_attrs = self.attrs(key.style);
            if let Some(bits) = key.scale_bits {
                let scale = f32::from_bits(bits);
                let style_scale = f32::from(key.style.scale) / 100.0;
                span_attrs = span_attrs.metrics(Metrics::new(
                    config.font_size * style_scale * ppp * scale,
                    (config.line_height * style_scale * ppp).round(),
                ));
            }
            if let Some(fam) = &key.family {
                span_attrs = span_attrs.family(Family::Name(fam));
            }
            attrs.add_span(range, &span_attrs);
        };

        let mut wide_idx = 0usize;
        let mut missing_toggle = false;
        let mut pending: Option<(Range<usize>, PendingKey)> = None;

        for (at, egc) in line.text.grapheme_indices(true) {
            let end = at + egc.len();
            while wide_idx < wide.len() && wide[wide_idx].0 < at {
                wide_idx += 1;
            }
            let wide_scale = wide
                .get(wide_idx)
                .filter(|&&(w_at, _)| w_at == at)
                .map(|&(_, s)| s);

            if egc.is_ascii() && wide_scale.is_none() {
                flush(&mut attrs, &mut pending);
                continue;
            }

            let style = style_at(line.runs, at);
            let mono = self.is_mono_style(style);
            let fb = fallback.resolve_grapheme(font_system, mono, egc);

            match fb {
                FallbackMatch::Primary if wide_scale.is_none() => {
                    flush(&mut attrs, &mut pending);
                }
                FallbackMatch::Primary | FallbackMatch::Family(_) => {
                    let family = match fb {
                        FallbackMatch::Family(fam) => Some(fam),
                        _ => None,
                    };
                    let key = PendingKey {
                        style,
                        family,
                        scale_bits: wide_scale.map(f32::to_bits),
                    };
                    match &mut pending {
                        Some((range, prev_key)) if range.end == at && *prev_key == key => {
                            range.end = end;
                        }
                        _ => {
                            flush(&mut attrs, &mut pending);
                            pending = Some((at..end, key));
                        }
                    }
                }
                FallbackMatch::Missing => {
                    flush(&mut attrs, &mut pending);
                    missing_toggle = !missing_toggle;
                    let sentinel = if missing_toggle {
                        MISSING_FAMILY_A
                    } else {
                        MISSING_FAMILY_B
                    };
                    let mut span_attrs = self.attrs(style).family(Family::Name(sentinel));
                    if let Some(scale) = wide_scale {
                        let style_scale = f32::from(style.scale) / 100.0;
                        span_attrs = span_attrs.metrics(Metrics::new(
                            config.font_size * style_scale * ppp * scale,
                            (config.line_height * style_scale * ppp).round(),
                        ));
                    }
                    fallback.seed_missing_run(font_system, mono, egc, &default_attrs, &span_attrs);
                    attrs.add_span(at..end, &span_attrs);
                }
            }
        }
        flush(&mut attrs, &mut pending);

        BufferLine::new(line.text, LineEnding::None, attrs, Shaping::Advanced)
    }

    /// Monospace text: how much to scale each wide character (CJK, most
    /// emoji) so it's shaped exactly two cells wide, and wrapping sees the
    /// width it's drawn at. Measured per `(char, FontStyle)` and cached across
    /// lines: a CJK font draws them 1 em wide, but emoji and the boxes of a
    /// missing font differ.
    fn wide_scales(&mut self, line: RichLine) -> Vec<(usize, f32)> {
        let config = self.config();
        let cell = self.avg_advance_px;
        if !config.monospace || cell <= 0.0 || line.text.is_ascii() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (at, c) in line.text.char_indices() {
            if unicode_width::UnicodeWidthChar::width(c) == Some(2) {
                let style = style_at(line.runs, at);
                if let Some(scale) = self.wide_scale_for(c, style) {
                    out.push((at, scale));
                }
            }
        }
        out
    }

    fn wide_scale_for(&mut self, ch: char, style: FontStyle) -> Option<f32> {
        let config = self.config();
        let cell = self.avg_advance_px;
        if !config.monospace || cell <= 0.0 {
            return None;
        }
        if let Some(&cached) = self.wide_scale_cache.get(&(ch, style)) {
            return cached;
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let run = [(0..s.len(), style)];
        let runs = if style == FontStyle::default() {
            &[][..]
        } else {
            &run[..]
        };
        let probe_line = RichLine {
            text: s,
            runs,
            wrap_width: None,
        };
        let mut probe = self.new_line(probe_line, &[]);
        let ppp = self.pixels_per_point;
        let laid = layout(
            &mut probe,
            &mut self.fonts.borrow_mut().font_system,
            config,
            None,
            ppp,
            false,
            None,
        );
        let w = laid
            .iter()
            .flat_map(|l| l.glyphs.iter())
            .map(|g| g.w)
            .fold(0.0f32, f32::max);
        let style_scale = f32::from(style.scale) / 100.0;
        let scale = clamp_wide_scale(cell * style_scale, w);
        if self.wide_scale_cache.len() >= WIDE_SCALE_CACHE_LIMIT {
            self.wide_scale_cache.clear();
        }
        self.wide_scale_cache.insert((ch, style), scale);
        scale
    }

    /// Monospace text on its cell grid: each glyph's `(x, w)` in pixels
    /// from the row's start, one cell per column its cluster takes (two for
    /// wide characters, a tab to the next stop), and how far to shift the
    /// drawn glyph to center it in its cells. `None` for proportional text.
    fn cells(
        &self,
        glyphs: &[cosmic_text::LayoutGlyph],
        text: &str,
    ) -> Option<Vec<(f32, f32, f32)>> {
        if !self.config().monospace || self.avg_advance_px <= 0.0 {
            return None;
        }
        let cell = self.avg_advance_px;
        let mut col = 0usize;
        let mut out: Vec<(f32, f32, f32)> = Vec::with_capacity(glyphs.len());
        let mut prev: Option<(usize, (f32, f32, f32))> = None;
        for g in glyphs {
            // More glyphs of one cluster (combining marks): the same cells.
            if let Some((start, placed)) = prev
                && start == g.start
            {
                out.push(placed);
                continue;
            }
            let cluster = text.get(g.start..g.end).unwrap_or("");
            let cols = if cluster == "\t" {
                TAB_WIDTH as usize - col % TAB_WIDTH as usize
            } else {
                unicode_width::UnicodeWidthStr::width(cluster).max(1)
            };
            let (x, w) = (col as f32 * cell, cols as f32 * cell);
            let center = if cluster == "\t" {
                0.0
            } else {
                ((w - g.w) / 2.0).max(0.0)
            };
            let placed = (x, w, center);
            out.push(placed);
            prev = Some((g.start, placed));
            col += cols;
        }
        Some(out)
    }

    /// Average advance of typical text, in points. Zero before the first
    /// [`begin_frame`](Self::begin_frame), and when the scale is not positive.
    pub fn avg_advance(&self) -> f32 {
        let scale = self.pixels_per_point;
        if scale <= 0.0 {
            0.0
        } else {
            self.avg_advance_px / scale
        }
    }

    fn measure_avg_advance(&mut self) -> f32 {
        const SAMPLE: &str = "The quick brown fox jumps over the lazy dog, then naps; 0123456789.";
        let (config, ppp) = (self.config(), self.pixels_per_point);
        let mut line = self.new_line(RichLine::plain(SAMPLE), &[]);
        let width = layout(
            &mut line,
            &mut self.fonts.borrow_mut().font_system,
            config,
            None,
            ppp,
            false,
            None,
        )
        .iter()
        .map(|l| l.w)
        .sum::<f32>();
        width / SAMPLE.chars().count() as f32
    }

    /// Height of a line in points, guessed from its length without shaping.
    pub fn estimate_height(&self, char_count: usize) -> f32 {
        let rows = match self.config().wrap_width {
            Some(width) if char_count > 0 => {
                let per_row = (width * self.pixels_per_point / self.avg_advance_px)
                    .floor()
                    .max(1.0);
                (char_count as f32 / per_row).ceil()
            }
            _ => 1.0,
        };
        rows * self.line_height_px / self.pixels_per_point
    }

    /// One empty row's height in points.
    pub fn row_height(&self) -> f32 {
        self.line_height_px / self.pixels_per_point
    }

    /// Scale from the last [`begin_frame`](Self::begin_frame). One before that.
    pub fn pixels_per_point(&self) -> f32 {
        self.pixels_per_point
    }

    /// Lays out `text` (cached) and returns its height in points.
    pub fn line_height(&mut self, text: &str) -> f32 {
        self.rich_height(RichLine::plain(text))
    }

    pub fn rich_height(&mut self, line: RichLine) -> f32 {
        self.rich_geometry(line).height()
    }

    /// Caret and hit-test geometry of `text`, in points from its top-left.
    pub fn geometry(&mut self, text: &str) -> LineGeometry {
        self.rich_geometry(RichLine::plain(text))
    }

    pub fn rich_geometry(&mut self, line: RichLine) -> LineGeometry {
        let ppp = self.pixels_per_point;
        let line_height_px = self.line_height_px;
        let row_height = self.row_height();
        let text = line.text;
        let text_len = text.len();
        self.cached_line(line);
        let hash = line.key_hash();
        let buffer_line = &self.lines[&hash].line;
        let mut rows: Vec<Row> = Vec::new();
        for run in buffer_line.layout_runs(None, line_height_px) {
            let cells = self.cells(run.glyphs, text);
            let clusters: Vec<ClusterSpan> = run
                .glyphs
                .iter()
                .enumerate()
                .map(|(i, g)| {
                    let (x, w) = cells.as_ref().map_or((g.x, g.w), |c| (c[i].0, c[i].1));
                    ClusterSpan {
                        start: g.start,
                        end: g.end,
                        x: x / ppp,
                        w: w / ppp,
                    }
                })
                .collect();
            let prev_end = rows.last().map_or(0, |r| r.end);
            let start = clusters.iter().map(|c| c.start).min().unwrap_or(prev_end);
            let end = clusters.iter().map(|c| c.end).max().unwrap_or(prev_end);
            let ends_in_space = clusters.last().is_some_and(|c| {
                text.get(c.start..c.end)
                    .is_some_and(|t| !t.is_empty() && t.chars().all(char::is_whitespace))
            });
            rows.push(Row {
                top: run.line_top / ppp,
                height: run.line_height / ppp,
                start,
                end,
                clusters,
                ends_in_space,
            });
        }
        if rows.is_empty() {
            rows.push(Row {
                height: row_height,
                ..Row::default()
            });
        }
        // The last row owns everything to the end of the line.
        if let Some(last) = rows.last_mut() {
            last.end = last.end.max(text_len);
        }
        LineGeometry { rows }
    }

    fn cached_line(&mut self, line: RichLine) -> &mut BufferLine {
        let (frame, config, ppp) = (self.frame, self.config(), self.pixels_per_point);
        // Snap glyphs from monospace fallback fonts (e.g. CJK) to whole cells.
        let mono_width = config.monospace.then_some(self.avg_advance_px);
        let hash = line.key_hash();
        let hit = self.lines.get(&hash).is_some_and(|c| line.matches(&c.key));
        if !hit {
            let scales = self.wide_scales(line);
            let mut buffer_line = self.new_line(line, &scales);
            {
                let mut fonts = self.fonts.borrow_mut();
                layout(
                    &mut buffer_line,
                    &mut fonts.font_system,
                    config,
                    line.wrap_width,
                    ppp,
                    true,
                    mono_width,
                );
                fonts.note_cold_shape();
            }
            let key = LineKey {
                text: line.text.to_owned(),
                runs: line.runs.to_vec(),
                wrap_width: line.wrap_width.map(f32::to_bits),
            };
            let bytes = account(&key, &buffer_line, self.line_height_px);
            if let Some(old) = self.lines.remove(&hash) {
                self.cached_bytes = self.cached_bytes.saturating_sub(old.bytes);
            }
            self.cached_bytes += bytes;
            self.lines.insert(
                hash,
                CachedLine {
                    key,
                    line: buffer_line,
                    last_used: frame,
                    bytes,
                },
            );
        }
        let cached = self.lines.get_mut(&hash).expect("inserted above");
        cached.last_used = frame;
        &mut cached.line
    }

    /// Paints `text` with its top-left corner at `top_left` (points).
    pub fn draw_line(&mut self, out: &mut GlyphMeshes, text: &str, top_left: Pos2, color: Color32) {
        self.draw_rich(out, RichLine::plain(text), top_left, color, &[], &[]);
    }

    /// Like [`draw_line`](Self::draw_line), with byte ranges of `text` drawn
    /// in other colors.
    pub fn draw_line_colored(
        &mut self,
        out: &mut GlyphMeshes,
        text: &str,
        top_left: Pos2,
        color: Color32,
        colors: &[(Range<usize>, Color32)],
    ) {
        self.draw_rich(out, RichLine::plain(text), top_left, color, colors, &[]);
    }

    /// Paints a rich line. `colors` must be sorted and non-overlapping; colors
    /// apply at paint time, so recoloring never re-shapes. Glyphs whose start
    /// lies in `skip` are omitted, so a stand-in gap can be drawn over.
    pub fn draw_rich(
        &mut self,
        out: &mut GlyphMeshes,
        line: RichLine,
        top_left: Pos2,
        color: Color32,
        colors: &[(Range<usize>, Color32)],
        skip: &[Range<usize>],
    ) {
        let ppp = self.pixels_per_point;
        let line_height_px = self.line_height_px;
        let origin = ((top_left.x * ppp).round(), (top_left.y * ppp).round());
        // Lay out first: that may borrow the fonts itself.
        let hash = line.key_hash();
        self.cached_line(line);
        let mut fonts = self.fonts.borrow_mut();
        let Fonts {
            font_system, atlas, ..
        } = &mut *fonts;
        let text = &self.lines[&hash].key.text;
        let buffer_line = &self.lines[&hash].line;
        for run in buffer_line.layout_runs(None, line_height_px) {
            let cells = self.cells(run.glyphs, text);
            for (i, glyph) in run.glyphs.iter().enumerate() {
                if skip
                    .iter()
                    .any(|r| r.start <= glyph.start && glyph.start < r.end)
                {
                    continue;
                }
                let mut placed = glyph.clone();
                if let Some(cells) = &cells {
                    placed.x = cells[i].0 + cells[i].2;
                }
                let physical = placed.physical((origin.0, origin.1 + run.line_y), 1.0);
                let Some(g) = atlas.get(font_system, physical.cache_key) else {
                    continue;
                };
                let min = pos2(
                    (physical.x + g.left) as f32 / ppp,
                    (physical.y - g.top) as f32 / ppp,
                );
                let rect = Rect::from_min_size(min, vec2(g.size[0] as f32, g.size[1] as f32) / ppp);
                let tint = if g.is_color {
                    Color32::WHITE
                } else {
                    // Glyphs come in visual order, so search rather than walk.
                    let i = colors.partition_point(|(r, _)| r.end <= glyph.start);
                    match colors.get(i) {
                        Some((r, c)) if r.start <= glyph.start => *c,
                        _ => color,
                    }
                };
                out.mesh(atlas, g.page).add_rect_with_uv(rect, g.uv, tint);
            }
        }
    }

    /// Uploads new glyphs, paints the meshes and trims the line cache.
    pub fn end_frame(&mut self, out: GlyphMeshes, painter: &Painter) {
        self.fonts.borrow_mut().atlas.upload();
        painter.extend(
            out.meshes
                .into_iter()
                .filter(|m| !m.is_empty())
                .map(Shape::mesh),
        );
        if self.lines.len() > LINE_CACHE_CAPACITY {
            let frame = self.frame;
            let mut kept = 0;
            self.lines.retain(|_, line| {
                if line.last_used == frame {
                    kept += line.bytes;
                    true
                } else {
                    false
                }
            });
            self.cached_bytes = kept;
            self.lines.shrink_to_fit();
        }
    }

    pub fn atlas_stats(&self) -> AtlasStats {
        self.fonts.borrow().atlas.stats()
    }

    pub fn cached_lines(&self) -> usize {
        self.lines.len()
    }

    /// Drops shaped lines and the table that held them. The next paint lays
    /// out what is on screen again. Heights and the scroll anchor live with
    /// the view, not here.
    pub fn release_line_cache(&mut self) {
        self.lines = HashMap::new();
        self.cached_bytes = 0;
    }

    /// Estimated bytes held by the shaped-line cache: both copies of the
    /// source and the shaped glyphs. A trim compares this, and it does not
    /// walk the lines.
    pub fn cached_line_bytes(&self) -> usize {
        self.cached_bytes
    }
}

fn style_at(runs: &[(Range<usize>, FontStyle)], at: usize) -> FontStyle {
    runs.iter()
        .rev()
        .find(|(r, _)| r.start <= at && at < r.end)
        .map_or_else(FontStyle::default, |&(_, style)| style)
}

fn clamp_wide_scale(cell: f32, advance: f32) -> Option<f32> {
    if !(cell.is_finite() && cell > 0.0 && advance.is_finite() && advance > 0.0) {
        return None;
    }
    Some((2.0 * cell / advance).clamp(WIDE_SCALE_MIN, WIDE_SCALE_MAX))
}

fn layout<'a>(
    line: &'a mut BufferLine,
    font_system: &mut FontSystem,
    config: TextConfig,
    wrap_width: Option<f32>,
    pixels_per_point: f32,
    wrap: bool,
    match_mono_width: Option<f32>,
) -> &'a [cosmic_text::LayoutLine] {
    let width = wrap_width
        .or(config.wrap_width)
        .filter(|_| wrap)
        .map(|w| w * pixels_per_point);
    line.layout(
        font_system,
        config.font_size * pixels_per_point,
        width,
        if width.is_some() {
            Wrap::WordOrGlyph
        } else {
            Wrap::None
        },
        Ellipsize::None,
        match_mono_width,
        TAB_WIDTH,
        Hinting::Enabled,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> TextConfig {
        TextConfig {
            monospace: false,
            font_size: 16.0,
            line_height: 26.0,
            wrap_width: Some(600.0),
        }
    }

    #[test]
    fn avg_advance_stays_in_points_below_scale_one() {
        let ctx = egui::Context::default();
        let mut text = TextRenderer::new(&ctx);
        let config = config();
        assert_eq!(text.avg_advance(), 0.0);
        text.begin_frame(config, 1.0);
        let at_one = text.avg_advance();
        text.begin_frame(config, 0.5);
        let at_half = text.avg_advance();
        text.begin_frame(config, 2.0);
        let at_two = text.avg_advance();
        assert!(at_one > 1.0, "{at_one}");
        assert!(
            (at_half - at_one).abs() / at_one < 0.2,
            "scale 0.5 is {at_half}, scale 1 is {at_one}"
        );
        assert!(
            (at_two - at_one).abs() / at_one < 0.2,
            "scale 2 is {at_two}, scale 1 is {at_one}"
        );
        text.begin_frame(config, 0.0);
        let at_zero = text.avg_advance();
        assert!(at_zero.is_finite() && at_zero >= 0.0, "{at_zero}");
    }

    #[test]
    fn clamp_wide_scale_bounds_tiny_and_invalid_advances() {
        assert_eq!(clamp_wide_scale(8.0, 1e-6), Some(WIDE_SCALE_MAX));
        assert_eq!(clamp_wide_scale(8.0, 1e6), Some(WIDE_SCALE_MIN));
        assert_eq!(clamp_wide_scale(8.0, 0.0), None);
        assert_eq!(clamp_wide_scale(8.0, -2.0), None);
        assert_eq!(clamp_wide_scale(8.0, f32::NAN), None);
        assert_eq!(clamp_wide_scale(8.0, f32::INFINITY), None);
        assert_eq!(clamp_wide_scale(0.0, 14.0), None);
        let normal = clamp_wide_scale(8.4, 14.0).expect("valid scale");
        assert!((normal - 1.2).abs() < 1e-5, "{normal}");
    }

    #[test]
    fn wide_scales_early_returns_when_proportional_or_zero_cell() {
        let ctx = egui::Context::default();
        let mut text = TextRenderer::new(&ctx);
        text.begin_frame(config(), 1.0);
        assert!(text.wide_scales(RichLine::plain("中文😀𠀀")).is_empty());
        assert!(text.wide_scale_cache.is_empty());

        let mono = TextConfig {
            monospace: true,
            ..config()
        };
        text.begin_frame(mono, 0.0);
        assert!(text.wide_scales(RichLine::plain("中文😀𠀀")).is_empty());
        assert!(text.wide_scale_cache.is_empty());
    }

    #[test]
    fn wide_chars_preserve_active_run_font_style() {
        let ctx = egui::Context::default();
        let mut text = TextRenderer::new(&ctx);
        let mono = TextConfig {
            monospace: true,
            font_size: 14.0,
            line_height: 20.0,
            wrap_width: None,
        };
        text.begin_frame(mono, 1.0);

        let sample = "ab中文cd";
        let zhong_at = sample.find('中').unwrap();
        let wen_at = sample.find('文').unwrap();

        let plain_line = RichLine::plain(sample);
        let plain_scales = text.wide_scales(plain_line);
        let plain_buf = text.new_line(plain_line, &plain_scales);
        let plain_size = Metrics::from(
            plain_buf
                .attrs_list()
                .get_span(zhong_at)
                .metrics_opt
                .expect("plain wide metrics"),
        )
        .font_size;

        let styled = FontStyle {
            mono: true,
            bold: true,
            italic: true,
            scale: 150,
        };
        let runs = [(0..sample.len(), styled)];
        let rich = RichLine {
            text: sample,
            runs: &runs,
            wrap_width: None,
        };
        let rich_scales = text.wide_scales(rich);
        let rich_buf = text.new_line(rich, &rich_scales);
        for at in [zhong_at, wen_at] {
            let span = rich_buf.attrs_list().get_span(at);
            assert_eq!(span.weight, Weight::BOLD, "bold preserved at {at}");
            assert_eq!(span.style, Style::Italic, "italic preserved at {at}");
            let metrics = Metrics::from(span.metrics_opt.expect("styled wide metrics"));
            assert!(
                (metrics.font_size - plain_size * 1.5).abs() < 0.5,
                "expected ~1.5x font size: got {}, plain was {}",
                metrics.font_size,
                plain_size
            );
            assert_eq!(
                metrics.line_height,
                (mono.line_height * 1.5).round(),
                "line height preserves run scale"
            );
        }
    }

    #[test]
    fn wide_scale_cache_reuses_entries_and_clears_on_invalidation() {
        let ctx = egui::Context::default();
        let mut text = TextRenderer::new(&ctx);
        let mono = TextConfig {
            monospace: true,
            font_size: 14.0,
            line_height: 21.0,
            wrap_width: None,
        };
        text.begin_frame(mono, 1.0);
        text.geometry("中文");
        assert!(
            text.wide_scale_cache
                .contains_key(&('中', FontStyle::default()))
        );
        assert!(
            text.wide_scale_cache
                .contains_key(&('文', FontStyle::default()))
        );
        let cached_count = text.wide_scale_cache.len();
        text.geometry("中a文b中文");
        assert_eq!(text.wide_scale_cache.len(), cached_count);

        text.begin_frame(
            TextConfig {
                font_size: 20.0,
                ..mono
            },
            1.0,
        );
        assert!(text.wide_scale_cache.is_empty());
    }

    #[test]
    fn missing_cjk_fonts_resolve_to_missing_and_lay_out_notdef_cells() {
        use cosmic_text::fontdb;

        // Build a FontSystem with a single Latin-only face copied from the host
        // so this test deterministically exercises the no-CJK / no-emoji path.
        let host = FontSystem::new();
        let mut db = fontdb::Database::new();
        let face_id = host
            .db()
            .faces()
            .find(|face| {
                face.style == fontdb::Style::Normal
                    && face.weight == Weight::NORMAL
                    && face.families.iter().any(|(name, _)| {
                        matches!(
                            name.as_str(),
                            "DejaVu Sans"
                                | "Liberation Sans"
                                | "Noto Sans"
                                | "JetBrainsMono Nerd Font"
                        )
                    })
            })
            .or_else(|| host.db().faces().next())
            .expect("host needs at least one font")
            .id;
        let family_name = host
            .db()
            .face(face_id)
            .unwrap()
            .families
            .first()
            .map(|(n, _)| n.clone())
            .unwrap_or_default();
        let bytes = host
            .db()
            .with_face_data(face_id, |data, _| data.to_vec())
            .expect("read host font bytes");
        db.load_font_data(bytes);
        if !family_name.is_empty() {
            db.set_monospace_family(family_name.clone());
            db.set_sans_serif_family(family_name);
        }

        let ctx = egui::Context::default();
        let fonts =
            Fonts::from_font_system(&ctx, FontSystem::new_with_locale_and_db("en-US".into(), db));

        // Verify FallbackResolver classifies Latin as Primary and CJK/emoji as Missing.
        {
            let mut f = fonts.borrow_mut();
            let Fonts {
                font_system,
                fallback,
                ..
            } = &mut *f;
            assert_eq!(
                fallback.resolve_grapheme(font_system, true, "a"),
                FallbackMatch::Primary
            );
            assert_eq!(
                fallback.resolve_grapheme(font_system, true, "戦"),
                FallbackMatch::Missing
            );
            assert_eq!(
                fallback.resolve_grapheme(font_system, true, "😀"),
                FallbackMatch::Missing
            );
            assert_eq!(
                fallback.resolve_grapheme(font_system, false, "𠀀"),
                FallbackMatch::Missing
            );
        }

        // Monospace layout keeps exact 2-cell widths and `.notdef` glyphs without
        // falling into an all-fonts fallback loop.
        let mut r = TextRenderer::with_fonts(fonts.clone());
        r.begin_frame(
            TextConfig {
                monospace: true,
                font_size: 14.0,
                line_height: 21.0,
                wrap_width: Some(300.0),
            },
            1.0,
        );
        let cell = r.geometry("a").rows[0].clusters[0].w;
        let text = "a戦争😀𠀀b";
        let g = r.geometry(text);
        let clusters: Vec<(&str, f32)> = g
            .rows
            .iter()
            .flat_map(|row| row.clusters.iter())
            .map(|c| (&text[c.start..c.end], (c.w / cell).round()))
            .collect();
        assert_eq!(
            clusters,
            vec![
                ("a", 1.0),
                ("戦", 2.0),
                ("争", 2.0),
                ("😀", 2.0),
                ("𠀀", 2.0),
                ("b", 1.0),
            ]
        );
        let hash = RichLine::plain(text).key_hash();
        let glyphs: Vec<_> = r.lines[&hash]
            .line
            .layout_runs(None, r.line_height_px)
            .flat_map(|run| run.glyphs.iter().cloned())
            .collect();
        for missing_ch in ['戦', '争', '😀', '𠀀'] {
            let at = text.find(missing_ch).unwrap();
            let g = glyphs
                .iter()
                .find(|g| g.start == at)
                .expect("missing char glyph present");
            assert_eq!(g.glyph_id, 0, "{missing_ch:?} should lay out as .notdef");
        }
    }

    #[test]
    fn emoji_sequences_lay_out_and_draw_cleanly() {
        let ctx = egui::Context::default();
        let mut r = TextRenderer::new(&ctx);
        for monospace in [false, true] {
            r.begin_frame(
                TextConfig {
                    monospace,
                    font_size: 15.0,
                    line_height: 22.0,
                    wrap_width: Some(400.0),
                },
                1.0,
            );
            let text = "Hello 👍🏽 🇯🇵 ❤️ ✨ 戦争と平和。";
            let g = r.geometry(text);
            assert_eq!(g.rows.first().unwrap().start, 0);
            assert_eq!(g.rows.last().unwrap().end, text.len());
            let mut meshes = GlyphMeshes::default();
            r.draw_line(&mut meshes, text, Pos2::ZERO, Color32::WHITE);
            assert!(meshes.vertex_count() > 0);
        }
    }
}
