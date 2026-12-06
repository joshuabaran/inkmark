//! Raster formulas for the live pane. The source is never rewritten: a
//! stand-in gap is sized to the drawing, and the drawing is painted over it.
//! A formula that does not parse is reported back so the layout can show
//! the bytes instead.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use egui::{Color32, ColorImage, Context, Rect, TextureHandle, TextureOptions, Vec2, pos2, vec2};
use inkmark_text::{FontStyle, LineGeometry, RichLine, TextRenderer};
use latex_rust::{Color, Dim, MathFont, SvgOptions, latex_to_svg};

use crate::live_layout::{LeafLayout, Segment};

/// Inline formulas sit in the text row. Display formulas take a taller row.
const INLINE_OF_ROW: f32 = 0.9;
const DISPLAY_ROWS: f32 = 2.2;
pub(crate) const MAX_SIDE: u32 = 4096;
/// Maximum LaTeX source length rasterized on the UI thread. Longer formulas
/// fall back to showing their raw source rather than stalling layout.
pub(crate) const MAX_TEX_BYTES: usize = 2 * 1024;
/// Maximum SVG payload size passed to `usvg`.
const MAX_SVG_BYTES: usize = 4 * 1024 * 1024;
/// Maximum pixel count for a single rasterized formula (~16 MiB RGBA).
const MAX_RASTER_PIXELS: u64 = 4_000_000;
/// Total resident RGBA byte budget across cached formula bitmaps/textures.
const MATH_BYTE_BUDGET: usize = 32 * 1024 * 1024;
/// Hard cap on cached entries (applied independently to ready slots and failed keys).
const MAX_CACHED_SLOTS: usize = 512;

const _: () = assert!(MAX_RASTER_PIXELS * 4 <= MATH_BYTE_BUDGET as u64);

/// What the gap is sized against. The same values must be used to paint.
#[derive(Clone, Copy)]
pub(crate) struct Paint {
    pub wrap: f32,
    pub color: Color32,
    pub row: f32,
    pub ppp: f32,
    pub max_side: u32,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    tex: String,
    display: bool,
    rgba: [u8; 4],
    target_px: u32,
    max_px: u32,
    max_side: u32,
}

struct Slot {
    size: Vec2,
    image: Option<ColorImage>,
    texture: Option<TextureHandle>,
}

struct Stored {
    /// Frame that last laid this formula out or painted it.
    used: u64,
    /// Monotonic access sequence for LRU eviction within the byte/slot budget.
    last_used: u64,
    /// Resident RGBA bytes accounted against `MathCache::budget`.
    bytes: usize,
    slot: Slot,
}

struct FailedEntry {
    used: u64,
    last_used: u64,
}

#[derive(Clone, Copy)]
struct CachedMAdvance {
    font: Option<FontStyle>,
    row_bits: u32,
    ppp_bits: u32,
    advance: f32,
}

pub(crate) struct MathCache {
    slots: HashMap<Key, Stored>,
    /// Failed or panicking formulas remembered by `(tex, display)` only so
    /// resize, zoom, or theme changes never re-run failing/panicking inputs.
    failed: HashMap<(String, bool), FailedEntry>,
    bytes: usize,
    budget: usize,
    max_slots: usize,
    /// Bumped from the live pane once per frame. Zero until then, so a
    /// headless layout keeps what it rasterized.
    frame: u64,
    clock: u64,
    m_advances: Vec<CachedMAdvance>,
}

impl Default for MathCache {
    fn default() -> Self {
        Self {
            slots: HashMap::new(),
            failed: HashMap::new(),
            bytes: 0,
            budget: MATH_BYTE_BUDGET,
            max_slots: MAX_CACHED_SLOTS,
            frame: 0,
            clock: 0,
            m_advances: Vec::new(),
        }
    }
}

