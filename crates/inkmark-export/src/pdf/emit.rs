use std::io::Cursor;
use std::sync::Arc;

use image::{ImageFormat, ImageReader, Limits};
use krilla::Data;
use krilla::Document;
use krilla::action::{Action, LinkAction};
use krilla::annotation::{Annotation, LinkAnnotation, Target};
use krilla::destination::XyzDestination;
use krilla::geom::{PathBuilder, Point, Rect, Size, Transform};
use krilla::image::Image;
use krilla::metadata::Metadata;
use krilla::outline::{Outline, OutlineNode};
use krilla::page::PageSettings;
use krilla::paint::{Fill, Paint, Stroke};
use krilla::surface::Surface;
use krilla::text::KrillaGlyph;

use super::fonts::{FontStore, LinkTarget, ShapedLine, TextStyle, is_safe_external_url};
use super::layout::{DecodedImage, DrawItem, LaidOutDocument, OutlineEntry, RasterFormat};
use super::{COLOR_MUTED, COLOR_SURFACE, PdfError, PdfOptions, Rgb};
use crate::model::ExportDoc;

const MAX_FALLBACK_DIM: u32 = 16_384;
const MAX_FALLBACK_ALLOC: u64 = 64 * 1024 * 1024;

pub(crate) fn emit_pdf(
    doc: &ExportDoc,
    laid_out: &LaidOutDocument,
    opts: &PdfOptions,
    fonts: &mut FontStore,
) -> Result<Vec<u8>, PdfError> {
    let mut document = Document::new();

    let mut metadata = Metadata::new().creator("inkmark".to_owned());
    if let Some(title) = &doc.title {
        metadata = metadata.title(title.clone());
    }
    document.set_metadata(metadata);

    let total_pages = laid_out.pages.len();
    for (page_idx, laid_page) in laid_out.pages.iter().enumerate() {
        let settings =
            PageSettings::from_wh(laid_page.width_pt, laid_page.height_pt).ok_or_else(|| {
                PdfError::InvalidPageSpec(format!(
                    "krilla rejected page dimensions {}x{}",
                    laid_page.width_pt, laid_page.height_pt
                ))
            })?;
        let mut page = document.start_page_with(settings);
        let mut surface = page.surface();

        for item in &laid_page.items {
            draw_item(&mut surface, item, fonts);
        }

        if opts.show_page_numbers {
            draw_page_number(
                &mut surface,
                page_idx + 1,
                total_pages,
                laid_page.width_pt,
                laid_page.height_pt,
                opts.page.margin_bottom_pt,
                fonts,
            );
        }

        surface.finish();

        for link in &laid_page.links {
            let Some(rect) = Rect::from_xywh(link.x, link.y, link.width, link.height) else {
                continue;
            };
            let target = match &link.target {
                LinkTarget::External(url) if is_safe_external_url(url) => {
                    Target::Action(Action::Link(LinkAction::new(url.clone())))
                }
                LinkTarget::External(_) => continue,
                LinkTarget::Internal(anchor_id) => {
                    let Some(pos) = resolve_internal_anchor(&laid_out.anchors, anchor_id) else {
                        continue;
                    };
                    Target::Destination(
                        XyzDestination::new(pos.page_index, Point::from_xy(pos.x, pos.y)).into(),
                    )
                }
            };
            page.add_annotation(Annotation::new_link(
                LinkAnnotation::new(rect, target),
                None,
            ));
        }

        page.finish();
    }

    if !laid_out.outline.is_empty() {
        document.set_outline(build_outline(&laid_out.outline));
    }

    document
        .finish()
        .map_err(|err| PdfError::Render(format!("{err:?}")))
}

