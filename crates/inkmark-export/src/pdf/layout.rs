use std::collections::HashMap;
use std::io::Cursor;

use image::{ImageFormat, ImageReader, Limits};

use super::fonts::{FontStore, LinkTarget, ShapedLine, TextStyle};
use super::svg::SvgGraphic;
use super::{
    COLOR_BORDER, COLOR_INK, COLOR_LINK, COLOR_MUTED, COLOR_QUOTE_BORDER, COLOR_SURFACE, PageSpec,
    PdfOptions, Rgb,
};
use crate::math;
use crate::model::{
    Alignment, Block, ExportDoc, FootnoteDef, Frontmatter, ImageAsset, Inline, ListItem,
};

const MAX_IMAGE_DIM: u32 = 16_384;
const MAX_IMAGE_ALLOC: u64 = 64 * 1024 * 1024;

const BODY_FONT_SIZE: f32 = 10.5;
const BODY_LINE_HEIGHT: f32 = 15.75;
const CODE_FONT_SIZE: f32 = 9.0;
const CODE_LINE_HEIGHT: f32 = 13.5;
const SMALL_FONT_SIZE: f32 = 9.2;
const SMALL_LINE_HEIGHT: f32 = 13.8;
const BLOCK_GAP: f32 = 8.0;
const MIN_HEADING_FOLLOW_PT: f32 = 28.0;

#[derive(Clone, Debug)]
pub(crate) struct LaidOutDocument {
    pub pages: Vec<LaidOutPage>,
    pub anchors: HashMap<String, AnchorPos>,
    pub outline: Vec<OutlineEntry>,
}