impl MathCache {
    /// Drops drawings the previous frame did not lay out or paint. A resize
    /// or a theme change would otherwise keep a texture for every width.
    pub(crate) fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        self.m_advances.clear();
        let previous = self.frame - 1;
        let bytes = &mut self.bytes;
        self.slots.retain(|_, slot| {
            let keep = slot.used >= previous;
            if !keep {
                *bytes = bytes.saturating_sub(slot.bytes);
            }
            keep
        });
        self.failed.retain(|_, entry| entry.used >= previous);
    }

    /// Widen each formula's stand-in to its drawing. Returns the source
    /// ranges that did not parse; those layouts should be built again with
    /// the bytes showing. Ranges only grow across calls.
    pub(crate) fn fit(
        &mut self,
        text: &mut TextRenderer,
        layout: &mut LeafLayout,
        paint: &Paint,
    ) -> Vec<std::ops::Range<usize>> {
        let mut failed = Vec::new();
        for seg in &mut layout.segments {
            let mut plan = Vec::new();
            for (i, math) in seg.maths.iter().enumerate() {
                let font = font_at(seg, math.display.start);
                match self.prepare(&math.tex, math.display_style, paint) {
                    Some(size) => {
                        let adv = self.m_advance(text, font, paint);
                        let n = columns(text, font, adv, size.x, paint.wrap);
                        plan.push((i, n));
                    }
                    None => failed.push(math.source.clone()),
                }
            }
            widen_all(seg, &plan);
        }
        failed
    }

    fn m_advance(
        &mut self,
        text: &mut TextRenderer,
        font: Option<FontStyle>,
        paint: &Paint,
    ) -> f32 {
        let row_bits = paint.row.to_bits();
        let ppp_bits = paint.ppp.to_bits();
        if let Some(entry) = self
            .m_advances
            .iter()
            .find(|e| e.font == font && e.row_bits == row_bits && e.ppp_bits == ppp_bits)
        {
            return entry.advance;
        }
        let g = shape(text, "M", font, None);
        let advance = g.caret_x(0, 1);
        self.m_advances.push(CachedMAdvance {
            font,
            row_bits,
            ppp_bits,
            advance,
        });
        advance
    }

    /// Point size of a formula already prepared for `paint`, if it parsed.
    pub(crate) fn size(&self, tex: &str, display: bool, paint: &Paint) -> Option<Vec2> {
        if tex.len() > MAX_TEX_BYTES {
            return None;
        }
        Some(self.slots.get(&key(tex, display, paint))?.slot.size)
    }

    /// The formula's texture, uploaded on first use.
    pub(crate) fn texture(
        &mut self,
        ctx: &Context,
        tex: &str,
        display: bool,
        paint: &Paint,
    ) -> Option<(TextureHandle, Vec2)> {
        if tex.len() > MAX_TEX_BYTES {
            return None;
        }
        let key = key(tex, display, paint);
        self.clock = self.clock.wrapping_add(1);
        let stored = self.slots.get_mut(&key)?;
        stored.used = self.frame;
        stored.last_used = self.clock;
        if stored.slot.texture.is_none() {
            let image = stored.slot.image.take()?;
            stored.slot.texture = Some(ctx.load_texture(
                format!("inkmark-math-{}-{}", key.target_px, key.max_px),
                image,
                TextureOptions::LINEAR,
            ));
        }
        Some((stored.slot.texture.clone()?, stored.slot.size))
    }

    fn prepare(&mut self, tex: &str, display: bool, paint: &Paint) -> Option<Vec2> {
        self.prepare_with(tex, display, paint, raster)
    }

    fn prepare_with<F>(
        &mut self,
        tex: &str,
        display: bool,
        paint: &Paint,
        render: F,
    ) -> Option<Vec2>
    where
        F: FnOnce(&str, bool, &Paint) -> Option<(ColorImage, Vec2)>,
    {
        if tex.len() > MAX_TEX_BYTES {
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        if !self.failed.is_empty()
            && let Some(entry) = self.failed.get_mut(&(tex.to_owned(), display))
        {
            entry.used = self.frame;
            entry.last_used = self.clock;
            return None;
        }
        let key = key(tex, display, paint);
        if let Some(stored) = self.slots.get_mut(&key) {
            stored.used = self.frame;
            stored.last_used = self.clock;
            return Some(stored.slot.size);
        }
        if self.budget == 0 || self.max_slots == 0 || !self.make_room(1) {
            return None;
        }
        let Some((image, size)) = run_guarded(|| render(tex, display, paint)) else {
            self.record_failed(key.tex, display);
            return None;
        };
        let entry_bytes = image
            .width()
            .saturating_mul(image.height())
            .saturating_mul(4);
        if entry_bytes > self.budget {
            // Larger than the entire cache budget on its own: cache the
            // failure so it is not rasterized again every frame.
            self.record_failed(key.tex, display);
            return None;
        }
        if !self.make_room(entry_bytes) {
            // Current-frame entries fill the budget; fall back to raw source
            // for this formula instead of evicting already-visible formulas.
            return None;
        }
        self.bytes = self.bytes.saturating_add(entry_bytes);
        self.slots.insert(
            key,
            Stored {
                used: self.frame,
                last_used: self.clock,
                bytes: entry_bytes,
                slot: Slot {
                    size,
                    image: Some(image),
                    texture: None,
                },
            },
        );
        Some(size)
    }

    /// Evicts entries from earlier frames (or any entry in headless `frame == 0`
    /// mode) until `needed` bytes and one slot are available. Never evicts
    /// entries already used in the current frame (`used == self.frame`).
    fn make_room(&mut self, needed: usize) -> bool {
        while self.bytes.saturating_add(needed) > self.budget || self.slots.len() >= self.max_slots
        {
            let victim = self
                .slots
                .iter()
                .filter(|(_, s)| self.frame == 0 || s.used < self.frame)
                .min_by_key(|(_, s)| s.last_used)
                .map(|(k, _)| k.clone());
            let Some(victim) = victim else {
                return false;
            };
            if let Some(removed) = self.slots.remove(&victim) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
        }
        true
    }

    fn record_failed(&mut self, tex: String, display: bool) {
        if self.max_slots == 0 {
            return;
        }
        while self.failed.len() >= self.max_slots {
            let victim = self
                .failed
                .iter()
                .min_by_key(|(_, f)| {
                    (
                        u8::from(self.frame > 0 && f.used == self.frame),
                        f.last_used,
                    )
                })
                .map(|(k, _)| k.clone());
            let Some(victim) = victim else {
                break;
            };
            self.failed.remove(&victim);
        }
        self.failed.insert(
            (tex, display),
            FailedEntry {
                used: self.frame,
                last_used: self.clock,
            },
        );
    }

    #[cfg(test)]
    fn stored(&self) -> usize {
        self.slots.len()
    }

    #[cfg(test)]
    fn failed_count(&self) -> usize {
        self.failed.len()
    }

    #[cfg(test)]
    fn resident_bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(test)]
    fn set_limits(&mut self, budget: usize, max_slots: usize) {
        self.budget = budget;
        self.max_slots = max_slots;
    }
}

fn finite_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() { v } else { fallback }
}

fn side_cap(paint: &Paint) -> u32 {
    if paint.max_side == 0 {
        MAX_SIDE
    } else {
        paint.max_side.min(MAX_SIDE)
    }
}

fn key(tex: &str, display: bool, paint: &Paint) -> Key {
    let row = finite_or(paint.row, 16.0).max(1.0);
    let wrap = finite_or(paint.wrap, 400.0).max(1.0);
    let ppp = finite_or(paint.ppp, 1.0).max(0.01);
    let cap = side_cap(paint);
    let target_pt = if display {
        row * DISPLAY_ROWS
    } else {
        row * INLINE_OF_ROW
    };
    Key {
        tex: tex.to_owned(),
        display,
        rgba: paint.color.to_array(),
        target_px: (target_pt * ppp).round().clamp(1.0, cap as f32) as u32,
        max_px: (wrap * ppp).round().clamp(1.0, cap as f32) as u32,
        max_side: cap,
    }
}

fn run_guarded<T>(f: impl FnOnce() -> Option<T>) -> Option<T> {
    crate::catch_decoder_panic(f).ok().flatten()
}

