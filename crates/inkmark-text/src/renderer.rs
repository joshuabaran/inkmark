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
use crate::fallback::{
    FallbackMatch, FallbackResolver, MISSING_FAMILY_A, MISSING_FAMILY_B, is_default_ignorable,
};
use crate::geometry::{ClusterSpan, LineGeometry, Row};

const TAB_WIDTH: u16 = 4;
/// Laid-out lines kept between frames before unused ones are dropped.
const LINE_CACHE_CAPACITY: usize = 4096;
/// Estimated bytes kept in the line cache before oldest entries are evicted.
const LINE_CACHE_BYTE_LIMIT: usize = 16 * 1024 * 1024;
/// Bounds on monospace wide-character font scaling so a degenerate fallback
/// glyph advance cannot request an enormous swash rasterization.
const WIDE_SCALE_MIN: f32 = 0.1;
const WIDE_SCALE_MAX: f32 = 4.0;
const WIDE_SCALE_CACHE_LIMIT: usize = 8192;
/// Distinct `Attrs::metadata` value applied to RTL bidi runs so cosmic-text's
/// direction-less `ShapeRunKey` never reuses RTL shaping in LTR runs (or vice
/// versa), even within a mixed-direction line.
const RTL_METADATA: usize = 1;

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

impl TextConfig {
    /// Whether two configs share every field that affects glyph advances and
    /// line metrics (everything except `wrap_width`). Exhaustive destructuring
    /// ensures new fields are explicitly classified.
    fn same_metrics(&self, other: &Self) -> bool {
        let Self {
            monospace,
            font_size,
            line_height,
            wrap_width: _,
        } = self;
        *monospace == other.monospace
            && *font_size == other.font_size
            && *line_height == other.line_height
    }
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