#[derive(Clone, Debug)]
pub(crate) struct LaidOutPage {
    pub width_pt: f32,
    pub height_pt: f32,
    pub items: Vec<DrawItem>,
    pub links: Vec<PlacedLink>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct AnchorPos {
    pub page_index: usize,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OutlineEntry {
    pub level: u8,
    pub title: String,
    pub page_index: usize,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Debug)]
pub(crate) struct PlacedLink {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub target: LinkTarget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RasterFormat {
    Png,
    Jpeg,
    Gif,
    WebP,
}

#[derive(Clone, Debug)]
pub(crate) enum DecodedImage {
    Encoded {
        format: RasterFormat,
        bytes: Vec<u8>,
        px_width: u32,
        px_height: u32,
    },
    Rgba {
        rgba: Vec<u8>,
        px_width: u32,
        px_height: u32,
    },
}

impl DecodedImage {
    pub(crate) fn px_dimensions(&self) -> (u32, u32) {
        match self {
            Self::Encoded {
                px_width,
                px_height,
                ..
            }
            | Self::Rgba {
                px_width,
                px_height,
                ..
            } => (*px_width, *px_height),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum DrawItem {
    Rect {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        fill: Option<Rgb>,
        stroke: Option<(Rgb, f32)>,
    },
    Line {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        color: Rgb,
        width: f32,
    },
    TextLine {
        x: f32,
        y: f32,
        line: ShapedLine,
    },
    Svg {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        graphic: SvgGraphic,
    },
    Image {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        image: DecodedImage,
    },
}

struct QuoteBar {
    x: f32,
    start_y: f32,
}

#[derive(Clone, Copy)]
struct LayoutContext {
    x: f32,
    width: f32,
    muted: bool,
    list_depth: usize,
    base_font_size: f32,
    base_line_height: f32,
}

impl LayoutContext {
    fn text_style(&self) -> TextStyle {
        TextStyle {
            font_size: self.base_font_size,
            line_height: self.base_line_height,
            color: if self.muted { COLOR_MUTED } else { COLOR_INK },
            ..TextStyle::body()
        }
    }
}

struct Paginator {
    spec: PageSpec,
    pages: Vec<LaidOutPage>,
    cursor_y: f32,
    anchors: HashMap<String, AnchorPos>,
    outline: Vec<OutlineEntry>,
    quote_bars: Vec<QuoteBar>,
}

impl Paginator {
    fn new(spec: PageSpec) -> Self {
        let first = LaidOutPage {
            width_pt: spec.width_pt,
            height_pt: spec.height_pt,
            items: Vec::new(),
            links: Vec::new(),
        };
        Self {
            spec,
            pages: vec![first],
            cursor_y: spec.margin_top_pt,
            anchors: HashMap::new(),
            outline: Vec::new(),
            quote_bars: Vec::new(),
        }
    }

    fn current_page_idx(&self) -> usize {
        self.pages.len() - 1
    }

    fn current_page_mut(&mut self) -> &mut LaidOutPage {
        self.pages.last_mut().expect("at least one page")
    }

    fn page_bottom(&self) -> f32 {
        self.spec.height_pt - self.spec.margin_bottom_pt
    }

    fn remaining(&self) -> f32 {
        (self.page_bottom() - self.cursor_y).max(0.0)
    }

    fn at_page_top(&self) -> bool {
        (self.cursor_y - self.spec.margin_top_pt).abs() < 0.5
    }

    fn new_page(&mut self) {
        self.flush_quote_bars();
        self.pages.push(LaidOutPage {
            width_pt: self.spec.width_pt,
            height_pt: self.spec.height_pt,
            items: Vec::new(),
            links: Vec::new(),
        });
        self.cursor_y = self.spec.margin_top_pt;
        for bar in &mut self.quote_bars {
            bar.start_y = self.spec.margin_top_pt;
        }
    }

    fn ensure_space(&mut self, needed: f32) {
        if !self.at_page_top() && self.remaining() < needed {
            self.new_page();
        }
    }

    fn add_gap(&mut self, pt: f32) {
        if !self.at_page_top() {
            self.cursor_y = (self.cursor_y + pt).min(self.page_bottom());
        }
    }

    fn push_item(&mut self, item: DrawItem) {
        self.current_page_mut().items.push(item);
    }

    fn push_link(&mut self, link: PlacedLink) {
        self.current_page_mut().links.push(link);
    }

    fn register_anchor(&mut self, name: String, x: f32, y: f32) {
        if name.is_empty() {
            return;
        }
        let page_index = self.current_page_idx();
        self.anchors
            .entry(name)
            .or_insert(AnchorPos { page_index, x, y });
    }

    fn push_quote_bar(&mut self, x: f32) {
        self.quote_bars.push(QuoteBar {
            x,
            start_y: self.cursor_y,
        });
    }

    fn pop_quote_bar(&mut self) {
        if let Some(bar) = self.quote_bars.pop()
            && self.cursor_y > bar.start_y + 1.0
        {
            self.push_item(DrawItem::Rect {
                x: bar.x,
                y: bar.start_y,
                width: 2.5,
                height: self.cursor_y - bar.start_y,
                fill: Some(COLOR_QUOTE_BORDER),
                stroke: None,
            });
        }
    }

    fn flush_quote_bars(&mut self) {
        let end_y = self.cursor_y;
        let bars: Vec<(f32, f32)> = self
            .quote_bars
            .iter()
            .filter(|b| end_y > b.start_y + 1.0)
            .map(|b| (b.x, b.start_y))
            .collect();
        for (x, start_y) in bars {
            self.push_item(DrawItem::Rect {
                x,
                y: start_y,
                width: 2.5,
                height: end_y - start_y,
                fill: Some(COLOR_QUOTE_BORDER),
                stroke: None,
            });
        }
    }

    fn place_shaped_line(&mut self, x: f32, y: f32, line: ShapedLine) {
        for anchor in &line.anchors {
            self.register_anchor(anchor.name.clone(), x + anchor.x, y);
        }
        for link in &line.links {
            self.push_link(PlacedLink {
                x: x + link.x,
                y: y + link.y,
                width: link.width,
                height: link.height,
                target: link.target.clone(),
            });
        }
        self.push_item(DrawItem::TextLine { x, y, line });
    }

    fn finish(self) -> LaidOutDocument {
        LaidOutDocument {
            pages: self.pages,
            anchors: self.anchors,
            outline: self.outline,
        }
    }
}

pub(crate) fn layout_document(
    doc: &ExportDoc,
    opts: &PdfOptions,
    fonts: &mut FontStore,
) -> LaidOutDocument {
    let mut paginator = Paginator::new(opts.page);
    let ctx = LayoutContext {
        x: opts.page.margin_left_pt,
        width: opts.page.content_width(),
        muted: false,
        list_depth: 0,
        base_font_size: BODY_FONT_SIZE,
        base_line_height: BODY_LINE_HEIGHT,
    };

    if opts.include_frontmatter
        && let Some(fm) = &doc.frontmatter
    {
        layout_frontmatter(fm, ctx, &mut paginator, fonts);
    }

    for block in &doc.blocks {
        layout_block(block, ctx, &mut paginator, fonts, None);
    }

    if !doc.footnotes.is_empty() {
        layout_footnotes(&doc.footnotes, ctx, &mut paginator, fonts);
    }

    paginator.finish()
}

fn layout_frontmatter(
    fm: &Frontmatter,
    ctx: LayoutContext,
    p: &mut Paginator,
    fonts: &mut FontStore,
) {
    let pad_x = 10.0;
    let pad_y = 7.0;
    let inner_w = (ctx.width - 2.0 * pad_x).max(20.0);

    if !fm.entries.is_empty() {
        let key_style = TextStyle {
            font_size: SMALL_FONT_SIZE,
            line_height: SMALL_LINE_HEIGHT,
            color: COLOR_MUTED,
            bold: true,
            ..TextStyle::body()
        };
        let val_style = TextStyle {
            font_size: SMALL_FONT_SIZE,
            line_height: SMALL_LINE_HEIGHT,
            color: COLOR_INK,
            ..TextStyle::body()
        };

        let key_col_w = (inner_w * 0.26).clamp(60.0, 140.0);
        let col_gap = 10.0;
        let val_col_w = (inner_w - key_col_w - col_gap).max(20.0);

        struct FmRow {
            key_lines: Vec<ShapedLine>,
            val_lines: Vec<ShapedLine>,
            height: f32,
        }

        let mut rows = Vec::with_capacity(fm.entries.len());
        for (k, v) in &fm.entries {
            let key_lines = fonts.shape_plain(k, &key_style, key_col_w);
            let val_lines = fonts.shape_plain(v, &val_style, val_col_w);
            let kh: f32 = key_lines.iter().map(|l| l.height).sum();
            let vh: f32 = val_lines.iter().map(|l| l.height).sum();
            let height = kh.max(vh).max(SMALL_LINE_HEIGHT) + 3.0;
            rows.push(FmRow {
                key_lines,
                val_lines,
                height,
            });
        }

        let mut idx = 0;
        while idx < rows.len() {
            let min_needed = pad_y * 2.0 + rows[idx].height;
            p.ensure_space(min_needed);
            let avail = (p.remaining() - pad_y * 2.0).max(rows[idx].height);
            let slice_start = idx;
            let mut slice_h = 0.0;
            while idx < rows.len() && (idx == slice_start || slice_h + rows[idx].height <= avail) {
                slice_h += rows[idx].height;
                idx += 1;
            }
            let box_y = p.cursor_y;
            let box_h = slice_h + pad_y * 2.0;
            p.push_item(DrawItem::Rect {
                x: ctx.x,
                y: box_y,
                width: ctx.width,
                height: box_h,
                fill: Some(COLOR_SURFACE),
                stroke: Some((COLOR_BORDER, 0.75)),
            });

            let mut row_y = box_y + pad_y;
            for row in &rows[slice_start..idx] {
                let mut ky = row_y;
                for line in &row.key_lines {
                    let h = line.height;
                    p.place_shaped_line(ctx.x + pad_x, ky, line.clone());
                    ky += h;
                }
                let mut vy = row_y;
                for line in &row.val_lines {
                    let h = line.height;
                    p.place_shaped_line(ctx.x + pad_x + key_col_w + col_gap, vy, line.clone());
                    vy += h;
                }
                row_y += row.height;
            }
            p.cursor_y = box_y + box_h;
            if idx < rows.len() {
                p.new_page();
            }
        }
        p.add_gap(BLOCK_GAP + 4.0);
    } else if !fm.raw.is_empty() {
        let joined = fm.raw.join("\n");
        layout_code_block(&joined, ctx, p, fonts, true);
    }
}

#[derive(Clone)]
enum ListMarker {
    Text(String),
    Checkbox(bool),
}

fn layout_block(
    block: &Block,
    ctx: LayoutContext,
    p: &mut Paginator,
    fonts: &mut FontStore,
    mut marker: Option<(f32, ListMarker)>,
) {
    match block {
        Block::Heading { level, id, content } => {
            layout_heading(*level, id, content, ctx, p, fonts);
        }
        Block::Paragraph(inlines) => {
            if let Some(images) = extract_standalone_images(inlines) {
                for (alt, dest, asset) in images {
                    if let Some((mx, mk)) = marker.take() {
                        draw_list_marker(mx, p.cursor_y, &mk, ctx, p, fonts);
                    }
                    layout_block_image(alt, dest, asset, ctx, p, fonts);
                }
            } else {
                layout_paragraph(inlines, ctx, p, fonts, marker);
            }
        }
        Block::BlockQuote(children) => {
            if !p.at_page_top() {
                p.add_gap(2.0);
            }
            p.push_quote_bar(ctx.x);
            let child_ctx = LayoutContext {
                x: ctx.x + 12.0,
                width: (ctx.width - 12.0).max(20.0),
                muted: true,
                ..ctx
            };
            for child in children {
                layout_block(child, child_ctx, p, fonts, marker.take());
            }
            p.pop_quote_bar();
            p.add_gap(BLOCK_GAP * 0.5);
        }
        Block::List {
            ordered,
            start,
            tight,
            items,
        } => {
            layout_list(*ordered, *start, *tight, items, ctx, p, fonts);
        }
        Block::CodeBlock { code, .. } => {
            if let Some((mx, mk)) = marker.take() {
                p.ensure_space(CODE_LINE_HEIGHT + 16.0);
                draw_list_marker(mx, p.cursor_y + 6.0, &mk, ctx, p, fonts);
            }
            layout_code_block(code, ctx, p, fonts, false);
        }
        Block::HtmlBlock(raw) => {
            if !raw.trim().is_empty() {
                if let Some((mx, mk)) = marker.take() {
                    draw_list_marker(mx, p.cursor_y, &mk, ctx, p, fonts);
                }
                layout_code_block(raw, ctx, p, fonts, true);
            }
        }
        Block::ThematicBreak => {
            p.ensure_space(16.0);
            p.add_gap(6.0);
            let y = p.cursor_y;
            p.push_item(DrawItem::Line {
                x1: ctx.x,
                y1: y,
                x2: ctx.x + ctx.width,
                y2: y,
                color: COLOR_BORDER,
                width: 0.75,
            });
            p.cursor_y = y + 10.0;
        }
        Block::Table {
            alignments,
            head,
            rows,
        } => {
            if let Some((mx, mk)) = marker.take() {
                draw_list_marker(mx, p.cursor_y, &mk, ctx, p, fonts);
            }
            layout_table(alignments, head, rows, ctx, p, fonts);
        }
        Block::DisplayMath { tex } => {
            if let Some((mx, mk)) = marker.take() {
                draw_list_marker(mx, p.cursor_y, &mk, ctx, p, fonts);
            }
            layout_display_math(tex, ctx, p, fonts);
        }
    }
}

fn layout_heading(
    level: u8,
    id: &str,
    content: &[Inline],
    ctx: LayoutContext,
    p: &mut Paginator,
    fonts: &mut FontStore,
) {
    let lvl = level.clamp(1, 6);
    let (font_size, line_height, top_gap, bottom_gap, has_rule) = match lvl {
        1 => (21.0, 26.0, 14.0, 8.0, true),
        2 => (16.5, 21.0, 12.0, 7.0, true),
        3 => (13.5, 18.0, 10.0, 5.0, false),
        4 => (11.5, 16.0, 8.0, 4.0, false),
        5 => (10.5, 15.0, 7.0, 4.0, false),
        _ => (10.0, 14.5, 6.0, 4.0, false),
    };

    let style = TextStyle {
        font_size,
        line_height,
        color: if lvl >= 6 || ctx.muted {
            COLOR_MUTED
        } else {
            COLOR_INK
        },
        bold: true,
        ..TextStyle::body()
    };

    let lines = fonts.shape_inlines(content, &style, ctx.width);
    let text_h: f32 = lines.iter().map(|l| l.height).sum::<f32>().max(line_height);
    let rule_extra = if has_rule { 5.0 } else { 0.0 };
    let heading_total_h = text_h + rule_extra + bottom_gap;

    // keep_with_next: never orphan a heading at the bottom of a page.
    let top_needed = if p.at_page_top() { 0.0 } else { top_gap };
    if !p.at_page_top() && p.remaining() < top_needed + heading_total_h + MIN_HEADING_FOLLOW_PT {
        p.new_page();
    } else if !p.at_page_top() {
        p.add_gap(top_gap);
    }

    let start_y = p.cursor_y;
    let page_index = p.current_page_idx();
    if !id.is_empty() {
        p.register_anchor(id.to_owned(), ctx.x, start_y);
    }
    let title = plain_text_of_inlines(content);
    if !title.is_empty() {
        p.outline.push(OutlineEntry {
            level: lvl,
            title,
            page_index,
            x: ctx.x,
            y: start_y,
        });
    }

    for line in lines {
        p.ensure_space(line.height);
        let h = line.height;
        let y = p.cursor_y;
        p.place_shaped_line(ctx.x, y, line);
        p.cursor_y += h;
    }

    if has_rule {
        let rule_y = p.cursor_y + 2.5;
        p.push_item(DrawItem::Line {
            x1: ctx.x,
            y1: rule_y,
            x2: ctx.x + ctx.width,
            y2: rule_y,
            color: COLOR_BORDER,
            width: 0.75,
        });
        p.cursor_y = rule_y + 2.5;
    }

    p.add_gap(bottom_gap);
}

fn layout_paragraph(
    inlines: &[Inline],
    ctx: LayoutContext,
    p: &mut Paginator,
    fonts: &mut FontStore,
    mut marker: Option<(f32, ListMarker)>,
) {
    let style = ctx.text_style();
    let lines = fonts.shape_inlines(inlines, &style, ctx.width);
    if lines.is_empty() {
        if let Some((mx, mk)) = marker.take() {
            draw_list_marker(mx, p.cursor_y, &mk, ctx, p, fonts);
        }
        return;
    }

    // Orphan prevention: if >= 2 lines and only 1 fits on current page, break before starting.
    if lines.len() >= 2 && !p.at_page_top() {
        let first_two = lines[0].height + lines[1].height;
        if p.remaining() < first_two {
            p.new_page();
        }
    }

    let total = lines.len();
    for (i, line) in lines.into_iter().enumerate() {
        // Widow prevention: when 2 lines remain and only 1 fits, move both to next page.
        if total >= 3 && i + 2 == total && !p.at_page_top() && p.remaining() < line.height * 2.0 {
            p.new_page();
        } else {
            p.ensure_space(line.height);
        }

        let y = p.cursor_y;
        if i == 0
            && let Some((mx, mk)) = marker.take()
        {
            draw_list_marker(mx, y, &mk, ctx, p, fonts);
        }
        let h = line.height;
        p.place_shaped_line(ctx.x, y, line);
        p.cursor_y += h;
    }

    p.add_gap(BLOCK_GAP);
}

fn layout_list(
    ordered: bool,
    start: u64,
    tight: bool,
    items: &[ListItem],
    ctx: LayoutContext,
    p: &mut Paginator,
    fonts: &mut FontStore,
) {
    let indent = 18.0;
    let item_ctx = LayoutContext {
        x: ctx.x + indent,
        width: (ctx.width - indent).max(20.0),
        list_depth: ctx.list_depth + 1,
        ..ctx
    };

    for (idx, item) in items.iter().enumerate() {
        let marker = if let Some(checked) = item.task {
            ListMarker::Checkbox(checked)
        } else if ordered {
            ListMarker::Text(format!("{}.", start + idx as u64))
        } else if ctx.list_depth.is_multiple_of(2) {
            ListMarker::Text("•".to_owned())
        } else {
            ListMarker::Text("◦".to_owned())
        };

        let mut pending_marker = Some((ctx.x + 2.0, marker));
        if item.blocks.is_empty() {
            if let Some((mx, mk)) = pending_marker.take() {
                p.ensure_space(ctx.base_line_height);
                draw_list_marker(mx, p.cursor_y, &mk, ctx, p, fonts);
                p.cursor_y += ctx.base_line_height;
            }
        } else {
            for (bi, block) in item.blocks.iter().enumerate() {
                layout_block(block, item_ctx, p, fonts, pending_marker.take());
                // Tighten spacing between blocks inside tight lists.
                if tight && bi + 1 == item.blocks.len() && idx + 1 < items.len() {
                    // Undo half of the paragraph gap for tight lists.
                    p.cursor_y = (p.cursor_y - BLOCK_GAP * 0.6).max(p.spec.margin_top_pt);
                }
            }
        }
    }

    if ctx.list_depth == 0 {
        p.add_gap(BLOCK_GAP * 0.5);
    }
}

fn draw_list_marker(
    x: f32,
    y: f32,
    marker: &ListMarker,
    ctx: LayoutContext,
    p: &mut Paginator,
    fonts: &mut FontStore,
) {
    match marker {
        ListMarker::Text(label) => {
            let style = TextStyle {
                color: if ctx.muted { COLOR_MUTED } else { COLOR_INK },
                font_size: ctx.base_font_size,
                line_height: ctx.base_line_height,
                ..TextStyle::body()
            };
            let lines = fonts.shape_plain(label, &style, 16.0);
            if let Some(line) = lines.into_iter().next() {
                p.place_shaped_line(x, y, line);
            }
        }
        ListMarker::Checkbox(checked) => {
            let box_size = 8.5;
            let box_y = y + (ctx.base_line_height - box_size) * 0.42;
            p.push_item(DrawItem::Rect {
                x,
                y: box_y,
                width: box_size,
                height: box_size,
                fill: Some(if *checked { COLOR_LINK } else { COLOR_SURFACE }),
                stroke: Some((if *checked { COLOR_LINK } else { COLOR_MUTED }, 0.85)),
            });
            if *checked {
                // Crisp vector checkmark inside the box.
                let white = Rgb::new(255, 255, 255);
                p.push_item(DrawItem::Line {
                    x1: x + 1.8,
                    y1: box_y + 4.4,
                    x2: x + 3.6,
                    y2: box_y + 6.4,
                    color: white,
                    width: 1.25,
                });
                p.push_item(DrawItem::Line {
                    x1: x + 3.6,
                    y1: box_y + 6.4,
                    x2: x + 6.8,
                    y2: box_y + 2.3,
                    color: white,
                    width: 1.25,
                });
            }
        }
    }
}

fn layout_code_block(
    code: &str,
    ctx: LayoutContext,
    p: &mut Paginator,
    fonts: &mut FontStore,
    muted: bool,
) {
    let pad_x = 9.0;
    let pad_y = 7.0;
    let inner_w = (ctx.width - 2.0 * pad_x).max(20.0);
    let color = if muted || ctx.muted {
        COLOR_MUTED
    } else {
        COLOR_INK
    };
    let style = TextStyle::monospace(CODE_FONT_SIZE, CODE_LINE_HEIGHT, color);

    let trimmed = code.strip_suffix('\n').unwrap_or(code);
    let mut shaped_lines: Vec<ShapedLine> = Vec::new();
    for raw_line in trimmed.split('\n') {
        if raw_line.is_empty() {
            shaped_lines.push(ShapedLine {
                width: 0.0,
                height: CODE_LINE_HEIGHT,
                text: String::new(),
                glyph_runs: Vec::new(),
                code_pills: Vec::new(),
                decorations: Vec::new(),
                links: Vec::new(),
                inline_svgs: Vec::new(),
                anchors: Vec::new(),
            });
        } else {
            let mut wrapped = fonts.shape_plain(raw_line, &style, inner_w);
            if wrapped.is_empty() {
                shaped_lines.push(ShapedLine {
                    width: 0.0,
                    height: CODE_LINE_HEIGHT,
                    text: String::new(),
                    glyph_runs: Vec::new(),
                    code_pills: Vec::new(),
                    decorations: Vec::new(),
                    links: Vec::new(),
                    inline_svgs: Vec::new(),
                    anchors: Vec::new(),
                });
            } else {
                shaped_lines.append(&mut wrapped);
            }
        }
    }

    if shaped_lines.is_empty() {
        return;
    }

    let mut idx = 0;
    while idx < shaped_lines.len() {
        let min_slice = pad_y * 2.0 + shaped_lines[idx].height;
        p.ensure_space(min_slice);
        let avail_text_h = (p.remaining() - pad_y * 2.0).max(shaped_lines[idx].height);

        let start = idx;
        let mut text_h = 0.0;
        while idx < shaped_lines.len()
            && (idx == start || text_h + shaped_lines[idx].height <= avail_text_h)
        {
            text_h += shaped_lines[idx].height;
            idx += 1;
        }

        let box_y = p.cursor_y;
        let box_h = text_h + pad_y * 2.0;
        p.push_item(DrawItem::Rect {
            x: ctx.x,
            y: box_y,
            width: ctx.width,
            height: box_h,
            fill: Some(COLOR_SURFACE),
            stroke: Some((COLOR_BORDER, 0.75)),
        });

        let mut line_y = box_y + pad_y;
        for line in &shaped_lines[start..idx] {
            let h = line.height;
            p.place_shaped_line(ctx.x + pad_x, line_y, line.clone());
            line_y += h;
        }
        p.cursor_y = box_y + box_h;

        if idx < shaped_lines.len() {
            p.new_page();
        }
    }

    p.add_gap(BLOCK_GAP);
}

fn layout_table(
    alignments: &[Alignment],
    head: &[Vec<Inline>],
    rows: &[Vec<Vec<Inline>>],
    ctx: LayoutContext,
    p: &mut Paginator,
    fonts: &mut FontStore,
) {
    let num_cols = head.len().max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if num_cols == 0 {
        return;
    }

    let pad_x = 6.0;
    let pad_y = 4.5;
    let cell_font_size = 9.5;
    let cell_line_height = 14.0;

    let head_style = TextStyle {
        font_size: cell_font_size,
        line_height: cell_line_height,
        color: if ctx.muted { COLOR_MUTED } else { COLOR_INK },
        bold: true,
        ..TextStyle::body()
    };
    let body_style = TextStyle {
        font_size: cell_font_size,
        line_height: cell_line_height,
        color: if ctx.muted { COLOR_MUTED } else { COLOR_INK },
        ..TextStyle::body()
    };

    // Measure natural column widths to allocate proportional widths within ctx.width.
    let mut col_natural = vec![24.0_f32; num_cols];
    for (c, cell) in head.iter().enumerate() {
        let w = fonts.measure_inlines_unwrapped(cell, &head_style) + pad_x * 2.0;
        col_natural[c] = col_natural[c].max(w);
    }
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            if c < num_cols {
                let w = fonts.measure_inlines_unwrapped(cell, &body_style) + pad_x * 2.0;
                col_natural[c] = col_natural[c].max(w);
            }
        }
    }

    let min_col = (ctx.width / (num_cols as f32 * 2.5)).clamp(28.0, 56.0);
    let col_widths = distribute_column_widths(&col_natural, ctx.width, min_col);

    struct ShapedRow {
        cells: Vec<Vec<ShapedLine>>,
        height: f32,
    }

    let shape_row =
        |cells: &[Vec<Inline>], style: &TextStyle, fonts: &mut FontStore| -> ShapedRow {
            let mut shaped_cells = Vec::with_capacity(num_cols);
            let mut max_h = cell_line_height;
            for (c, &col_w) in col_widths.iter().enumerate() {
                let inner_w = (col_w - pad_x * 2.0).max(10.0);
                let lines = cells
                    .get(c)
                    .map(|inlines| fonts.shape_inlines(inlines, style, inner_w))
                    .unwrap_or_default();
                let h: f32 = lines.iter().map(|l| l.height).sum();
                max_h = max_h.max(h);
                shaped_cells.push(lines);
            }
            ShapedRow {
                cells: shaped_cells,
                height: max_h + pad_y * 2.0,
            }
        };

    let shaped_head = if !head.is_empty() {
        Some(shape_row(head, &head_style, fonts))
    } else {
        None
    };

    let shaped_rows: Vec<ShapedRow> = rows
        .iter()
        .map(|r| shape_row(r, &body_style, fonts))
        .collect();

    let draw_row = |row: &ShapedRow, is_header: bool, p: &mut Paginator| {
        let row_y = p.cursor_y;
        let mut col_x = ctx.x;
        // 1. Backgrounds and borders first.
        for &col_w in &col_widths {
            p.push_item(DrawItem::Rect {
                x: col_x,
                y: row_y,
                width: col_w,
                height: row.height,
                fill: if is_header { Some(COLOR_SURFACE) } else { None },
                stroke: Some((COLOR_BORDER, 0.6)),
            });
            col_x += col_w;
        }
        // 2. Cell text lines with column alignment.
        col_x = ctx.x;
        for (c, lines) in row.cells.iter().enumerate() {
            let col_w = col_widths[c];
            let inner_w = (col_w - pad_x * 2.0).max(10.0);
            let align = alignments.get(c).copied().unwrap_or(Alignment::None);
            let mut ly = row_y + pad_y;
            for line in lines {
                let dx = match align {
                    Alignment::Center => ((inner_w - line.width) * 0.5).max(0.0),
                    Alignment::Right => (inner_w - line.width).max(0.0),
                    Alignment::Left | Alignment::None => 0.0,
                };
                let h = line.height;
                p.place_shaped_line(col_x + pad_x + dx, ly, line.clone());
                ly += h;
            }
            col_x += col_w;
        }
        p.cursor_y = row_y + row.height;
    };

    // Avoid stranding the header row alone at the bottom of a page.
    if let Some(hdr) = &shaped_head {
        let first_body_h = shaped_rows.first().map(|r| r.height).unwrap_or(0.0);
        p.ensure_space(hdr.height + first_body_h);
        draw_row(hdr, true, p);
    }

    for row in &shaped_rows {
        if !p.at_page_top() && p.remaining() < row.height {
            p.new_page();
            if let Some(hdr) = &shaped_head {
                draw_row(hdr, true, p);
            }
        }
        draw_row(row, false, p);
    }

    p.add_gap(BLOCK_GAP);
}

fn distribute_column_widths(natural: &[f32], total_width: f32, min_col: f32) -> Vec<f32> {
    let n = natural.len();
    if n == 0 {
        return Vec::new();
    }
    let eff_min = min_col.min(total_width / n as f32);
    let sum: f32 = natural.iter().sum();
    if sum <= 0.0 {
        return vec![total_width / n as f32; n];
    }

    let mut widths: Vec<f32> = natural
        .iter()
        .map(|&w| (w / sum * total_width).max(eff_min))
        .collect();
    let adjusted_sum: f32 = widths.iter().sum();
    if adjusted_sum > 0.0 {
        let scale = total_width / adjusted_sum;
        for w in &mut widths {
            *w *= scale;
        }
    }
    widths
}

fn layout_display_math(tex: &str, ctx: LayoutContext, p: &mut Paginator, fonts: &mut FontStore) {
    let color = if ctx.muted { COLOR_MUTED } else { COLOR_INK };
    if let Some(svg_str) = math::render_svg_with_color(tex, true, 16, color.as_tuple())
        && let Some(graphic) = SvgGraphic::from_str(&svg_str)
    {
        let max_h = (p.spec.content_height() * 0.8).max(40.0);
        let scale = (ctx.width / graphic.width)
            .min(max_h / graphic.height)
            .min(1.0);
        let draw_w = (graphic.width * scale).max(1.0);
        let draw_h = (graphic.height * scale).max(1.0);

        p.ensure_space(draw_h + 6.0);
        let draw_x = ctx.x + ((ctx.width - draw_w) * 0.5).max(0.0);
        let draw_y = p.cursor_y + 3.0;
        p.push_item(DrawItem::Svg {
            x: draw_x,
            y: draw_y,
            width: draw_w,
            height: draw_h,
            graphic,
        });
        p.cursor_y = draw_y + draw_h + 3.0;
        p.add_gap(BLOCK_GAP);
        return;
    }

    layout_code_block(&format!("$${tex}$$"), ctx, p, fonts, false);
}

fn extract_standalone_images(inlines: &[Inline]) -> Option<Vec<(&str, &str, &ImageAsset)>> {
    let mut images = Vec::new();
    for inline in inlines {
        match inline {
            Inline::Image {
                alt, dest, asset, ..
            } => images.push((alt.as_str(), dest.as_str(), asset)),
            Inline::Text(t) if t.trim().is_empty() => {}
            Inline::SoftBreak | Inline::HardBreak => {}
            _ => return None,
        }
    }
    if images.is_empty() {
        None
    } else {
        Some(images)
    }
}

fn layout_block_image(
    alt: &str,
    dest: &str,
    asset: &ImageAsset,
    ctx: LayoutContext,
    p: &mut Paginator,
    fonts: &mut FontStore,
) {
    let max_w = ctx.width;
    let max_h = (p.spec.content_height() * 0.85).max(40.0);

    match asset {
        ImageAsset::Inline { mime, bytes } => {
            if *mime == "image/svg+xml" {
                if let Some(graphic) = SvgGraphic::from_bytes(bytes) {
                    let (draw_w, draw_h) =
                        fit_dimensions(graphic.width, graphic.height, max_w, max_h);
                    p.ensure_space(draw_h);
                    let draw_x = ctx.x + ((ctx.width - draw_w) * 0.5).max(0.0);
                    let draw_y = p.cursor_y;
                    p.push_item(DrawItem::Svg {
                        x: draw_x,
                        y: draw_y,
                        width: draw_w,
                        height: draw_h,
                        graphic,
                    });
                    p.cursor_y = draw_y + draw_h;
                    p.add_gap(BLOCK_GAP);
                    return;
                }
            } else if let Some(decoded) = decode_raster_image(mime, bytes) {
                let (pw, ph) = decoded.px_dimensions();
                // Convert CSS px (96 DPI) to points (72 DPI).
                let natural_w = (pw as f32 * 0.75).max(1.0);
                let natural_h = (ph as f32 * 0.75).max(1.0);
                let (draw_w, draw_h) = fit_dimensions(natural_w, natural_h, max_w, max_h);
                p.ensure_space(draw_h);
                let draw_x = ctx.x + ((ctx.width - draw_w) * 0.5).max(0.0);
                let draw_y = p.cursor_y;
                p.push_item(DrawItem::Image {
                    x: draw_x,
                    y: draw_y,
                    width: draw_w,
                    height: draw_h,
                    image: decoded,
                });
                p.cursor_y = draw_y + draw_h;
                p.add_gap(BLOCK_GAP);
                return;
            }
            let label = if alt.is_empty() { dest } else { alt };
            layout_image_placeholder(
                &format!("[Image unavailable: {label} (decode failed)]"),
                ctx,
                p,
                fonts,
            );
        }
        ImageAsset::Remote { url } => {
            let label = if alt.is_empty() { url.as_str() } else { alt };
            layout_image_placeholder(&format!("[Remote image: {label}]"), ctx, p, fonts);
        }
        ImageAsset::Missing {
            dest: mdest,
            reason,
        } => {
            let label = if alt.is_empty() { mdest.as_str() } else { alt };
            layout_image_placeholder(
                &format!("[Image unavailable: {label} ({reason})]"),
                ctx,
                p,
                fonts,
            );
        }
    }
}

fn layout_image_placeholder(
    text: &str,
    ctx: LayoutContext,
    p: &mut Paginator,
    fonts: &mut FontStore,
) {
    let pad_x = 10.0;
    let pad_y = 7.0;
    let style = TextStyle {
        font_size: SMALL_FONT_SIZE,
        line_height: SMALL_LINE_HEIGHT,
        color: COLOR_MUTED,
        italic: true,
        ..TextStyle::body()
    };
    let lines = fonts.shape_plain(text, &style, (ctx.width - pad_x * 2.0).max(20.0));
    let text_h: f32 = lines
        .iter()
        .map(|l| l.height)
        .sum::<f32>()
        .max(SMALL_LINE_HEIGHT);
    let box_h = text_h + pad_y * 2.0;

    p.ensure_space(box_h);
    let box_y = p.cursor_y;
    p.push_item(DrawItem::Rect {
        x: ctx.x,
        y: box_y,
        width: ctx.width,
        height: box_h,
        fill: Some(COLOR_SURFACE),
        stroke: Some((COLOR_BORDER, 0.75)),
    });
    let mut ly = box_y + pad_y;
    for line in lines {
        let h = line.height;
        p.place_shaped_line(ctx.x + pad_x, ly, line);
        ly += h;
    }
    p.cursor_y = box_y + box_h;
    p.add_gap(BLOCK_GAP);
}

fn fit_dimensions(w: f32, h: f32, max_w: f32, max_h: f32) -> (f32, f32) {
    if w <= 0.0 || h <= 0.0 {
        return (1.0, 1.0);
    }
    let scale = (max_w / w).min(max_h / h).min(1.0);
    ((w * scale).max(1.0), (h * scale).max(1.0))
}

fn decode_raster_image(mime: &str, bytes: &[u8]) -> Option<DecodedImage> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC);