fn font() -> Option<&'static MathFont> {
    static FONT: OnceLock<Option<MathFont>> = OnceLock::new();
    FONT.get_or_init(|| MathFont::stix_two_math().ok()).as_ref()
}

fn formula_svg(tex: &str, display: bool, color: Color32, font_pt: i64) -> Option<String> {
    let font = font()?;
    let options = SvgOptions {
        font_size_pt: Dim::from_i64(font_pt.max(1)),
        color: Color::rgb(color.r(), color.g(), color.b()),
        display,
    };
    latex_to_svg(tex, font, &options).ok()
}

fn raster(tex: &str, display: bool, paint: &Paint) -> Option<(ColorImage, Vec2)> {
    if tex.len() > MAX_TEX_BYTES {
        return None;
    }
    let spec = key(tex, display, paint);
    let ppp = finite_or(paint.ppp, 1.0).max(0.01);
    let target_pt = spec.target_px as f32 / ppp;
    let font_pt = target_pt.round().max(8.0) as i64;
    let color = paint.color;
    let image = run_guarded(|| {
        let svg = formula_svg(tex, display, color, font_pt)?;
        if svg.len() > MAX_SVG_BYTES {
            return None;
        }
        raster_svg(svg.as_bytes(), spec.target_px, spec.max_px, spec.max_side)
    })?;
    let size = vec2(image.width() as f32 / ppp, image.height() as f32 / ppp);
    Some((image, size))
}

