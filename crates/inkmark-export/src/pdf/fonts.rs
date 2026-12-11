use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, Weight, Wrap, fontdb,
};
use krilla::Data;
use krilla::text::{Font, GlyphId, KrillaGlyph};

use super::svg::SvgGraphic;
use super::{COLOR_INK, COLOR_LINK, Rgb};
use crate::math;
use crate::model::{ImageAsset, Inline};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LinkTarget {
    External(String),
    Internal(String),
}

#[derive(Clone, Debug)]
pub(crate) struct TextStyle {
    pub font_size: f32,
    pub line_height: f32,
    pub color: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub monospace: bool,
    pub code_bg: bool,
    pub strikethrough: bool,
    pub underline: bool,
    pub superscript: bool,
    pub link: Option<LinkTarget>,
    pub anchor: Option<String>,
}

impl TextStyle {
    pub(crate) fn body() -> Self {
        Self {
            font_size: 10.5,
            line_height: 15.75,
            color: COLOR_INK,
            bold: false,
            italic: false,
            monospace: false,
            code_bg: false,
            strikethrough: false,
            underline: false,
            superscript: false,
            link: None,
            anchor: None,
        }
    }

    pub(crate) fn monospace(font_size: f32, line_height: f32, color: Rgb) -> Self {
        Self {
            font_size,
            line_height,
            color,
            bold: false,
            italic: false,
            monospace: true,
            code_bg: false,
            strikethrough: false,
            underline: false,
            superscript: false,
            link: None,
            anchor: None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ShapedGlyph {
    pub glyph_id: u16,
    pub x_advance: f32,
    pub x_offset: f32,
    pub y_offset: f32,
    pub range: Range<usize>,
}

impl ShapedGlyph {
    pub(crate) fn to_krilla(&self) -> KrillaGlyph {
        KrillaGlyph::new(
            GlyphId::new(u32::from(self.glyph_id)),
            self.x_advance,
            self.x_offset,
            self.y_offset,
            0.0,
            self.range.clone(),
            None,
        )
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlyphRun {
    pub x: f32,
    pub baseline_y: f32,
    pub font_id: fontdb::ID,
    pub font_size: f32,
    pub color: Rgb,
    pub glyphs: Vec<ShapedGlyph>,
}

#[derive(Clone, Debug)]
pub(crate) struct CodePill {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug)]
pub(crate) struct TextDecoration {
    pub x1: f32,
    pub x2: f32,
    pub y: f32,
    pub color: Rgb,
    pub width: f32,
}

#[derive(Clone, Debug)]
pub(crate) struct LineLink {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub target: LinkTarget,
}

#[derive(Clone, Debug)]
pub(crate) struct InlineSvgItem {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub graphic: Arc<SvgGraphic>,
}

#[derive(Clone, Debug)]
pub(crate) struct LineAnchor {
    pub name: String,
    pub x: f32,
}

#[derive(Clone, Debug)]
pub(crate) struct ShapedLine {
    pub width: f32,
    pub height: f32,
    pub text: String,
    pub glyph_runs: Vec<GlyphRun>,
    pub code_pills: Vec<CodePill>,
    pub decorations: Vec<TextDecoration>,
    pub links: Vec<LineLink>,
    pub inline_svgs: Vec<InlineSvgItem>,
    pub anchors: Vec<LineAnchor>,
}

#[derive(Clone)]
struct InlineSpan {
    text: String,
    style: TextStyle,
    inline_svg: Option<(Arc<SvgGraphic>, f32, f32)>,
}

pub(crate) struct FontStore {
    font_system: FontSystem,
    cache: HashMap<fontdb::ID, Option<Font>>,
    nbsp_widths: HashMap<u32, f32>,
    max_inline_math_height: f32,
}

impl FontStore {
    pub(crate) fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            cache: HashMap::new(),
            nbsp_widths: HashMap::new(),
            max_inline_math_height: 360.0,
        }
    }

    pub(crate) fn set_max_inline_math_height(&mut self, max_h: f32) {
        self.max_inline_math_height = max_h.max(24.0);
    }

    pub(crate) fn krilla_font(&mut self, id: fontdb::ID) -> Option<Font> {
        if let Some(cached) = self.cache.get(&id) {
            return cached.clone();
        }
        let loaded = self.font_system.db().with_face_data(id, |bytes, index| {
            let data: Data = Arc::new(bytes.to_vec()).into();
            Font::new(data, index)
        })?;
        self.cache.insert(id, loaded.clone());
        loaded
    }

    fn nbsp_width(&mut self, font_size: f32) -> f32 {
        let key = (font_size * 100.0).round() as u32;
        if let Some(&w) = self.nbsp_widths.get(&key) {
            return w;
        }
        let metrics = Metrics::new(font_size, font_size * 1.4);
        let mut buf = Buffer::new(&mut self.font_system, metrics);
        buf.set_wrap(Wrap::None);
        buf.set_text(
            "\u{00A0}",
            &Attrs::new().family(Family::SansSerif),
            Shaping::Advanced,
            None,
        );
        buf.shape_until_scroll(&mut self.font_system, false);
        let measured = buf
            .layout_runs()
            .next()
            .map(|r| r.line_w)
            .filter(|w| *w > 0.5)
            .unwrap_or(font_size * 0.3);
        self.nbsp_widths.insert(key, measured);
        measured
    }

    pub(crate) fn shape_plain(
        &mut self,
        text: &str,
        style: &TextStyle,
        max_width: f32,
    ) -> Vec<ShapedLine> {
        let spans = vec![InlineSpan {
            text: text.to_owned(),
            style: style.clone(),
            inline_svg: None,
        }];
        self.shape_spans(&spans, style, max_width)
    }

    pub(crate) fn shape_inlines(
        &mut self,
        inlines: &[Inline],
        base: &TextStyle,
        max_width: f32,
    ) -> Vec<ShapedLine> {
        let mut spans = Vec::new();
        self.collect_inlines(inlines, base, max_width, &mut spans);
        if spans.is_empty() {
            return Vec::new();
        }
        self.shape_spans(&spans, base, max_width)
    }

    pub(crate) fn measure_inlines_unwrapped(
        &mut self,
        inlines: &[Inline],
        base: &TextStyle,
    ) -> f32 {
        let mut spans = Vec::new();
        self.collect_inlines(inlines, base, 10_000.0, &mut spans);
        if spans.is_empty() {
            return 0.0;
        }
        let lines = self.shape_spans(&spans, base, 10_000.0);
        lines.iter().map(|l| l.width).fold(0.0_f32, f32::max)
    }

    fn collect_inlines(
        &mut self,
        inlines: &[Inline],
        style: &TextStyle,
        max_width: f32,
        out: &mut Vec<InlineSpan>,
    ) {
        for inline in inlines {
            match inline {
                Inline::Text(text) => {
                    if !text.is_empty() {
                        out.push(InlineSpan {
                            text: text.clone(),
                            style: style.clone(),
                            inline_svg: None,
                        });
                    }
                }
                Inline::Code(code) => {
                    let mut s = style.clone();
                    s.monospace = true;
                    s.font_size = (style.font_size * 0.9).max(7.0);
                    s.code_bg = true;
                    out.push(InlineSpan {
                        text: code.clone(),
                        style: s,
                        inline_svg: None,
                    });
                }
                Inline::Emphasis(children) => {
                    let mut s = style.clone();
                    s.italic = true;
                    self.collect_inlines(children, &s, max_width, out);
                }
                Inline::Strong(children) => {
                    let mut s = style.clone();
                    s.bold = true;
                    self.collect_inlines(children, &s, max_width, out);
                }
                Inline::Strikethrough(children) => {
                    let mut s = style.clone();
                    s.strikethrough = true;
                    self.collect_inlines(children, &s, max_width, out);
                }
                Inline::Link { dest, content, .. } => {
                    let mut s = style.clone();
                    if let Some(target) = parse_link_target(dest) {
                        s.color = COLOR_LINK;
                        s.underline = true;
                        s.link = Some(target);
                    }
                    self.collect_inlines(content, &s, max_width, out);
                }
                Inline::Image {
                    alt, dest, asset, ..
                } => {
                    let label = match asset {
                        ImageAsset::Inline { .. } => {
                            if alt.is_empty() {
                                format!("[Image: {dest}]")
                            } else {
                                format!("[Image: {alt}]")
                            }
                        }
                        ImageAsset::Remote { url } => {
                            let name = if alt.is_empty() { url } else { alt };
                            format!("[Remote image: {name}]")
                        }
                        ImageAsset::Missing {
                            dest: mdest,
                            reason,
                        } => {
                            let name = if alt.is_empty() { mdest } else { alt };
                            format!("[Image unavailable: {name} ({reason})]")
                        }
                    };
                    let mut s = style.clone();
                    s.italic = true;
                    out.push(InlineSpan {
                        text: label,
                        style: s,
                        inline_svg: None,
                    });
                }
                Inline::FootnoteRef { number, .. } => {
                    let mut s = style.clone();
                    s.font_size = (style.font_size * 0.72).max(6.5);
                    s.color = COLOR_LINK;
                    s.superscript = true;
                    s.link = Some(LinkTarget::Internal(format!("fn-{number}")));
                    s.anchor = Some(format!("fnref-{number}"));
                    out.push(InlineSpan {
                        text: format!("[{number}]"),
                        style: s,
                        inline_svg: None,
                    });
                }
                Inline::Math { tex, display } => {
                    let pt = style.font_size.round().clamp(8.0, 24.0) as i64;
                    if let Some(svg_str) =
                        math::render_svg_with_color(tex, *display, pt, style.color.as_tuple())
                        && let Some(graphic) = SvgGraphic::from_str(&svg_str)
                    {
                        let w_scale = if max_width > 1.0 {
                            max_width / graphic.width
                        } else {
                            1.0
                        };
                        let h_scale = if self.max_inline_math_height > 1.0 {
                            self.max_inline_math_height / graphic.height
                        } else {
                            1.0
                        };
                        let scale = w_scale.min(h_scale).min(1.0);
                        let draw_w = (graphic.width * scale).max(1.0);
                        let draw_h = (graphic.height * scale).max(1.0);
                        let nbsp_w = self.nbsp_width(style.font_size);
                        let max_nbsps = if max_width > 1.0 {
                            ((max_width / nbsp_w).floor() as usize).max(1)
                        } else {
                            512
                        };
                        let count = ((draw_w / nbsp_w).ceil() as usize)
                            .min(max_nbsps)
                            .clamp(1, 512);
                        out.push(InlineSpan {
                            text: "\u{00A0}".repeat(count),
                            style: style.clone(),
                            inline_svg: Some((Arc::new(graphic), draw_w, draw_h)),
                        });
                    } else {
                        let delim = if *display { "$$" } else { "$" };
                        let mut s = style.clone();
                        s.monospace = true;
                        s.font_size = (style.font_size * 0.9).max(7.0);
                        s.code_bg = true;
                        out.push(InlineSpan {
                            text: format!("{delim}{tex}{delim}"),
                            style: s,
                            inline_svg: None,
                        });
                    }
                }
                Inline::RawHtml(raw) => {
                    let mut s = style.clone();
                    s.monospace = true;
                    s.font_size = (style.font_size * 0.9).max(7.0);
                    out.push(InlineSpan {
                        text: raw.clone(),
                        style: s,
                        inline_svg: None,
                    });
                }
                Inline::SoftBreak => {
                    out.push(InlineSpan {
                        text: " ".to_owned(),
                        style: style.clone(),
                        inline_svg: None,
                    });
                }
                Inline::HardBreak => {
                    out.push(InlineSpan {
                        text: "\n".to_owned(),
                        style: style.clone(),
                        inline_svg: None,
                    });
                }
            }
        }
    }

    fn shape_spans(
        &mut self,
        spans: &[InlineSpan],
        base: &TextStyle,
        max_width: f32,
    ) -> Vec<ShapedLine> {
        let mut working: Vec<InlineSpan> = spans.to_vec();
        let max_breaks = working.iter().filter(|s| s.inline_svg.is_some()).count();

        let mut buffer = Buffer::new(
            &mut self.font_system,
            Metrics::new(base.font_size, base.line_height),
        );
        buffer.set_wrap(Wrap::WordOrGlyph);
        buffer.set_size(Some(max_width.max(1.0)), None);

        for _ in 0..=max_breaks {
            let default_attrs = attrs_for_style(base, 0);
            let rich: Vec<(&str, Attrs<'_>)> = working
                .iter()
                .enumerate()
                .map(|(idx, span)| (span.text.as_str(), attrs_for_style(&span.style, idx)))
                .collect();

            buffer.set_rich_text(rich, &default_attrs, Shaping::Advanced, None);
            buffer.shape_until_scroll(&mut self.font_system, false);

            let mut break_before: Option<usize> = None;
            let mut seen_svg_spans: Vec<usize> = Vec::new();
            'find_overrun: for run in buffer.layout_runs() {
                for g in run.glyphs {
                    let span_idx = g.metadata;
                    if seen_svg_spans.contains(&span_idx) {
                        continue;
                    }
                    if let Some(sp) = working.get(span_idx)
                        && let Some((_, draw_w, _)) = &sp.inline_svg
                    {
                        seen_svg_spans.push(span_idx);
                        if g.x > 0.5 && g.x + *draw_w > max_width + 1.0 {
                            break_before = Some(span_idx);
                            break 'find_overrun;
                        }
                    }
                }
            }

            if let Some(span_idx) = break_before {
                let already_newline = span_idx > 0 && working[span_idx - 1].text.ends_with('\n');
                if !already_newline {
                    working.insert(
                        span_idx,
                        InlineSpan {
                            text: "\n".to_owned(),
                            style: base.clone(),
                            inline_svg: None,
                        },
                    );
                    continue;
                }
            }
            break;
        }

        let spans = working.as_slice();
        let mut lines = Vec::new();
        let mut placed_svgs: Vec<usize> = Vec::new();
        for run in buffer.layout_runs() {
            let mut line_height = run.line_height.max(base.line_height);
            let baseline_in_line = run.line_y - run.line_top;

            let (slice_start, slice_end) = run_text_slice_bounds(run.text, run.glyphs);
            let line_text = run
                .text
                .get(slice_start..slice_end)
                .unwrap_or("")
                .to_owned();
            let line_text_len = line_text.len();

            let mut glyph_runs: Vec<GlyphRun> = Vec::new();
            let mut code_pills: Vec<CodePill> = Vec::new();
            let mut decorations: Vec<TextDecoration> = Vec::new();
            let mut links: Vec<LineLink> = Vec::new();
            let mut inline_svgs: Vec<InlineSvgItem> = Vec::new();
            let mut anchors: Vec<LineAnchor> = Vec::new();
            let mut seen_anchors: Vec<usize> = Vec::new();

            let mut i = 0;
            while i < run.glyphs.len() {
                let g0 = &run.glyphs[i];
                let span_idx = g0.metadata;
                let span = spans.get(span_idx);

                if let Some(sp) = span
                    && let Some((graphic, draw_w, draw_h)) = &sp.inline_svg
                {
                    if !placed_svgs.contains(&span_idx) {
                        placed_svgs.push(span_idx);
                        if *draw_h + 2.0 > line_height {
                            line_height = *draw_h + 2.0;
                        }
                        let y_pos = (baseline_in_line - draw_h * 0.72).max(0.0);
                        inline_svgs.push(InlineSvgItem {
                            x: g0.x,
                            y: y_pos,
                            width: *draw_w,
                            height: *draw_h,
                            graphic: Arc::clone(graphic),
                        });
                    }
                    i += 1;
                    continue;
                }

                let style = span.map(|s| &s.style).unwrap_or(base);
                let font_id = g0.font_id;
                let font_size = g0.font_size;
                let color = style.color;
                let superscript = style.superscript;
                let run_start_x = g0.x;
                let inv_size = if font_size > 0.0 {
                    1.0 / font_size
                } else {
                    0.0
                };
                let y_shift = if superscript {
                    -base.font_size * 0.34
                } else {
                    0.0
                };

                let mut batch = Vec::new();
                while i < run.glyphs.len() {
                    let g = &run.glyphs[i];
                    let g_span = spans.get(g.metadata);
                    if g_span.and_then(|s| s.inline_svg.as_ref()).is_some() {
                        break;
                    }
                    let g_style = g_span.map(|s| &s.style).unwrap_or(base);
                    if g.font_id != font_id
                        || (g.font_size - font_size).abs() > 1e-4
                        || g_style.color != color
                        || g_style.superscript != superscript
                    {
                        break;
                    }
                    let start = g.start.saturating_sub(slice_start).min(line_text_len);
                    let end = g
                        .end
                        .saturating_sub(slice_start)
                        .clamp(start, line_text_len);
                    // CRITICAL krilla invariant: normalize advances and offsets by font_size.
                    batch.push(ShapedGlyph {
                        glyph_id: g.glyph_id,
                        x_advance: g.w * inv_size,
                        x_offset: g.x_offset * inv_size,
                        y_offset: g.y_offset * inv_size,
                        range: start..end,
                    });
                    i += 1;
                }

                if !batch.is_empty() {
                    glyph_runs.push(GlyphRun {
                        x: run_start_x,
                        baseline_y: baseline_in_line + y_shift,
                        font_id,
                        font_size,
                        color,
                        glyphs: batch,
                    });
                }
            }

            let mut idx = 0;
            while idx < run.glyphs.len() {
                let g = &run.glyphs[idx];
                let span_idx = g.metadata;
                let Some(sp) = spans.get(span_idx) else {
                    idx += 1;
                    continue;
                };

                if let Some(anchor_name) = &sp.style.anchor
                    && !seen_anchors.contains(&span_idx)
                {
                    seen_anchors.push(span_idx);
                    anchors.push(LineAnchor {
                        name: anchor_name.clone(),
                        x: g.x,
                    });
                }

                let mut start_x = g.x;
                let mut end_x = g.x + g.w;
                let mut j = idx + 1;
                while j < run.glyphs.len() && run.glyphs[j].metadata == span_idx {
                    start_x = start_x.min(run.glyphs[j].x);
                    end_x = end_x.max(run.glyphs[j].x + run.glyphs[j].w);
                    j += 1;
                }
                let span_w = (end_x - start_x).max(0.0);

                if span_w > 0.0 {
                    let fs = sp.style.font_size;
                    if sp.style.code_bg {
                        let pill_h = fs * 1.25;
                        let pill_y = (baseline_in_line - fs * 0.92).max(0.0);
                        code_pills.push(CodePill {
                            x: (start_x - 1.5).max(0.0),
                            y: pill_y,
                            width: span_w + 3.0,
                            height: pill_h,
                        });
                    }
                    if sp.style.underline {
                        decorations.push(TextDecoration {
                            x1: start_x,
                            x2: end_x,
                            y: baseline_in_line + fs * 0.14,
                            color: sp.style.color,
                            width: (fs * 0.06).max(0.5),
                        });
                    }
                    if sp.style.strikethrough {
                        decorations.push(TextDecoration {
                            x1: start_x,
                            x2: end_x,
                            y: baseline_in_line - fs * 0.30,
                            color: sp.style.color,
                            width: (fs * 0.06).max(0.5),
                        });
                    }
                    if let Some(target) = &sp.style.link {
                        let link_h = fs * 1.3;
                        let link_y = if sp.style.superscript {
                            (baseline_in_line - base.font_size * 0.34 - fs * 0.9).max(0.0)
                        } else {
                            (baseline_in_line - fs * 0.95).max(0.0)
                        };
                        links.push(LineLink {
                            x: start_x,
                            y: link_y,
                            width: span_w,
                            height: link_h,
                            target: target.clone(),
                        });
                    }
                }
                idx = j;
            }

            let extra_h = line_height - run.line_height.max(base.line_height);
            if extra_h > 0.0 {
                let shift = extra_h * 0.5;
                for gr in &mut glyph_runs {
                    gr.baseline_y += shift;
                }
                for pill in &mut code_pills {
                    pill.y += shift;
                }
                for dec in &mut decorations {
                    dec.y += shift;
                }
                for link in &mut links {
                    link.y += shift;
                }
                for svg_item in &mut inline_svgs {
                    svg_item.y = (line_height - svg_item.height) * 0.5;
                }
            }

            lines.push(ShapedLine {
                width: run.line_w,
                height: line_height,
                text: line_text,
                glyph_runs,
                code_pills,
                decorations,
                links,
                inline_svgs,
                anchors,
            });
        }

        lines
    }
}

fn run_text_slice_bounds(text: &str, glyphs: &[cosmic_text::LayoutGlyph]) -> (usize, usize) {
    let mut min_start = usize::MAX;
    let mut max_end = 0;
    let len = text.len();
    for g in glyphs {
        if g.start <= g.end && g.end <= len {
            min_start = min_start.min(g.start);
            max_end = max_end.max(g.end);
        }
    }
    if min_start >= max_end {
        return (0, 0);
    }
    while min_start > 0 && !text.is_char_boundary(min_start) {
        min_start -= 1;
    }
    while max_end < len && !text.is_char_boundary(max_end) {
        max_end += 1;
    }
    (min_start, max_end)
}

fn attrs_for_style(style: &TextStyle, metadata: usize) -> Attrs<'static> {
    let mut attrs = Attrs::new()
        .family(if style.monospace {
            Family::Monospace
        } else {
            Family::SansSerif
        })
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
        .metadata(metadata);
    attrs = attrs.metrics(Metrics::new(style.font_size, style.line_height));
    attrs
}

pub(crate) fn parse_link_target(dest: &str) -> Option<LinkTarget> {
    let trimmed = dest.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(anchor) = trimmed.strip_prefix('#') {
        if !anchor.is_empty() {
            return Some(LinkTarget::Internal(anchor.to_owned()));
        }
        return None;
    }
    if is_safe_external_url(trimmed) {
        return Some(LinkTarget::External(trimmed.to_owned()));
    }
    None
}

pub(crate) fn is_safe_external_url(url: &str) -> bool {
    let Some(idx) = url.find(':') else {
        return false;
    };
    let scheme = &url[..idx];
    scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("mailto")
}