    let (format, krilla_fmt) = match mime {
        "image/png" => (ImageFormat::Png, Some(RasterFormat::Png)),
        "image/jpeg" => (ImageFormat::Jpeg, Some(RasterFormat::Jpeg)),
        "image/gif" => (ImageFormat::Gif, Some(RasterFormat::Gif)),
        "image/webp" => (ImageFormat::WebP, Some(RasterFormat::WebP)),
        "image/bmp" => (ImageFormat::Bmp, None),
        _ => return None,
    };

    if let Some(rfmt) = krilla_fmt {
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        reader.limits(limits);
        let (px_width, px_height) = reader.into_dimensions().ok()?;
        if px_width == 0 || px_height == 0 {
            return None;
        }
        return Some(DecodedImage::Encoded {
            format: rfmt,
            bytes: bytes.to_vec(),
            px_width,
            px_height,
        });
    }

    // BMP and any non-native format: decode to RGBA8 via `image`.
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let dyn_img = reader.decode().ok()?;
    let rgba = dyn_img.to_rgba8();
    let (px_width, px_height) = rgba.dimensions();
    if px_width == 0 || px_height == 0 {
        return None;
    }
    Some(DecodedImage::Rgba {
        rgba: rgba.into_raw(),
        px_width,
        px_height,
    })
}

fn layout_footnotes(
    footnotes: &[FootnoteDef],
    ctx: LayoutContext,
    p: &mut Paginator,
    fonts: &mut FontStore,
) {
    p.add_gap(12.0);
    p.ensure_space(28.0);
    let sep_y = p.cursor_y;
    p.push_item(DrawItem::Line {
        x1: ctx.x,
        y1: sep_y,
        x2: ctx.x + ctx.width * 0.35,
        y2: sep_y,
        color: COLOR_BORDER,
        width: 0.75,
    });
    p.cursor_y = sep_y + 10.0;

    let fn_ctx = LayoutContext {
        x: ctx.x + 20.0,
        width: (ctx.width - 20.0).max(20.0),
        muted: true,
        list_depth: 0,
        base_font_size: SMALL_FONT_SIZE,
        base_line_height: SMALL_LINE_HEIGHT,
    };

    for def in footnotes {
        p.ensure_space(SMALL_LINE_HEIGHT);
        let anchor_y = p.cursor_y;
        p.register_anchor(format!("fn-{}", def.number), ctx.x, anchor_y);

        let marker = ListMarker::Text(format!("{}.", def.number));
        let mut pending_marker = Some((ctx.x, marker));

        let backref = Inline::Link {
            dest: format!("#fnref-{}", def.number),
            title: String::new(),
            content: vec![Inline::Text("↩".to_owned())],
        };

        if let Some((last, init)) = def.blocks.split_last() {
            for b in init {
                layout_block(b, fn_ctx, p, fonts, pending_marker.take());
            }
            match last {
                Block::Paragraph(inlines) => {
                    let mut extended = inlines.clone();
                    extended.push(Inline::Text(" ".to_owned()));
                    extended.push(backref);
                    layout_paragraph(&extended, fn_ctx, p, fonts, pending_marker.take());
                }
                other => {
                    layout_block(other, fn_ctx, p, fonts, pending_marker.take());
                    layout_paragraph(&[backref], fn_ctx, p, fonts, None);
                }
            }
        } else if let Some((mx, mk)) = pending_marker.take() {
            draw_list_marker(mx, p.cursor_y, &mk, fn_ctx, p, fonts);
            layout_paragraph(&[backref], fn_ctx, p, fonts, None);
        }
    }
}

fn plain_text_of_inlines(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            Inline::Text(s) | Inline::Code(s) | Inline::RawHtml(s) => out.push_str(s),
            Inline::Emphasis(c) | Inline::Strong(c) | Inline::Strikethrough(c) => {
                out.push_str(&plain_text_of_inlines(c));
            }
            Inline::Link { content, .. } => out.push_str(&plain_text_of_inlines(content)),
            Inline::Image { alt, .. } => out.push_str(alt),
            Inline::FootnoteRef { number, .. } => {
                out.push('[');
                out.push_str(&number.to_string());
                out.push(']');
            }
            Inline::Math { tex, .. } => out.push_str(tex),
            Inline::SoftBreak | Inline::HardBreak => out.push(' '),
        }
    }
    out.trim().to_owned()
}