pub(super) fn resolve_internal_anchor<'a>(
    anchors: &'a std::collections::HashMap<String, super::layout::AnchorPos>,
    raw_id: &str,
) -> Option<&'a super::layout::AnchorPos> {
    if let Some(pos) = anchors.get(raw_id) {
        return Some(pos);
    }
    let decoded = crate::build::percent_decode(raw_id);
    if let Some(pos) = anchors.get(&decoded) {
        return Some(pos);
    }
    let lower = decoded.to_lowercase();
    if let Some(pos) = anchors.get(&lower) {
        return Some(pos);
    }
    let slug = inkmark_parse::slug(&decoded);
    if !slug.is_empty() {
        return anchors.get(&slug);
    }
    None
}

fn draw_item(surface: &mut Surface<'_>, item: &DrawItem, fonts: &mut FontStore) {
    match item {
        DrawItem::Rect {
            x,
            y,
            width,
            height,
            fill,
            stroke,
        } => {
            draw_rect(surface, *x, *y, *width, *height, *fill, *stroke);
        }
        DrawItem::Line {
            x1,
            y1,
            x2,
            y2,
            color,
            width,
        } => {
            draw_line(surface, *x1, *y1, *x2, *y2, *color, *width);
        }
        DrawItem::TextLine { x, y, line } => {
            draw_text_line(surface, *x, *y, line, fonts);
        }
        DrawItem::Svg {
            x,
            y,
            width,
            height,
            graphic,
        } => {
            graphic.draw(surface, *x, *y, *width, *height);
        }
        DrawItem::Image {
            x,
            y,
            width,
            height,
            image,
        } => {
            if let Some(kimg) = to_krilla_image(image)
                && let Some(size) = Size::from_wh(*width, *height)
            {
                surface.push_transform(&Transform::from_translate(*x, *y));
                surface.draw_image(kimg, size);
                surface.pop();
            }
        }
    }
}

fn draw_text_line(
    surface: &mut Surface<'_>,
    x: f32,
    y: f32,
    line: &ShapedLine,
    fonts: &mut FontStore,
) {
    for pill in &line.code_pills {
        draw_rect(
            surface,
            x + pill.x,
            y + pill.y,
            pill.width,
            pill.height,
            Some(COLOR_SURFACE),
            None,
        );
    }

    surface.set_stroke(None);
    for run in &line.glyph_runs {
        let Some(kfont) = fonts.krilla_font(run.font_id) else {
            continue;
        };
        let glyphs: Vec<KrillaGlyph> = run.glyphs.iter().map(|g| g.to_krilla()).collect();
        surface.set_fill(Some(Fill {
            paint: Paint::from(run.color.to_krilla()),
            ..Default::default()
        }));
        surface.draw_glyphs(
            Point::from_xy(x + run.x, y + run.baseline_y),
            &glyphs,
            kfont,
            &line.text,
            run.font_size,
            false,
        );
    }

    for svg_item in &line.inline_svgs {
        svg_item.graphic.draw(
            surface,
            x + svg_item.x,
            y + svg_item.y,
            svg_item.width,
            svg_item.height,
        );
    }

    for dec in &line.decorations {
        draw_line(
            surface,
            x + dec.x1,
            y + dec.y,
            x + dec.x2,
            y + dec.y,
            dec.color,
            dec.width,
        );
    }
}

fn draw_page_number(
    surface: &mut Surface<'_>,
    page_num: usize,
    total_pages: usize,
    page_w: f32,
    page_h: f32,
    margin_bottom: f32,
    fonts: &mut FontStore,
) {
    let label = format!("{page_num} / {total_pages}");
    let style = TextStyle {
        font_size: 8.5,
        line_height: 12.0,
        color: COLOR_MUTED,
        ..TextStyle::body()
    };
    let lines = fonts.shape_plain(&label, &style, page_w);
    if let Some(line) = lines.into_iter().next() {
        let x = ((page_w - line.width) * 0.5).max(0.0);
        let y = (page_h - (margin_bottom * 0.55).max(14.0)).clamp(0.0, (page_h - 12.0).max(0.0));
        draw_text_line(surface, x, y, &line, fonts);
    }
}