    fn trim_run_cache(&mut self) {
        self.font_system.shape_run_cache.trim(1);
        self.shapes_since_trim = 0;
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
        let pixels_per_point = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
            pixels_per_point
        } else {
            1.0
        };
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
        let metrics_changed = self.config.is_none_or(|prev| !prev.same_metrics(&config))
            || self.pixels_per_point != pixels_per_point
            || self.font_generation != generation;
        self.font_generation = generation;
        self.config = Some(config);
        self.pixels_per_point = pixels_per_point;
        self.line_height_px = (config.line_height * pixels_per_point).round().max(1.0);
        // Drop the table, not only its entries, so a font change does not
        // keep the buckets from thousands of old lines.
        self.lines = HashMap::new();
        self.cached_bytes = 0;
        if metrics_changed {
            self.wide_scale_cache.clear();
            self.avg_advance_px = self.measure_avg_advance();
        }
        true
    }

    fn config(&self) -> TextConfig {
        self.config.expect("begin_frame not called")
    }

    fn is_mono_style(&self, style: FontStyle) -> bool {
        style.mono || self.config().monospace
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
                (config.font_size * scale * ppp).max(1.0),
                (config.line_height * scale * ppp).round().max(1.0),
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

        let rtl_bytes = has_rtl_bidi(line.text).then(|| compute_rtl_bytes(line.text));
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
            rtl: bool,
        }

        #[derive(PartialEq, Eq)]
        struct PendingMissingRtlKey {
            style: FontStyle,
            mono: bool,
            scale_bits: Option<u32>,
        }

        let build_span_attrs =
            |style: FontStyle, scale_bits: Option<u32>, rtl: bool| -> Attrs<'static> {
                let mut span_attrs = self.attrs(style);
                if let Some(bits) = scale_bits {
                    let scale = f32::from_bits(bits);
                    let style_scale = f32::from(style.scale) / 100.0;
                    span_attrs = span_attrs.metrics(Metrics::new(
                        (config.font_size * style_scale * ppp * scale).max(1.0),
                        (config.line_height * style_scale * ppp).round().max(1.0),
                    ));
                }
                if rtl {
                    span_attrs = span_attrs.metadata(RTL_METADATA);
                }
                span_attrs
            };

        let flush_pending =
            |attrs: &mut AttrsList, pending: &mut Option<(Range<usize>, PendingKey)>| {
                let Some((range, key)) = pending.take() else {
                    return;
                };
                let mut span_attrs = build_span_attrs(key.style, key.scale_bits, key.rtl);
                if let Some(fam) = &key.family {
                    span_attrs = span_attrs.family(Family::Name(fam));
                }
                attrs.add_span(range, &span_attrs);
            };

        let flush_missing_rtl = |attrs: &mut AttrsList,
                                 pending: &mut Option<(Range<usize>, PendingMissingRtlKey)>,
                                 font_system: &mut FontSystem,
                                 fallback: &mut FallbackResolver| {
            let Some((range, key)) = pending.take() else {
                return;
            };
            let span_attrs = build_span_attrs(key.style, key.scale_bits, true)
                .family(Family::Name(MISSING_FAMILY_A));
            fallback.seed_missing_run(
                font_system,
                key.mono,
                &line.text[range.clone()],
                true,
                &default_attrs,
                &span_attrs,
            );
            attrs.add_span(range, &span_attrs);
        };

        let mut wide_idx = 0usize;
        let mut missing_toggle = false;
        let mut prev_family: Option<Arc<str>> = None;
        let mut pending: Option<(Range<usize>, PendingKey)> = None;
        let mut pending_missing_rtl: Option<(Range<usize>, PendingMissingRtlKey)> = None;

        for (at, egc) in line.text.grapheme_indices(true) {
            let end = at + egc.len();
            while wide_idx < wide.len() && wide[wide_idx].0 < at {
                wide_idx += 1;
            }
            let wide_scale = wide
                .get(wide_idx)
                .filter(|&&(w_at, _)| w_at == at)
                .map(|&(_, s)| s);
            let rtl = rtl_bytes
                .as_ref()
                .is_some_and(|flags| flags.get(at).copied().unwrap_or(false));

            if egc.is_ascii() && wide_scale.is_none() && !rtl {
                flush_pending(&mut attrs, &mut pending);
                flush_missing_rtl(&mut attrs, &mut pending_missing_rtl, font_system, fallback);
                if !egc.chars().all(char::is_whitespace) {
                    prev_family = None;
                }
                continue;
            }

            let style = style_at(line.runs, at);
            let mono = self.is_mono_style(style);
            let fb = if egc.is_ascii() {
                FallbackMatch::Primary
            } else {
                fallback.resolve_grapheme_with_prev(font_system, mono, egc, prev_family.as_ref())
            };

            match fb {
                FallbackMatch::Primary if wide_scale.is_none() && !rtl => {
                    flush_pending(&mut attrs, &mut pending);
                    flush_missing_rtl(&mut attrs, &mut pending_missing_rtl, font_system, fallback);
                    if let Some(first) = egc.chars().next()
                        && !first.is_whitespace()
                        && !is_default_ignorable(first)
                    {
                        prev_family = None;
                    }
                }
                FallbackMatch::Primary | FallbackMatch::Family(_) => {
                    flush_missing_rtl(&mut attrs, &mut pending_missing_rtl, font_system, fallback);
                    let family = match fb {
                        FallbackMatch::Family(fam) => {
                            prev_family = Some(Arc::clone(&fam));
                            Some(fam)
                        }
                        _ => {
                            if let Some(first) = egc.chars().next()
                                && !first.is_whitespace()
                                && !is_default_ignorable(first)
                            {
                                prev_family = None;
                            }
                            None
                        }
                    };
                    let key = PendingKey {
                        style,
                        family,
                        scale_bits: wide_scale.map(f32::to_bits),
                        rtl,
                    };
                    match &mut pending {
                        Some((range, prev_key)) if range.end == at && *prev_key == key => {
                            range.end = end;
                        }
                        _ => {
                            flush_pending(&mut attrs, &mut pending);
                            pending = Some((at..end, key));
                        }
                    }
                }
                FallbackMatch::Missing => {
                    flush_pending(&mut attrs, &mut pending);
                    prev_family = None;
                    let is_rtl_word_char =
                        rtl && egc.chars().next().is_some_and(char::is_alphanumeric);
                    if is_rtl_word_char {
                        let key = PendingMissingRtlKey {
                            style,
                            mono,
                            scale_bits: wide_scale.map(f32::to_bits),
                        };
                        match &mut pending_missing_rtl {
                            Some((range, prev_key)) if range.end == at && *prev_key == key => {
                                range.end = end;
                            }
                            _ => {
                                flush_missing_rtl(
                                    &mut attrs,
                                    &mut pending_missing_rtl,
                                    font_system,
                                    fallback,
                                );
                                pending_missing_rtl = Some((at..end, key));
                            }
                        }
                    } else {
                        flush_missing_rtl(
                            &mut attrs,
                            &mut pending_missing_rtl,
                            font_system,
                            fallback,
                        );
                        missing_toggle = !missing_toggle;
                        let sentinel = if missing_toggle {
                            MISSING_FAMILY_A
                        } else {
                            MISSING_FAMILY_B
                        };
                        let span_attrs = build_span_attrs(style, wide_scale.map(f32::to_bits), rtl)
                            .family(Family::Name(sentinel));
                        fallback.seed_missing_run(
                            font_system,
                            mono,
                            egc,
                            rtl,
                            &default_attrs,
                            &span_attrs,
                        );
                        attrs.add_span(at..end, &span_attrs);
                    }
                }
            }
        }
        flush_pending(&mut attrs, &mut pending);
        flush_missing_rtl(&mut attrs, &mut pending_missing_rtl, font_system, fallback);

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
        for (at, egc) in line.text.grapheme_indices(true) {
            let Some(c) = egc.chars().next() else {
                continue;
            };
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
        let w = {
            let mut fonts = self.fonts.borrow_mut();
            let laid = layout(
                &mut probe,
                &mut fonts.font_system,
                config,
                None,
                ppp,
                false,
                None,
            );
            let max_w = laid
                .iter()
                .flat_map(|l| l.glyphs.iter())
                .map(|g| g.w)
                .fold(0.0f32, f32::max);
            fonts.note_cold_shape();
            max_w
        };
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
        let mut fonts = self.fonts.borrow_mut();
        let width = layout(
            &mut line,
            &mut fonts.font_system,
            config,
            None,
            ppp,
            false,
            None,
        )
        .iter()
        .map(|l| l.w)
        .sum::<f32>();
        fonts.note_cold_shape();
        width / SAMPLE.chars().count() as f32
    }

    /// Height of a line in points, guessed from its length without shaping.
    pub fn estimate_height(&self, char_count: usize) -> f32 {
        let rows = match self.config().wrap_width {
            Some(width) if char_count > 0 && width.is_finite() && self.avg_advance_px > 0.0 => {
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
            let mut clusters: Vec<ClusterSpan> = Vec::with_capacity(run.glyphs.len());
            for (i, g) in run.glyphs.iter().enumerate() {
                let (x, w) = cells.as_ref().map_or((g.x, g.w), |c| (c[i].0, c[i].1));
                let (x, w) = (x / ppp, w / ppp);
                if let Some(prev) = clusters
                    .last_mut()
                    .filter(|p| p.start == g.start && p.end == g.end)
                {
                    let min_x = prev.x.min(x);
                    let max_x = (prev.x + prev.w).max(x + w);
                    prev.x = min_x;
                    prev.w = max_x - min_x;
                } else {
                    clusters.push(ClusterSpan {
                        start: g.start,
                        end: g.end,
                        x,
                        w,
                    });
                }
            }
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
                debug_assert!(self.cached_bytes >= old.bytes);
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
        if self.lines.len() > LINE_CACHE_CAPACITY || self.cached_bytes > LINE_CACHE_BYTE_LIMIT {
            self.trim_line_cache();
        }
    }

    fn trim_line_cache(&mut self) {
        let frame = self.frame;
        let target_lines = LINE_CACHE_CAPACITY * 3 / 4;
        let target_bytes = LINE_CACHE_BYTE_LIMIT * 3 / 4;

        let mut candidates: Vec<(u64, u64)> = self
            .lines
            .iter()
            .filter(|(_, line)| line.last_used < frame)
            .map(|(&hash, line)| (line.last_used, hash))
            .collect();
        candidates.sort_unstable_by_key(|&(last_used, _)| last_used);

        for (_, hash) in candidates {
            if self.lines.len() <= target_lines && self.cached_bytes <= target_bytes {
                break;
            }
            if let Some(removed) = self.lines.remove(&hash) {
                debug_assert!(self.cached_bytes >= removed.bytes);
                self.cached_bytes = self.cached_bytes.saturating_sub(removed.bytes);
            }
        }
        if self.lines.capacity() > LINE_CACHE_CAPACITY * 2 {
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
        self.fonts.borrow_mut().trim_run_cache();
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

/// Fast check for any strong RTL character or RTL bidi control, avoiding
/// `BidiInfo` work on LTR-only lines (ASCII, Latin, CJK, emoji).
fn has_rtl_bidi(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x0590..=0x08FF
                | 0x200F
                | 0x202B
                | 0x202E
                | 0x2067
                | 0xFB1D..=0xFDFF
                | 0xFE70..=0xFEFF
                | 0x10800..=0x10FFF
                | 0x1E800..=0x1EFFF
        )
    })
}

/// Per-byte `span_rtl` flags matching `cosmic_text::ShapeLine::build`
/// (`unicode_bidi::BidiInfo` plus UAX #9 L1 whitespace level adjustment).
fn compute_rtl_bytes(text: &str) -> Vec<bool> {
    use unicode_bidi::BidiClass::{B, BN, FSI, LRE, LRI, LRO, PDF, PDI, RLE, RLI, RLO, S, WS};

    let bidi = unicode_bidi::BidiInfo::new(text, None);
    let mut rtl = vec![false; text.len()];
    for para_info in &bidi.paragraphs {
        let mut levels = bidi.levels.clone();
        let line_classes = &bidi.original_classes[..];
        let mut reset_from: Option<usize> = Some(0);
        let mut reset_to: Option<usize> = None;
        for (i, c) in text.char_indices() {
            match line_classes[i] {
                RLE | LRE | RLO | LRO | PDF | BN => {}
                B | S => {
                    reset_to = Some(i + c.len_utf8());
                    if reset_from.is_none() {
                        reset_from = Some(i);
                    }
                }
                WS | FSI | LRI | RLI | PDI => {
                    if reset_from.is_none() {
                        reset_from = Some(i);
                    }
                }
                _ => {
                    reset_from = None;
                }
            }
            if let (Some(from), Some(to)) = (reset_from, reset_to) {
                for level in &mut levels[from..to] {
                    *level = para_info.level;
                }
                reset_from = None;
                reset_to = None;
            }
        }
        if let Some(from) = reset_from {
            for level in &mut levels[from..] {
                *level = para_info.level;
            }
        }
        for i in para_info.range.clone() {
            rtl[i] = levels[i].is_rtl();
        }
    }
    rtl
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
        (config.font_size * pixels_per_point).max(1.0),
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
        text.begin_frame(mono, 1.0);
        text.avg_advance_px = 0.0;
        assert!(text.wide_scales(RichLine::plain("中文😀𠀀")).is_empty());
        assert!(text.wide_scale_cache.is_empty());
    }

    /// Builds a deterministic single-face Latin-only `FontSystem` copied from
    /// the host so tests can reliably exercise missing-CJK/emoji/RTL paths on
    /// any machine regardless of installed fonts.
    fn latin_only_fonts(ctx: &egui::Context) -> SharedFonts {
        use cosmic_text::fontdb;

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
        Fonts::from_font_system(ctx, FontSystem::new_with_locale_and_db("en-US".into(), db))
    }

    #[test]
    fn wide_chars_preserve_active_run_font_style() {
        let ctx = egui::Context::default();
        let mono = TextConfig {
            monospace: true,
            font_size: 14.0,
            line_height: 20.0,
            wrap_width: None,
        };
        let sample = "ab中文cd";
        let zhong_at = sample.find('中').unwrap();
        let wen_at = sample.find('文').unwrap();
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

        // Run against both a fixed Latin-only DB (as on CI) and the host DB.
        for fonts in [latin_only_fonts(&ctx), Fonts::shared(&ctx)] {
            let mut text = TextRenderer::with_fonts(fonts);
            text.begin_frame(mono, 1.0);
            let cell = text.avg_advance_px;
            let rich_scales = text.wide_scales(rich);
            let mut rich_buf = text.new_line(rich, &rich_scales);
            for at in [zhong_at, wen_at] {
                let span = rich_buf.attrs_list().get_span(at);
                assert_eq!(span.weight, Weight::BOLD, "bold preserved at {at}");
                assert_eq!(span.style, Style::Italic, "italic preserved at {at}");
                let metrics = Metrics::from(span.metrics_opt.expect("styled wide metrics"));
                assert_eq!(
                    metrics.line_height,
                    (mono.line_height * 1.5).round(),
                    "line height preserves run scale"
                );
            }
            let laid = layout(
                &mut rich_buf,
                &mut text.fonts.borrow_mut().font_system,
                mono,
                None,
                1.0,
                false,
                None,
            );
            let target_w = 2.0 * cell * 1.5;
            for at in [zhong_at, wen_at] {
                let g = laid
                    .iter()
                    .flat_map(|l| l.glyphs.iter())
                    .find(|g| g.start == at)
                    .expect("wide glyph present");
                // Allow up to 2 px for integer-pixel hinting in both the probe
                // and final layout, while still catching a clobbered 100% scale.
                assert!(
                    (g.w - target_w).abs() <= 2.0 && g.w > 2.0 * cell * 1.2,
                    "expected laid-out advance ≈ {target_w}, got {}",
                    g.w
                );
            }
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

        // Multi-codepoint wide emoji clusters only probe the lead char, not the
        // trailing skin-tone modifier skipped by `new_line`.
        text.geometry("👍🏽");
        assert!(
            text.wide_scale_cache
                .contains_key(&('👍', FontStyle::default()))
        );
        assert!(
            !text
                .wide_scale_cache
                .contains_key(&('🏽', FontStyle::default()))
        );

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
    fn wrap_only_change_preserves_metrics_and_wide_scale_cache() {
        let ctx = egui::Context::default();
        let mut text = TextRenderer::new(&ctx);
        let base = TextConfig {
            monospace: true,
            font_size: 14.0,
            line_height: 21.0,
            wrap_width: Some(400.0),
        };
        assert!(text.begin_frame(base, 1.0));
        let avg = text.avg_advance();
        text.geometry("中文");
        assert!(!text.wide_scale_cache.is_empty());

        // Wrap-width-only change keeps avg_advance and wide_scale_cache.
        assert!(text.begin_frame(
            TextConfig {
                wrap_width: Some(300.0),
                ..base
            },
            1.0
        ));
        assert_eq!(text.avg_advance(), avg);
        assert!(!text.wide_scale_cache.is_empty());

        // Changing monospace, line_height, font_size, or pixels_per_point clears wide_scale_cache.
        for (cfg, ppp) in [
            (
                TextConfig {
                    monospace: false,
                    ..base
                },
                1.0,
            ),
            (
                TextConfig {
                    line_height: 24.0,
                    ..base
                },
                1.0,
            ),
            (
                TextConfig {
                    font_size: 18.0,
                    ..base
                },
                1.0,
            ),
            (base, 2.0),
        ] {
            text.begin_frame(base, 1.0);
            text.geometry("中文");
            assert!(!text.wide_scale_cache.is_empty());
            assert!(text.begin_frame(cfg, ppp));
            assert!(text.wide_scale_cache.is_empty());
        }
    }

    #[test]
    fn missing_cjk_fonts_resolve_to_missing_and_lay_out_notdef_cells() {
        let ctx = egui::Context::default();
        let fonts = latin_only_fonts(&ctx);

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
    fn missing_seed_entries_are_actually_consumed_by_layout() {
        use cosmic_text::{AttrsOwned, ShapeRunKey};

        let ctx = egui::Context::default();
        let fonts = latin_only_fonts(&ctx);
        let mut r = TextRenderer::with_fonts(fonts.clone());
        let sans = TextConfig {
            monospace: false,
            font_size: 16.0,
            line_height: 24.0,
            wrap_width: None,
        };
        r.begin_frame(sans, 1.0);

        // Adjacent missing LTR graphemes must split into separate runs and hit
        // their pre-seeded `shape_run_cache` entries (fails if `seed_missing_run`
        // or the sentinel toggle is removed, or if cosmic-text's key format drifts).
        let text = "𠀀𠀁";
        let mut buf = r.new_line(RichLine::plain(text), &[]);
        let defaults = AttrsOwned::new(&buf.attrs_list().defaults());
        const MARKER_ADVANCE: f32 = 7.75;
        for (at, ch) in text.char_indices() {
            let mut tmp = [0u8; 4];
            let s = ch.encode_utf8(&mut tmp);
            let span = AttrsOwned::new(&buf.attrs_list().get_span(at));
            let key = ShapeRunKey {
                text: s.to_owned(),
                default_attrs: defaults.clone(),
                attrs_spans: vec![(0..s.len(), span)],
            };
            let mut f = fonts.borrow_mut();
            let cached = f
                .font_system
                .shape_run_cache
                .get(&key)
                .cloned()
                .expect("seed entry must exist in shape_run_cache");
            let mut marked = cached;
            for g in &mut marked {
                g.x_advance = MARKER_ADVANCE;
            }
            f.font_system.shape_run_cache.insert(key, marked);
        }

        let laid = layout(
            &mut buf,
            &mut fonts.borrow_mut().font_system,
            sans,
            None,
            1.0,
            false,
            None,
        );
        let glyphs: Vec<_> = laid.iter().flat_map(|l| l.glyphs.iter()).collect();
        assert_eq!(glyphs.len(), 2);
        for g in glyphs {
            assert!(
                (g.w - MARKER_ADVANCE * sans.font_size).abs() < 0.5,
                "layout did not consume seeded shape_run_cache entry: got w={}, expected {}",
                g.w,
                MARKER_ADVANCE * sans.font_size
            );
        }
    }

    #[test]
    fn rtl_line_does_not_poison_ltr_arrows_or_brackets_in_shape_run_cache() {
        let ctx = egui::Context::default();
        let sans = TextConfig {
            monospace: false,
            font_size: 16.0,
            line_height: 24.0,
            wrap_width: None,
        };

        let glyph_sig = |r: &mut TextRenderer, text: &str| -> Vec<(usize, usize, u16)> {
            r.geometry(text);
            let hash = RichLine::plain(text).key_hash();
            r.lines[&hash]
                .line
                .layout_runs(None, r.line_height_px)
                .flat_map(|run| run.glyphs.iter().map(|g| (g.start, g.end, g.glyph_id)))
                .collect()
        };

        let mut fresh = TextRenderer::new(&ctx);
        fresh.begin_frame(sans, 1.0);
        let fresh_arrow = glyph_sig(&mut fresh, "a -->");
        let fresh_parens = glyph_sig(&mut fresh, "a ()");

        let mut shared = TextRenderer::new(&ctx);
        shared.begin_frame(sans, 1.0);
        // Shape RTL lines containing the exact same neutral runs first.
        shared.geometry("שלום -->");
        shared.geometry("שלום ()");
        assert_eq!(
            glyph_sig(&mut shared, "a -->"),
            fresh_arrow,
            "RTL '-->' must not mirror LTR '-->'"
        );
        assert_eq!(
            glyph_sig(&mut shared, "a ()"),
            fresh_parens,
            "RTL '()' must not reverse LTR '()' clusters"
        );

        // Mixed-direction single line containing both an RTL '-->' and an LTR
        // '-->' (between 'a' and 'b'): visual left-to-right glyphs of the LTR
        // arrow must be `'-' '-' '>'` (not mirrored `'<'`).
        let mixed = "שלום --> a --> b";
        shared.geometry(mixed);
        let second_start = mixed.rfind("-->").unwrap();
        let hash = RichLine::plain(mixed).key_hash();
        let mut mixed_second: Vec<(f32, u16)> = shared.lines[&hash]
            .line
            .layout_runs(None, shared.line_height_px)
            .flat_map(|run| run.glyphs.iter())
            .filter(|g| g.start >= second_start && g.start < second_start + 3)
            .map(|g| (g.x, g.glyph_id))
            .collect();
        mixed_second.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mixed_second_gids: Vec<u16> = mixed_second.into_iter().map(|(_, gid)| gid).collect();
        let fresh_arrow_tail: Vec<u16> = fresh_arrow
            .iter()
            .filter(|(s, _, _)| *s >= 2)
            .map(|(_, _, gid)| *gid)
            .collect();
        assert_eq!(
            mixed_second_gids, fresh_arrow_tail,
            "LTR '-->' on a mixed-direction line must not be mirrored"
        );
    }

    #[test]
    fn missing_rtl_word_lays_out_right_to_left() {
        let ctx = egui::Context::default();
        let fonts = latin_only_fonts(&ctx);
        let mut r = TextRenderer::with_fonts(fonts);
        r.begin_frame(
            TextConfig {
                monospace: false,
                font_size: 16.0,
                line_height: 24.0,
                wrap_width: None,
            },
            1.0,
        );

        for (line, word_start) in [("مرحبا", 0usize), ("hello مرحبا world", "hello ".len())]
        {
            let word = "مرحبا";
            let last_start = word_start + word.char_indices().last().unwrap().0;
            let g = r.geometry(line);
            let clusters = &g.rows[0].clusters;
            let first = clusters
                .iter()
                .find(|c| c.start == word_start)
                .expect("first logical RTL letter");
            let last = clusters
                .iter()
                .find(|c| c.start == last_start)
                .expect("last logical RTL letter");
            assert!(
                first.x > last.x,
                "{line:?}: expected first logical RTL letter at x={} right of last at x={}",
                first.x,
                last.x
            );
        }
    }

    #[test]
    fn default_ignorables_stay_primary_and_zero_width() {
        let ctx = egui::Context::default();
        let sans = TextConfig {
            monospace: false,
            font_size: 16.0,
            line_height: 24.0,
            wrap_width: None,
        };
        for fonts in [latin_only_fonts(&ctx), Fonts::shared(&ctx)] {
            {
                let mut f = fonts.borrow_mut();
                let Fonts {
                    font_system,
                    fallback,
                    ..
                } = &mut *f;
                for ignorable in [
                    "\u{2060}",
                    "\u{2061}",
                    "\u{2066}",
                    "\u{2069}",
                    "\u{FEFF}",
                    "\u{180E}",
                    "\u{E0001}",
                    "a\u{034F}",
                ] {
                    assert_eq!(
                        fallback.resolve_grapheme(font_system, true, ignorable),
                        FallbackMatch::Primary,
                        "mono ignorable {ignorable:?} must stay Primary"
                    );
                    assert_eq!(
                        fallback.resolve_grapheme(font_system, false, ignorable),
                        FallbackMatch::Primary,
                        "sans ignorable {ignorable:?} must stay Primary"
                    );
                }
            }

            let mut r = TextRenderer::with_fonts(fonts.clone());
            r.begin_frame(sans, 1.0);
            let base_w = r.geometry("ab").caret_x(0, 2);
            for sample in [
                "a\u{2060}b",
                "a\u{2061}b",
                "a\u{2066}b\u{2069}",
                "a\u{FEFF}b",
                "a\u{E0001}b",
                "a\u{034F}b",
            ] {
                let w = r.geometry(sample).caret_x(0, sample.len());
                assert!(
                    (w - base_w).abs() < 0.5,
                    "ignorable in {sample:?} changed width from {base_w} to {w}"
                );
            }
            // U+180E (Mongolian Vowel Separator) must stay Primary and match
            // raw cosmic-text shaping rather than being seeded as a tofu box.
            let mvs = "a\u{180E}b";
            let got_w = r.geometry(mvs).caret_x(0, mvs.len());
            let mut raw = BufferLine::new(
                mvs,
                LineEnding::None,
                AttrsList::new(&r.attrs(FontStyle::default())),
                Shaping::Advanced,
            );
            let raw_w = layout(
                &mut raw,
                &mut fonts.borrow_mut().font_system,
                sans,
                None,
                1.0,
                false,
                None,
            )
            .iter()
            .map(|l| l.w)
            .sum::<f32>();
            assert!(
                (got_w - raw_w).abs() < 0.5,
                "U+180E width {got_w} diverged from raw cosmic-text {raw_w}"
            );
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

    #[test]
    fn monospace_pane_keeps_monospace_family_for_styled_runs() {
        let ctx = egui::Context::default();
        let mut r = TextRenderer::new(&ctx);
        r.begin_frame(
            TextConfig {
                monospace: true,
                ..config()
            },
            1.0,
        );
        for style in [
            FontStyle {
                bold: true,
                ..FontStyle::default()
            },
            FontStyle {
                italic: true,
                ..FontStyle::default()
            },
            FontStyle {
                scale: 150,
                ..FontStyle::default()
            },
        ] {
            assert_eq!(r.attrs(style).family, Family::Monospace);
        }
    }

    #[test]
    fn degenerate_scale_and_zero_advance_stay_finite() {
        let ctx = egui::Context::default();
        let mut r = TextRenderer::new(&ctx);
        for bad_ppp in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            r.begin_frame(config(), bad_ppp);
            assert!(r.row_height().is_finite() && r.row_height() > 0.0);
            assert!(r.estimate_height(100).is_finite() && r.estimate_height(100) > 0.0);
            let g = r.geometry("hello");
            assert!(g.height().is_finite() && g.height() > 0.0);
            let mut meshes = GlyphMeshes::default();
            r.draw_line(&mut meshes, "hello", Pos2::ZERO, Color32::WHITE);
        }
        // Zero avg_advance_px must not divide by zero in estimate_height.
        r.avg_advance_px = 0.0;
        let est = r.estimate_height(100);
        assert!(est.is_finite() && est > 0.0, "est={est}");
        // Zero scale run must not pass 0.0 line height to Metrics::new.
        let zero_scale = FontStyle {
            scale: 0,
            ..FontStyle::default()
        };
        let g = r.rich_geometry(RichLine {
            text: "hello",
            runs: &[(0..5, zero_scale)],
            wrap_width: None,
        });
        assert!(g.height().is_finite() && g.height() > 0.0);
    }

    #[test]
    fn combining_mark_merges_into_single_cluster_for_hit_testing() {
        let ctx = egui::Context::default();
        let mut r = TextRenderer::new(&ctx);
        let text = "e\u{0301}x";
        let mark_end = "e\u{0301}".len();
        for monospace in [false, true] {
            r.begin_frame(
                TextConfig {
                    monospace,
                    ..config()
                },
                1.0,
            );
            let g = r.geometry(text);
            let row = &g.rows[0];
            let matching: Vec<_> = row
                .clusters
                .iter()
                .filter(|c| c.start == 0 && c.end == mark_end)
                .collect();
            assert_eq!(
                matching.len(),
                1,
                "monospace={monospace}: expected one merged cluster, got {:?}",
                row.clusters
            );
            let c = matching[0];
            // Clicking the right half of `é` must land after the cluster, not before.
            let right_half_x = c.x + c.w * 0.75;
            assert_eq!(
                g.hit_row(0, right_half_x),
                mark_end,
                "monospace={monospace}: click at {right_half_x} in {c:?}"
            );
        }
    }

    fn test_painter(ctx: &egui::Context) -> Painter {
        Painter::new(
            ctx.clone(),
            egui::LayerId::new(egui::Order::Background, egui::Id::unique("test")),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 600.0)),
        )
    }

    fn assert_cached_bytes_exact(r: &TextRenderer) {
        let sum: usize = r.lines.values().map(|line| line.bytes).sum();
        assert_eq!(r.cached_line_bytes(), sum);
    }

    #[test]
    fn end_frame_evicts_oldest_lines_when_byte_limit_exceeded() {
        let ctx = egui::Context::default();
        let mut r = TextRenderer::new(&ctx);
        let cfg = config();
        let painter = test_painter(&ctx);
        let pad = "word ".repeat(2000);
        let target_bytes = LINE_CACHE_BYTE_LIMIT * 3 / 4;
        let mut lines = Vec::new();

        // Fill 8 lines on frames 1..=8 (still below the 16 MiB byte limit).
        for i in 0..8usize {
            r.begin_frame(cfg, 1.0);
            let text = format!("{i:04} {pad}");
            let _ = r.geometry(&text);
            r.end_frame(GlyphMeshes::default(), &painter);
            lines.push(text);
        }
        assert_eq!(r.cached_lines(), 8);
        assert!(r.cached_line_bytes() <= LINE_CACHE_BYTE_LIMIT);

        // Re-touch lines[0] on frame 9 so its last_used is newer than lines[1..8]
        // (separates true LRU from FIFO insertion order).
        r.begin_frame(cfg, 1.0);
        let _ = r.geometry(&lines[0]);
        r.end_frame(GlyphMeshes::default(), &painter);
        assert_eq!(r.cached_lines(), 8);

        // Keep adding one large line per frame until the first byte-limit trim fires.
        let mut trimmed = false;
        for i in 8..30usize {
            let before = r.cached_lines();
            r.begin_frame(cfg, 1.0);
            let text = format!("{i:04} {pad}");
            let _ = r.geometry(&text);
            r.end_frame(GlyphMeshes::default(), &painter);
            lines.push(text);
            assert_cached_bytes_exact(&r);
            if r.cached_lines() <= before {
                trimmed = true;
                break;
            }
        }
        assert!(trimmed, "byte-limit trim should have fired");
        assert!(r.cached_lines() < LINE_CACHE_CAPACITY);
        assert!(
            r.cached_line_bytes() <= target_bytes,
            "cached_bytes={} exceeded hysteresis target={target_bytes}",
            r.cached_line_bytes()
        );
        // Re-touched lines[0] must survive while newer-inserted but untouched lines[1] is evicted.
        assert!(r.lines.contains_key(&RichLine::plain(&lines[0]).key_hash()));
        assert!(!r.lines.contains_key(&RichLine::plain(&lines[1]).key_hash()));
        assert!(
            r.lines
                .contains_key(&RichLine::plain(lines.last().unwrap()).key_hash())
        );

        // Hysteresis: the very next frame adds a line without triggering another trim.
        let after_trim_lines = r.cached_lines();
        r.begin_frame(cfg, 1.0);
        let next = format!("9999 {pad}");
        let _ = r.geometry(&next);
        r.end_frame(GlyphMeshes::default(), &painter);
        assert_eq!(r.cached_lines(), after_trim_lines + 1);
        assert_cached_bytes_exact(&r);
    }

    #[test]
    fn end_frame_lru_keeps_recent_lines_past_count_capacity() {
        let ctx = egui::Context::default();
        let mut r = TextRenderer::new(&ctx);
        let cfg = config();
        let painter = test_painter(&ctx);
        let target_lines = LINE_CACHE_CAPACITY * 3 / 4;

        r.begin_frame(cfg, 1.0);
        let oldest = "oldest-frame-1";
        let _ = r.geometry(oldest);
        r.end_frame(GlyphMeshes::default(), &painter);

        r.begin_frame(cfg, 1.0);
        for i in 1..LINE_CACHE_CAPACITY {
            let text = format!("a{i}");
            let _ = r.geometry(&text);
        }
        r.end_frame(GlyphMeshes::default(), &painter);
        assert_eq!(r.cached_lines(), LINE_CACHE_CAPACITY);

        // Frame 3: re-touch a1..=a10 and add one new line to cross LINE_CACHE_CAPACITY.
        r.begin_frame(cfg, 1.0);
        for i in 1..=10 {
            let text = format!("a{i}");
            let _ = r.geometry(&text);
        }
        let recent = "recent-frame-3";
        let _ = r.geometry(recent);
        r.end_frame(GlyphMeshes::default(), &painter);

        // Trim drops to target_lines: oldest is gone, all frame-3 lines survive, and
        // most frame-2 lines survive (proving LRU + 75% retention, not full flush).
        assert_eq!(r.cached_lines(), target_lines);
        assert!(!r.lines.contains_key(&RichLine::plain(oldest).key_hash()));
        assert!(r.lines.contains_key(&RichLine::plain(recent).key_hash()));
        for i in 1..=10 {
            let text = format!("a{i}");
            assert!(r.lines.contains_key(&RichLine::plain(&text).key_hash()));
        }
        let surviving_frame2 = (11..LINE_CACHE_CAPACITY)
            .filter(|i| {
                r.lines
                    .contains_key(&RichLine::plain(&format!("a{i}")).key_hash())
            })
            .count();
        assert_eq!(surviving_frame2, target_lines - 11);
        assert_cached_bytes_exact(&r);

        // Hysteresis: frame 4 adds one line without triggering another trim.
        r.begin_frame(cfg, 1.0);
        let newest = "newest-frame-4";
        let _ = r.geometry(newest);
        r.end_frame(GlyphMeshes::default(), &painter);
        assert_eq!(r.cached_lines(), target_lines + 1);
        assert!(r.lines.contains_key(&RichLine::plain(newest).key_hash()));
        assert_cached_bytes_exact(&r);
    }

    #[test]
    fn end_frame_preserves_current_frame_when_frame_exceeds_byte_limit() {
        let ctx = egui::Context::default();
        let mut r = TextRenderer::new(&ctx);
        let cfg = config();
        let painter = test_painter(&ctx);
        let pad = "word ".repeat(2000);

        r.begin_frame(cfg, 1.0);
        let older = "older-frame-1";
        let _ = r.geometry(older);
        r.end_frame(GlyphMeshes::default(), &painter);

        // Single frame whose own lines exceed LINE_CACHE_BYTE_LIMIT.
        r.begin_frame(cfg, 1.0);
        let mut current = Vec::new();
        while r.cached_line_bytes() <= LINE_CACHE_BYTE_LIMIT {
            let text = format!("big-{:03} {pad}", current.len());
            let _ = r.geometry(&text);
            current.push(text);
        }
        r.end_frame(GlyphMeshes::default(), &painter);

        assert!(!r.lines.contains_key(&RichLine::plain(older).key_hash()));
        assert_eq!(r.cached_lines(), current.len());
        for text in &current {
            assert!(r.lines.contains_key(&RichLine::plain(text).key_hash()));
        }
        assert_cached_bytes_exact(&r);

        // Repeating the same oversized frame stays bounded to the same set of lines.
        let steady_bytes = r.cached_line_bytes();
        r.begin_frame(cfg, 1.0);
        for text in &current {
            let _ = r.geometry(text);
        }
        r.end_frame(GlyphMeshes::default(), &painter);
        assert_eq!(r.cached_lines(), current.len());
        assert_eq!(r.cached_line_bytes(), steady_bytes);
        assert_cached_bytes_exact(&r);
    }

    #[test]
    fn cached_bytes_matches_sum_across_inserts_replacements_trims_and_reset() {
        let ctx = egui::Context::default();
        let mut r = TextRenderer::new(&ctx);
        let cfg = config();
        let painter = test_painter(&ctx);

        r.begin_frame(cfg, 1.0);
        let _ = r.geometry("first line");
        let _ = r.geometry("second line");
        assert_cached_bytes_exact(&r);

        // Exercise the hash-collision replacement branch in cached_line.
        let target_text = "replacement line with more text";
        let target_hash = RichLine::plain(target_text).key_hash();
        let dummy = r.lines.values().next().unwrap();
        let dummy_bytes = dummy.bytes;
        let colliding = CachedLine {
            key: LineKey {
                text: "colliding key".to_owned(),
                runs: Vec::new(),
                wrap_width: None,
            },
            line: dummy.line.clone(),
            last_used: r.frame,
            bytes: dummy_bytes,
        };
        r.lines.insert(target_hash, colliding);
        r.cached_bytes += dummy_bytes;
        assert_cached_bytes_exact(&r);

        let _ = r.geometry(target_text);
        assert_eq!(r.lines[&target_hash].key.text, target_text);
        assert_cached_bytes_exact(&r);
        r.end_frame(GlyphMeshes::default(), &painter);

        // Config change in begin_frame resets map and byte counter together.
        let bigger = TextConfig {
            font_size: cfg.font_size + 4.0,
            ..cfg
        };
        r.begin_frame(bigger, 1.0);
        assert_eq!(r.cached_lines(), 0);
        assert_eq!(r.cached_line_bytes(), 0);
        assert_cached_bytes_exact(&r);

        let _ = r.geometry("after reset");
        assert_cached_bytes_exact(&r);
        r.release_line_cache();
        assert_eq!(r.cached_lines(), 0);
        assert_eq!(r.cached_line_bytes(), 0);
        assert_cached_bytes_exact(&r);
    }
}