fn raster_svg(data: &[u8], target_h: u32, max_w: u32, max_side: u32) -> Option<ColorImage> {
    use resvg::{tiny_skia, usvg};

    if data.len() > MAX_SVG_BYTES {
        return None;
    }
    let options = usvg::Options {
        fontdb: Arc::new(usvg::fontdb::Database::new()),
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    let tree = usvg::Tree::from_data(data, &options).ok()?;
    let size = tree.size();
    if !size.width().is_finite()
        || !size.height().is_finite()
        || size.width() <= 0.0
        || size.height() <= 0.0
    {
        return None;
    }
    let cap = max_side.clamp(1, MAX_SIDE) as f32;
    let max_w = (max_w.max(1) as f32).min(cap);
    let mut scale = (target_h.max(1) as f32).min(cap) / size.height();
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let mut w = (size.width() * scale).ceil().max(1.0);
    if w > max_w {
        scale *= max_w / w;
        w = max_w;
    }
    let mut h = (size.height() * scale).ceil().max(1.0);
    if w > cap || h > cap {
        let k = cap / w.max(h);
        scale *= k;
        w = (size.width() * scale).ceil().clamp(1.0, cap);
        h = (size.height() * scale).ceil().clamp(1.0, cap);
    }
    let pixels = (w as u64).saturating_mul(h as u64);
    if pixels > MAX_RASTER_PIXELS {
        let k = (MAX_RASTER_PIXELS as f64 / pixels as f64).sqrt() as f32;
        scale *= k;
        w = (size.width() * scale).floor().clamp(1.0, cap);
        h = (size.height() * scale).floor().clamp(1.0, cap);
    }
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let (w, h) = (w as u32, h as u32);
    if w == 0 || h == 0 || (w as u64).saturating_mul(h as u64) > MAX_RASTER_PIXELS {
        return None;
    }
    let mut pixmap = tiny_skia::Pixmap::new(w, h)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some(ColorImage::from_rgba_premultiplied(
        [w as usize, h as usize],
        pixmap.data(),
    ))
}

fn font_at(seg: &Segment, at: usize) -> Option<FontStyle> {
    seg.runs
        .iter()
        .find(|(r, _)| r.start <= at && at < r.end)
        .map(|(_, font)| *font)
}

const MS_BUF: [u8; 256] = [b'M'; 256];
const MS: &str = match std::str::from_utf8(&MS_BUF) {
    Ok(s) => s,
    Err(_) => unreachable!(),
};

fn push_ms(out: &mut String, n: usize) {
    if n <= MS.len() {
        out.push_str(&MS[..n]);
    } else {
        out.extend(std::iter::repeat_n('M', n));
    }
}

fn columns(
    text: &mut TextRenderer,
    font: Option<FontStyle>,
    adv: f32,
    width: f32,
    wrap: f32,
) -> usize {
    let adv = adv.max(0.5);
    let fit = (wrap / adv).floor().max(1.0) as usize;
    let mut n = (width / adv).ceil().max(1.0) as usize;
    n = n.min(fit).max(1);
    // `M` does not break against `M`, so a run no wider than the wrap stays
    // on one line. Hinting can still land a hair over; drop a column then.
    while n > 1 && !one_line(text, font, n, wrap) {
        n -= 1;
    }
    n
}

fn one_line(text: &mut TextRenderer, font: Option<FontStyle>, n: usize, wrap: f32) -> bool {
    let owned;
    let sample = if n <= MS.len() {
        &MS[..n]
    } else {
        owned = "M".repeat(n);
        &owned
    };
    let g = shape(text, sample, font, Some(wrap));
    let width = g
        .rows
        .first()
        .and_then(|r| r.clusters.last().map(|c| c.x + c.w))
        .unwrap_or(0.0);
    g.rows.len() == 1 && width <= wrap + 0.5
}

fn shape(
    text: &mut TextRenderer,
    sample: &str,
    font: Option<FontStyle>,
    wrap: Option<f32>,
) -> LineGeometry {
    let runs = font
        .map(|font| vec![(0..sample.len(), font)])
        .unwrap_or_default();
    text.rich_geometry(RichLine {
        text: sample,
        runs: &runs,
        wrap_width: wrap,
    })
}

fn widen_all(seg: &mut Segment, plan: &[(usize, usize)]) {
    if plan.is_empty() {
        return;
    }
    let mut starts = Vec::with_capacity(plan.len());
    let mut cum_shifts = Vec::with_capacity(plan.len() + 1);
    cum_shifts.push(0isize);
    let mut total_shift: isize = 0;
    let mut any_shift = false;
    for &(i, n) in plan {
        let display = &seg.maths[i].display;
        let shift = n as isize - (display.end - display.start) as isize;
        if shift != 0 {
            any_shift = true;
        }
        total_shift += shift;
        starts.push(display.start);
        cum_shifts.push(total_shift);
    }

    let new_len = (seg.text.len() as isize + total_shift).max(0) as usize;
    let mut new_text = String::with_capacity(new_len);
    let mut cursor = 0;
    for &(i, n) in plan {
        let display = &seg.maths[i].display;
        new_text.push_str(&seg.text[cursor..display.start]);
        push_ms(&mut new_text, n);
        cursor = display.end;
    }
    new_text.push_str(&seg.text[cursor..]);
    seg.text = new_text;

    if !any_shift {
        return;
    }
    let map_pos = |pos: usize| -> usize {
        let idx = starts.partition_point(|&at| at < pos);
        (pos as isize + cum_shifts[idx]) as usize
    };
    let map_range = |range: &mut std::ops::Range<usize>| {
        range.start = map_pos(range.start);
        range.end = map_pos(range.end);
    };
    for math in &mut seg.maths {
        map_range(&mut math.display);
    }
    for piece in &mut seg.pieces {
        map_range(&mut piece.display);
    }
    for (range, _) in &mut seg.runs {
        map_range(range);
    }
    for (range, _) in &mut seg.colors {
        map_range(range);
    }
    for range in &mut seg.strikes {
        map_range(range);
    }
}

/// Where to paint a formula: centered in the stand-in clusters.
pub(crate) fn formula_rect(
    geo: &LineGeometry,
    display: std::ops::Range<usize>,
    size: Vec2,
) -> Option<Rect> {
    let mut union: Option<Rect> = None;
    for row in &geo.rows {
        for cluster in &row.clusters {
            if cluster.end > display.start && cluster.start < display.end {
                let rect =
                    Rect::from_min_size(pos2(cluster.x, row.top), vec2(cluster.w, row.height));
                union = Some(union.map_or(rect, |u| u.union(rect)));
            }
        }
    }
    let union = union?;
    let w = size.x.min(union.width()).max(1.0);
    let h = size.y.min(union.height()).max(1.0);
    Some(Rect::from_center_size(union.center(), vec2(w, h)))
}

/// Where a pointer on a typeset formula lands. The left half is the
/// formula's first byte, so a click there shows the source. The right half
/// is the byte after it, so a drag or a shift-click can cover the formula.
pub(crate) fn formula_hit(seg: &Segment, geo: &LineGeometry, at: Vec2, d: usize) -> Option<usize> {
    let hit_row = geo
        .rows
        .iter()
        .position(|r| at.y < r.top + r.height)
        .unwrap_or(geo.rows.len().saturating_sub(1));
    let row = geo.rows.get(hit_row)?;
    for math in &seg.maths {
        let mut union: Option<Rect> = None;
        let mut on_ink = false;
        for cluster in &row.clusters {
            if cluster.end <= math.display.start || cluster.start >= math.display.end {
                continue;
            }
            let rect = Rect::from_min_size(pos2(cluster.x, row.top), vec2(cluster.w, row.height));
            union = Some(union.map_or(rect, |u| u.union(rect)));
            if at.x >= cluster.x && at.x < cluster.x + cluster.w {
                on_ink = true;
            }
        }
        let Some(union) = union else {
            continue;
        };
        let in_gap = math.display.start <= d && d < math.display.end;
        if !in_gap && !on_ink {
            continue;
        }
        let on_the_right = at.x >= union.center().x;
        return Some(if on_the_right {
            math.source.end
        } else {
            math.source.start
        });
    }
    None
}

/// Grow a display-math row to the drawing and center that drawing.
pub(crate) fn raise_display(geo: &mut LineGeometry, size: Vec2, wrap: f32) {
    let extra = size.y - geo.height();
    if extra > 0.0
        && let Some(last) = geo.rows.last_mut()
    {
        last.height += extra;
    }
    if let Some(row) = geo.rows.first_mut() {
        let used = row.clusters.last().map(|c| c.x + c.w).unwrap_or(0.0);
        let dx = ((wrap - used) * 0.5).max(0.0);
        if dx > 0.0 {
            for cluster in &mut row.clusters {
                cluster.x += dx;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fraction_rasterizes_in_the_text_color_and_bad_latex_does_not() {
        let svg = formula_svg("x", false, Color32::from_rgb(10, 20, 30), 16).expect("x");
        assert!(svg.contains("#0a141e"), "{svg}");
        let paint = Paint {
            wrap: 400.0,
            color: Color32::BLACK,
            row: 26.0,
            ppp: 1.0,
            max_side: MAX_SIDE,
        };
        let (image, size) = raster(r"\frac{1}{2}", true, &paint).expect("fraction");
        assert!(image.width() > 1 && image.height() > 1);
        assert!(size.x > 1.0 && size.y > 1.0);
        assert!(image.pixels.iter().any(|p| p.a() > 0));
        assert!(raster(r"\frac{", false, &paint).is_none());
    }

    #[test]
    fn a_pointer_on_the_right_half_lands_after_the_formula() {
        use inkmark_text::{ClusterSpan, Row};

        use crate::live_layout::{MathAtom, Segment};

        let seg = Segment {
            maths: vec![MathAtom {
                display: 0..3,
                source: 10..20,
                tex: "x".to_owned(),
                display_style: false,
            }],
            ..Segment::default()
        };
        let geo = LineGeometry {
            rows: vec![Row {
                top: 0.0,
                height: 10.0,
                start: 0,
                end: 3,
                clusters: vec![ClusterSpan {
                    start: 0,
                    end: 3,
                    x: 0.0,
                    w: 30.0,
                }],
                ends_in_space: false,
            }],
        };
        assert_eq!(formula_hit(&seg, &geo, vec2(5.0, 5.0), 1), Some(10));
        assert_eq!(formula_hit(&seg, &geo, vec2(20.0, 5.0), 2), Some(20));
        // The right half of the last cluster reports the gap's end byte.
        assert_eq!(formula_hit(&seg, &geo, vec2(24.0, 5.0), 3), Some(20));
    }

    #[test]
    fn formula_hit_ignores_clicks_on_other_wrapped_rows() {
        // CRO-219: clicking another visual row at the same x as an inline
        // formula must not hijack the caret into that formula.
        use inkmark_text::{ClusterSpan, Row};

        use crate::live_layout::{MathAtom, Segment};

        let seg = Segment {
            maths: vec![
                MathAtom {
                    display: 3..6,
                    source: 10..20,
                    tex: "x".to_owned(),
                    display_style: false,
                },
                MathAtom {
                    display: 9..12,
                    source: 30..40,
                    tex: "y".to_owned(),
                    display_style: false,
                },
            ],
            ..Segment::default()
        };
        let geo = LineGeometry {
            rows: vec![
                Row {
                    top: 0.0,
                    height: 20.0,
                    start: 0,
                    end: 9,
                    clusters: vec![
                        ClusterSpan {
                            start: 0,
                            end: 3,
                            x: 0.0,
                            w: 30.0,
                        },
                        ClusterSpan {
                            start: 3,
                            end: 6,
                            x: 30.0,
                            w: 30.0,
                        },
                        ClusterSpan {
                            start: 6,
                            end: 9,
                            x: 60.0,
                            w: 30.0,
                        },
                    ],
                    ends_in_space: false,
                },
                Row {
                    top: 20.0,
                    height: 20.0,
                    start: 9,
                    end: 15,
                    clusters: vec![
                        ClusterSpan {
                            start: 9,
                            end: 12,
                            x: 0.0,
                            w: 30.0,
                        },
                        ClusterSpan {
                            start: 12,
                            end: 15,
                            x: 30.0,
                            w: 30.0,
                        },
                    ],
                    ends_in_space: false,
                },
            ],
        };
        // Row 1 below the first formula (x = 40..50, y = 30) must NOT hit it.
        assert_eq!(formula_hit(&seg, &geo, vec2(40.0, 30.0), 13), None);
        // Row 0 above the second formula (x = 15, y = 10) must NOT hit it.
        assert_eq!(formula_hit(&seg, &geo, vec2(15.0, 10.0), 1), None);
        // Clicking past the right end of Row 0 returns d == 9 (start of Row 1's
        // formula) with upstream = true: must NOT hijack onto Row 1's formula.
        assert_eq!(formula_hit(&seg, &geo, vec2(120.0, 10.0), 9), None);
        // Clicking directly on each formula on its own row still hits it.
        assert_eq!(formula_hit(&seg, &geo, vec2(35.0, 10.0), 4), Some(10));
        assert_eq!(formula_hit(&seg, &geo, vec2(55.0, 10.0), 6), Some(20));
        assert_eq!(formula_hit(&seg, &geo, vec2(5.0, 30.0), 10), Some(30));
        assert_eq!(formula_hit(&seg, &geo, vec2(25.0, 30.0), 12), Some(40));
    }

    #[test]
    fn oversized_tex_and_svg_are_rejected_without_caching() {
        // CRO-202: formulas exceeding MAX_TEX_BYTES must be refused before
        // running latex-rust or storing the huge string as a cache key.
        let paint = Paint {
            wrap: 400.0,
            color: Color32::BLACK,
            row: 20.0,
            ppp: 1.0,
            max_side: MAX_SIDE,
        };
        let huge_tex = "x+".repeat(MAX_TEX_BYTES / 2 + 10);
        assert!(huge_tex.len() > MAX_TEX_BYTES);
        let mut cache = MathCache::default();
        assert!(cache.prepare(&huge_tex, false, &paint).is_none());
        assert_eq!(
            cache.stored(),
            0,
            "oversized formula must not allocate a cache slot"
        );
        assert!(raster(&huge_tex, true, &paint).is_none());

        // Oversized SVG payload must be rejected before usvg parsing.
        let huge_svg = vec![b' '; MAX_SVG_BYTES + 1];
        assert!(raster_svg(&huge_svg, 64, 400, MAX_SIDE).is_none());
    }

    #[test]
    fn raster_svg_clamps_to_max_side_and_pixel_budget() {
        // CRO-202: respect GPU max_texture_side and cap single-formula pixels.
        let square_svg =
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="4000" height="4000"><rect width="4000" height="4000" fill="#000"/></svg>"##;
        let clamped = raster_svg(square_svg, 4000, 4000, 512).expect("clamped to 512");
        assert!(clamped.width() <= 512 && clamped.height() <= 512);

        let capped = raster_svg(square_svg, 4096, 4096, MAX_SIDE).expect("capped by pixels");
        assert!(capped.width() <= MAX_SIDE as usize && capped.height() <= MAX_SIDE as usize);
        assert!(
            (capped.width() as u64) * (capped.height() as u64) <= MAX_RASTER_PIXELS,
            "single formula raster exceeded MAX_RASTER_PIXELS: {}x{}",
            capped.width(),
            capped.height()
        );
    }

    #[test]
    fn panicking_rasterizer_is_caught_and_cached_as_failed() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let paint = Paint {
            wrap: 400.0,
            color: Color32::BLACK,
            row: 20.0,
            ppp: 1.0,
            max_side: MAX_SIDE,
        };
        let resized = Paint {
            wrap: 240.0,
            color: Color32::WHITE,
            row: 24.0,
            ppp: 2.0,
            max_side: MAX_SIDE,
        };
        let calls = AtomicUsize::new(0);
        let saw_guard = AtomicBool::new(false);
        let mut cache = MathCache::default();
        assert!(!crate::is_catching_panic());
        assert!(
            cache
                .prepare_with("boom", false, &paint, |_, _, _| {
                    saw_guard.store(crate::is_catching_panic(), Ordering::Relaxed);
                    calls.fetch_add(1, Ordering::Relaxed);
                    panic!("simulated decoder panic");
                })
                .is_none()
        );
        assert!(
            saw_guard.load(Ordering::Relaxed),
            "panic hook guard must be active inside catch_decoder_panic"
        );
        assert!(
            !crate::is_catching_panic(),
            "panic hook guard must reset after unwinding"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Failure is keyed by (tex, display) only, so resize/zoom/theme
        // changes must not re-invoke the panicking rasterizer.
        for p in [&paint, &resized] {
            assert!(
                cache
                    .prepare_with("boom", false, p, |_, _, _| {
                        calls.fetch_add(1, Ordering::Relaxed);
                        panic!("must not be called twice");
                    })
                    .is_none()
            );
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn math_cache_enforces_byte_and_slot_budgets() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let paint = Paint {
            wrap: 400.0,
            color: Color32::BLACK,
            row: 20.0,
            ppp: 1.0,
            max_side: MAX_SIDE,
        };
        let fake_image = |w: usize, h: usize| {
            (
                ColorImage::filled([w, h], Color32::WHITE),
                vec2(w as f32, h as f32),
            )
        };

        // Each 10×10 RGBA image is 400 bytes; budget 900 fits 2, not 3.
        let mut cache = MathCache::default();
        cache.set_limits(900, 10);
        cache.begin_frame();
        assert!(
            cache
                .prepare_with("a", false, &paint, |_, _, _| Some(fake_image(10, 10)))
                .is_some()
        );
        assert!(
            cache
                .prepare_with("b", false, &paint, |_, _, _| Some(fake_image(10, 10)))
                .is_some()
        );
        assert_eq!(cache.resident_bytes(), 800);
        assert_eq!(cache.stored(), 2);

        // Same frame: `c` exceeds remaining budget, so it must fall back to
        // source WITHOUT evicting `a` or `b` mid-frame.
        assert!(
            cache
                .prepare_with("c", false, &paint, |_, _, _| Some(fake_image(10, 10)))
                .is_none()
        );
        assert_eq!(cache.resident_bytes(), 800);
        assert_eq!(cache.stored(), 2);
        assert!(cache.size("a", false, &paint).is_some());
        assert!(cache.size("b", false, &paint).is_some());

        // Next frame: keep `b` alive while `a` stays on the prior frame; now
        // `c` can evict prior-frame `a` and render normally.
        cache.begin_frame();
        assert!(
            cache
                .prepare_with("b", false, &paint, |_, _, _| panic!("should hit cache"))
                .is_some()
        );
        assert!(
            cache
                .prepare_with("c", false, &paint, |_, _, _| Some(fake_image(10, 10)))
                .is_some()
        );
        assert_eq!(cache.resident_bytes(), 800);
        assert_eq!(cache.stored(), 2);
        assert!(cache.size("a", false, &paint).is_none());
        assert!(cache.size("b", false, &paint).is_some());
        assert!(cache.size("c", false, &paint).is_some());

        // A single formula larger than the entire budget is refused AND cached
        // as failed so it is not rasterized again every frame.
        let giant_calls = AtomicUsize::new(0);
        assert!(
            cache
                .prepare_with("giant", false, &paint, |_, _, _| {
                    giant_calls.fetch_add(1, Ordering::Relaxed);
                    Some(fake_image(50, 50))
                })
                .is_none()
        );
        assert!(
            cache
                .prepare_with("giant", false, &paint, |_, _, _| {
                    giant_calls.fetch_add(1, Ordering::Relaxed);
                    Some(fake_image(50, 50))
                })
                .is_none()
        );
        assert_eq!(giant_calls.load(Ordering::Relaxed), 1);
        assert!(cache.resident_bytes() <= 900);

        // `begin_frame()` reclaims aged entries and updates resident_bytes().
        cache.begin_frame();
        cache.begin_frame();
        assert_eq!(cache.stored(), 0);
        assert_eq!(cache.failed_count(), 0);
        assert_eq!(cache.resident_bytes(), 0);

        // Slot cap bounds both same-frame ready slots (skipping render) and failed keys.
        cache.set_limits(10_000, 2);
        cache.begin_frame();
        assert!(
            cache
                .prepare_with("s1", false, &paint, |_, _, _| Some(fake_image(2, 2)))
                .is_some()
        );
        assert!(
            cache
                .prepare_with("s2", false, &paint, |_, _, _| Some(fake_image(2, 2)))
                .is_some()
        );
        assert!(
            cache
                .prepare_with("s3", false, &paint, |_, _, _| {
                    panic!("slot-capped same-frame overflow must skip rasterization")
                })
                .is_none()
        );
        assert_eq!(cache.stored(), 2);

        for i in 0..5 {
            let tex = format!("bad_{i}");
            assert!(
                cache
                    .prepare_with(&tex, false, &paint, |_, _, _| None)
                    .is_none()
            );
        }
        assert!(cache.failed_count() <= 2);
    }

    #[test]
    fn a_width_the_last_frame_did_not_use_is_dropped() {
        use inkmark_text::{Fonts, TextConfig, TextRenderer};

        use crate::live_layout::{LeafLayout, LeafStyle, MathAtom, Piece, Segment};

        let ctx = egui::Context::default();
        let mut text = TextRenderer::with_fonts(Fonts::shared(&ctx));
        text.begin_frame(
            TextConfig {
                monospace: false,
                font_size: 16.0,
                line_height: 22.0,
                wrap_width: Some(400.0),
            },
            1.0,
        );
        let paint = |wrap| Paint {
            wrap,
            color: Color32::BLACK,
            row: 20.0,
            ppp: 1.0,
            max_side: MAX_SIDE,
        };
        let layout = || LeafLayout {
            style: LeafStyle::Paragraph,
            segments: vec![Segment {
                text: "\u{FFFC}".to_owned(),
                pieces: vec![Piece {
                    display: 0..3,
                    source: 0..3,
                    exact: false,
                }],
                maths: vec![MathAtom {
                    display: 0..3,
                    source: 0..3,
                    tex: "x".to_owned(),
                    display_style: false,
                }],
                ..Segment::default()
            }],
        };
        let wide = paint(400.0);
        let narrow = paint(80.0);
        let mut cache = MathCache::default();
        cache.begin_frame();
        let mut wide_layout = layout();
        assert!(cache.fit(&mut text, &mut wide_layout, &wide).is_empty());
        cache.begin_frame();
        let mut narrow_layout = layout();
        assert!(cache.fit(&mut text, &mut narrow_layout, &narrow).is_empty());
        cache.begin_frame();
        assert!(cache.size("x", false, &wide).is_none());
        assert!(cache.size("x", false, &narrow).is_some());
    }

    #[test]
    fn widen_all_maps_many_inline_formulas_and_overlapping_ranges() {
        use crate::live_layout::{MathAtom, Piece, Segment};

        let mut text = String::new();
        let mut pieces = Vec::new();
        let mut maths = Vec::new();
        let mut src = 0usize;

        for idx in 0..12 {
            if idx != 5 {
                let sep = format!("t{idx}:");
                let start = text.len();
                text.push_str(&sep);
                pieces.push(Piece {
                    display: start..text.len(),
                    source: src..src + sep.len(),
                    exact: true,
                });
                src += sep.len();
            }
            let start = text.len();
            text.push('\u{FFFC}');
            let end = text.len();
            pieces.push(Piece {
                display: start..end,
                source: src..src + 5,
                exact: false,
            });
            maths.push(MathAtom {
                display: start..end,
                source: src..src + 5,
                tex: format!("x_{idx}"),
                display_style: false,
            });
            src += 5;
        }
        let tail_start = text.len();
        text.push_str("end");
        pieces.push(Piece {
            display: tail_start..text.len(),
            source: src..src + 3,
            exact: true,
        });

        let full_len = text.len();
        let adj_boundary = maths[4].display.end;
        let bold = FontStyle {
            bold: true,
            ..FontStyle::default()
        };
        let italic = FontStyle {
            italic: true,
            ..FontStyle::default()
        };
        let mono = FontStyle {
            mono: true,
            ..FontStyle::default()
        };
        let bold_italic = FontStyle {
            bold: true,
            italic: true,
            ..FontStyle::default()
        };
        let runs = vec![
            (0..full_len, bold),
            (maths[1].display.start..maths[4].display.end, italic),
            (adj_boundary..adj_boundary, mono),
            (maths[8].display.start..maths[10].display.end, bold_italic),
        ];
        let colors = vec![
            (0..maths[0].display.start, Color32::RED),
            (maths[0].display.start..maths[2].display.end, Color32::GREEN),
            (maths[5].display.start..full_len, Color32::BLUE),
        ];
        let strikes = vec![
            maths[0].display.start..maths[0].display.start,
            maths[3].display.start..maths[6].display.end,
            maths[11].display.end..full_len,
        ];

        let mut seg = Segment {
            text,
            pieces,
            maths,
            runs,
            colors,
            strikes,
            ..Segment::default()
        };

        let plan = vec![
            (0, 1),
            (1, 5),
            (2, 3),
            (3, 6),
            (4, 2),
            (5, 7),
            (6, 1),
            (8, 4),
            (9, 8),
            (10, 3),
            (11, 5),
        ];

        let mut expected = seg.clone();
        fn ref_retarget(r: &mut std::ops::Range<usize>, at: usize, old_len: usize, new_len: usize) {
            let old_end = at + old_len;
            let shift = new_len as isize - old_len as isize;
            if r.end <= at || shift == 0 {
                return;
            }
            if r.start >= old_end {
                r.start = (r.start as isize + shift) as usize;
                r.end = (r.end as isize + shift) as usize;
                return;
            }
            if r.start > at {
                r.start = (r.start as isize + shift) as usize;
            }
            r.end = (r.end as isize + shift) as usize;
        }
        for &(i, n) in &plan {
            let at = expected.maths[i].display.start;
            let old_len = expected.maths[i].display.end - at;
            expected
                .text
                .replace_range(at..at + old_len, &"M".repeat(n));
            expected.maths[i].display.end = at + n;
            for m in &mut expected.maths[i + 1..] {
                ref_retarget(&mut m.display, at, old_len, n);
            }
            for p in &mut expected.pieces {
                ref_retarget(&mut p.display, at, old_len, n);
            }
            for (r, _) in &mut expected.runs {
                ref_retarget(r, at, old_len, n);
            }
            for (r, _) in &mut expected.colors {
                ref_retarget(r, at, old_len, n);
            }
            for r in &mut expected.strikes {
                ref_retarget(r, at, old_len, n);
            }
        }

        widen_all(&mut seg, &plan);

        assert_eq!(seg.text, expected.text);
        assert_eq!(
            seg.maths
                .iter()
                .map(|m| m.display.clone())
                .collect::<Vec<_>>(),
            expected
                .maths
                .iter()
                .map(|m| m.display.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            seg.pieces
                .iter()
                .map(|p| p.display.clone())
                .collect::<Vec<_>>(),
            expected
                .pieces
                .iter()
                .map(|p| p.display.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(seg.runs, expected.runs);
        assert_eq!(seg.colors, expected.colors);
        assert_eq!(seg.strikes, expected.strikes);
        assert_eq!(&seg.text[seg.maths[7].display.clone()], "\u{FFFC}");
    }

    #[test]
    fn widen_all_matches_sequential_widen_on_random_inputs() {
        use crate::live_layout::{MathAtom, Piece, Segment};

        struct XorShift64(u64);
        impl XorShift64 {
            fn next(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
            fn range(&mut self, upper: usize) -> usize {
                (self.next() as usize) % upper
            }
        }

        fn ref_retarget(r: &mut std::ops::Range<usize>, at: usize, old_len: usize, new_len: usize) {
            let old_end = at + old_len;
            let shift = new_len as isize - old_len as isize;
            if r.end <= at || shift == 0 {
                return;
            }
            if r.start >= old_end {
                r.start = (r.start as isize + shift) as usize;
                r.end = (r.end as isize + shift) as usize;
                return;
            }
            if r.start > at {
                r.start = (r.start as isize + shift) as usize;
            }
            r.end = (r.end as isize + shift) as usize;
        }

        fn sequential_widen(seg: &mut Segment, plan: &[(usize, usize)]) {
            for &(i, n) in plan {
                let at = seg.maths[i].display.start;
                let old_len = seg.maths[i].display.end - at;
                seg.text.replace_range(at..at + old_len, &"M".repeat(n));
                seg.maths[i].display.end = at + n;
                for m in &mut seg.maths[i + 1..] {
                    ref_retarget(&mut m.display, at, old_len, n);
                }
                for p in &mut seg.pieces {
                    ref_retarget(&mut p.display, at, old_len, n);
                }
                for (r, _) in &mut seg.runs {
                    ref_retarget(r, at, old_len, n);
                }
                for (r, _) in &mut seg.colors {
                    ref_retarget(r, at, old_len, n);
                }
                for r in &mut seg.strikes {
                    ref_retarget(r, at, old_len, n);
                }
            }
        }

        let styles = [
            FontStyle {
                bold: true,
                ..FontStyle::default()
            },
            FontStyle {
                italic: true,
                ..FontStyle::default()
            },
            FontStyle {
                mono: true,
                ..FontStyle::default()
            },
            FontStyle {
                bold: true,
                italic: true,
                ..FontStyle::default()
            },
        ];
        let palette = [Color32::RED, Color32::GREEN, Color32::BLUE, Color32::YELLOW];
        let seps = ["", "a", "xy ", "日本語", "—"];

        let mut rng = XorShift64(0x9e37_79b9_7f4a_7c15);
        for iter in 0..200 {
            let formula_count = 1 + rng.range(16);
            let mut text = String::new();
            let mut pieces = Vec::new();
            let mut maths = Vec::new();
            let mut boundaries = vec![0usize];
            let mut src = 0usize;

            for idx in 0..formula_count {
                let sep = seps[rng.range(seps.len())];
                if !sep.is_empty() {
                    let start = text.len();
                    text.push_str(sep);
                    for (off, _) in sep.char_indices().skip(1) {
                        boundaries.push(start + off);
                    }
                    boundaries.push(text.len());
                    pieces.push(Piece {
                        display: start..text.len(),
                        source: src..src + sep.len(),
                        exact: true,
                    });
                    src += sep.len();
                }

                let start = text.len();
                // Mix 3-byte `\u{FFFC}` placeholders with already-widened M runs
                // so plans exercise shrinking, unchanged, and growing shifts.
                if rng.range(3) == 0 {
                    let init_ms = 1 + rng.range(6);
                    for _ in 0..init_ms {
                        text.push('M');
                    }
                } else {
                    text.push('\u{FFFC}');
                }
                let end = text.len();
                boundaries.push(start);
                boundaries.push(end);
                pieces.push(Piece {
                    display: start..end,
                    source: src..src + 4,
                    exact: false,
                });
                maths.push(MathAtom {
                    display: start..end,
                    source: src..src + 4,
                    tex: format!("f_{idx}"),
                    display_style: false,
                });
                src += 4;
            }

            let tail = seps[rng.range(seps.len())];
            if !tail.is_empty() {
                let start = text.len();
                text.push_str(tail);
                boundaries.push(text.len());
                pieces.push(Piece {
                    display: start..text.len(),
                    source: src..src + tail.len(),
                    exact: true,
                });
            }

            boundaries.sort_unstable();
            boundaries.dedup();

            let rand_range = |rng: &mut XorShift64| {
                let a = boundaries[rng.range(boundaries.len())];
                let b = if rng.range(4) == 0 {
                    a // Explicit empty boundary range.
                } else {
                    boundaries[rng.range(boundaries.len())]
                };
                a.min(b)..a.max(b)
            };

            let extra_pieces = rng.range(4);
            for _ in 0..extra_pieces {
                let r = rand_range(&mut rng);
                pieces.push(Piece {
                    display: r,
                    source: 0..0,
                    exact: false,
                });
            }

            let runs: Vec<_> = (0..rng.range(10))
                .map(|_| (rand_range(&mut rng), styles[rng.range(styles.len())]))
                .collect();
            let colors: Vec<_> = (0..rng.range(10))
                .map(|_| (rand_range(&mut rng), palette[rng.range(palette.len())]))
                .collect();
            let strikes: Vec<_> = (0..rng.range(10)).map(|_| rand_range(&mut rng)).collect();

            let mut plan = Vec::new();
            for i in 0..formula_count {
                // ~25% omitted/failed formulas.
                if rng.range(4) == 0 {
                    continue;
                }
                let n = 1 + rng.range(12);
                plan.push((i, n));
            }

            let mut seg = Segment {
                text,
                pieces,
                maths,
                runs,
                colors,
                strikes,
                ..Segment::default()
            };
            let mut expected = seg.clone();

            sequential_widen(&mut expected, &plan);
            widen_all(&mut seg, &plan);

            assert_eq!(seg.text, expected.text, "iter {iter} text mismatch");
            assert_eq!(
                seg.maths
                    .iter()
                    .map(|m| m.display.clone())
                    .collect::<Vec<_>>(),
                expected
                    .maths
                    .iter()
                    .map(|m| m.display.clone())
                    .collect::<Vec<_>>(),
                "iter {iter} maths mismatch"
            );
            assert_eq!(
                seg.pieces
                    .iter()
                    .map(|p| p.display.clone())
                    .collect::<Vec<_>>(),
                expected
                    .pieces
                    .iter()
                    .map(|p| p.display.clone())
                    .collect::<Vec<_>>(),
                "iter {iter} pieces mismatch"
            );
            assert_eq!(seg.runs, expected.runs, "iter {iter} runs mismatch");
            assert_eq!(seg.colors, expected.colors, "iter {iter} colors mismatch");
            assert_eq!(
                seg.strikes, expected.strikes,
                "iter {iter} strikes mismatch"
            );
        }
    }
}