fn draw_rect(
    surface: &mut Surface<'_>,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    fill: Option<Rgb>,
    stroke: Option<(Rgb, f32)>,
) {
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let Some(rect) = Rect::from_xywh(x, y, width, height) else {
        return;
    };
    let mut pb = PathBuilder::new();
    pb.push_rect(rect);
    let Some(path) = pb.finish() else {
        return;
    };
    surface.set_fill(fill.map(|c| Fill {
        paint: Paint::from(c.to_krilla()),
        ..Default::default()
    }));
    surface.set_stroke(stroke.map(|(c, w)| Stroke {
        paint: Paint::from(c.to_krilla()),
        width: w,
        ..Default::default()
    }));
    surface.draw_path(&path);
}

fn draw_line(
    surface: &mut Surface<'_>,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    color: Rgb,
    width: f32,
) {
    let mut pb = PathBuilder::new();
    pb.move_to(x1, y1);
    pb.line_to(x2, y2);
    let Some(path) = pb.finish() else {
        return;
    };
    surface.set_fill(None);
    surface.set_stroke(Some(Stroke {
        paint: Paint::from(color.to_krilla()),
        width,
        ..Default::default()
    }));
    surface.draw_path(&path);
}

fn to_krilla_image(image: &DecodedImage) -> Option<Image> {
    match image {
        DecodedImage::Encoded { format, bytes, .. } => {
            let data: Data = Arc::new(bytes.clone()).into();
            let direct = match format {
                RasterFormat::Png => Image::from_png(data, true),
                RasterFormat::Jpeg => Image::from_jpeg(data, true),
                RasterFormat::Gif => Image::from_gif(data, true),
                RasterFormat::WebP => Image::from_webp(data, true),
            };
            if let Ok(img) = direct {
                return Some(img);
            }
            let img_fmt = match format {
                RasterFormat::Png => ImageFormat::Png,
                RasterFormat::Jpeg => ImageFormat::Jpeg,
                RasterFormat::Gif => ImageFormat::Gif,
                RasterFormat::WebP => ImageFormat::WebP,
            };
            let mut limits = Limits::default();
            limits.max_image_width = Some(MAX_FALLBACK_DIM);
            limits.max_image_height = Some(MAX_FALLBACK_DIM);
            limits.max_alloc = Some(MAX_FALLBACK_ALLOC);
            let mut reader = ImageReader::with_format(Cursor::new(bytes), img_fmt);
            reader.limits(limits);
            let rgba = reader.decode().ok()?.to_rgba8();
            let (w, h) = rgba.dimensions();
            Some(Image::from_rgba8(rgba.into_raw(), w, h))
        }
        DecodedImage::Rgba {
            rgba,
            px_width,
            px_height,
        } => Some(Image::from_rgba8(rgba.clone(), *px_width, *px_height)),
    }
}

fn build_outline(entries: &[OutlineEntry]) -> Outline {
    let mut outline = Outline::new();
    let mut stack: Vec<(u8, OutlineNode)> = Vec::new();

    for entry in entries {
        let node = OutlineNode::new(
            entry.title.clone(),
            XyzDestination::new(entry.page_index, Point::from_xy(entry.x, entry.y)),
        );
        while let Some((top_level, _)) = stack.last() {
            if *top_level >= entry.level {
                let (_, finished) = stack.pop().expect("checked non-empty");
                if let Some((_, parent)) = stack.last_mut() {
                    parent.push_child(finished);
                } else {
                    outline.push_child(finished);
                }
            } else {
                break;
            }
        }
        stack.push((entry.level, node));
    }

    while let Some((_, finished)) = stack.pop() {
        if let Some((_, parent)) = stack.last_mut() {
            parent.push_child(finished);
        } else {
            outline.push_child(finished);
        }
    }

    outline
}
