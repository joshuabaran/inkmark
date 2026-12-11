use std::io::Read;

use flate2::read::GzDecoder;
use krilla::color::rgb;
use krilla::geom::{PathBuilder, Size, Transform};
use krilla::image::Image;
use krilla::num::NormalizedF32;
use krilla::paint::{Fill, FillRule, LineCap, LineJoin, Paint, Stroke};
use krilla::surface::Surface;
use resvg::{tiny_skia, usvg};

const MAX_SVG_UNCOMPRESSED_BYTES: u64 = 32 * 1024 * 1024;
const MAX_RASTER_SIDE_PX: u32 = 2048;
const RASTER_SCALE: f32 = 3.0;

#[derive(Clone, Debug)]
pub(crate) struct SvgGraphic {
    pub width: f32,
    pub height: f32,
    content: SvgContent,
}

#[derive(Clone, Debug)]
enum SvgContent {
    Vector(Vec<VectorNode>),
    Raster {
        rgba: Vec<u8>,
        px_width: u32,
        px_height: u32,
    },
}

#[derive(Clone, Debug)]
enum VectorNode {
    Group {
        transform: [f32; 6],
        opacity: f32,
        children: Vec<VectorNode>,
    },
    Path {
        segments: Vec<PathSeg>,
        fill: Option<VectorFill>,
        stroke: Option<VectorStroke>,
    },
}

#[derive(Clone, Copy, Debug)]
enum PathSeg {
    MoveTo(f32, f32),
    LineTo(f32, f32),
    QuadTo(f32, f32, f32, f32),
    CubicTo(f32, f32, f32, f32, f32, f32),
    Close,
}

#[derive(Clone, Copy, Debug)]
struct VectorFill {
    color: (u8, u8, u8),
    opacity: f32,
    even_odd: bool,
}

#[derive(Clone, Copy, Debug)]
struct VectorStroke {
    color: (u8, u8, u8),
    width: f32,
    miter_limit: f32,
    line_cap: VectorLineCap,
    line_join: VectorLineJoin,
    opacity: f32,
}

#[derive(Clone, Copy, Debug)]
enum VectorLineCap {
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug)]
enum VectorLineJoin {
    Miter,
    Round,
    Bevel,
}

impl SvgGraphic {
    /// Parses SVG or gzipped `.svgz` bytes without allowing external resource
    /// fetches. Uses pure vector paths when the tree consists only of solid
    /// paths/groups (100% of `latex-rust` output), otherwise rasterizes at high
    /// DPI with a bounded pixel size.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let inflated;
        let xml_bytes = if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
            let mut decoder = GzDecoder::new(bytes).take(MAX_SVG_UNCOMPRESSED_BYTES + 1);
            let mut out = Vec::new();
            decoder.read_to_end(&mut out).ok()?;
            if out.len() as u64 > MAX_SVG_UNCOMPRESSED_BYTES {
                return None;
            }
            inflated = out;
            inflated.as_slice()
        } else {
            if bytes.len() as u64 > MAX_SVG_UNCOMPRESSED_BYTES {
                return None;
            }
            bytes
        };

        let mut opts = usvg::Options::default();
        opts.image_href_resolver.resolve_string = Box::new(|_, _| None);

        let tree = usvg::Tree::from_data(xml_bytes, &opts).ok()?;
        let size = tree.size();
        let width = size.width();
        let height = size.height();
        if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
            return None;
        }

        if let Some(nodes) = extract_vector_group(tree.root()) {
            return Some(Self {
                width,
                height,
                content: SvgContent::Vector(nodes),
            });
        }

        let (rgba, px_width, px_height) = rasterize_tree(&tree, width, height)?;
        Some(Self {
            width,
            height,
            content: SvgContent::Raster {
                rgba,
                px_width,
                px_height,
            },
        })
    }

    pub(crate) fn from_str(svg: &str) -> Option<Self> {
        Self::from_bytes(svg.as_bytes())
    }

    #[cfg(test)]
    pub(crate) fn is_vector(&self) -> bool {
        matches!(self.content, SvgContent::Vector(_))
    }

    pub(crate) fn draw(
        &self,
        surface: &mut Surface<'_>,
        x: f32,
        y: f32,
        target_w: f32,
        target_h: f32,
    ) {
        if target_w <= 0.0 || target_h <= 0.0 || self.width <= 0.0 || self.height <= 0.0 {
            return;
        }
        match &self.content {
            SvgContent::Vector(nodes) => {
                let sx = target_w / self.width;
                let sy = target_h / self.height;
                let transform = Transform::from_row(sx, 0.0, 0.0, sy, x, y);
                surface.push_transform(&transform);
                draw_vector_nodes(surface, nodes);
                surface.pop();
            }
            SvgContent::Raster {
                rgba,
                px_width,
                px_height,
            } => {
                let Some(size) = Size::from_wh(target_w, target_h) else {
                    return;
                };
                let image = Image::from_rgba8(rgba.clone(), *px_width, *px_height);
                surface.push_transform(&Transform::from_translate(x, y));
                surface.draw_image(image, size);
                surface.pop();
            }
        }
    }
}

fn extract_vector_group(group: &usvg::Group) -> Option<Vec<VectorNode>> {
    let mut nodes = Vec::new();
    for child in group.children() {
        match child {
            usvg::Node::Group(g) => {
                if g.mask().is_some() || g.clip_path().is_some() || !g.filters().is_empty() {
                    return None;
                }
                let children = extract_vector_group(g)?;
                let t = g.transform();
                nodes.push(VectorNode::Group {
                    transform: [t.sx, t.ky, t.kx, t.sy, t.tx, t.ty],
                    opacity: g.opacity().get(),
                    children,
                });
            }
            usvg::Node::Path(p) => {
                if !p.is_visible() {
                    continue;
                }
                let fill = match p.fill() {
                    Some(f) => match f.paint() {
                        usvg::Paint::Color(c) => Some(VectorFill {
                            color: (c.red, c.green, c.blue),
                            opacity: f.opacity().get(),
                            even_odd: matches!(f.rule(), usvg::FillRule::EvenOdd),
                        }),
                        _ => return None,
                    },
                    None => None,
                };

                let stroke = match p.stroke() {
                    Some(s) => {
                        if s.dasharray().is_some() {
                            return None;
                        }
                        match s.paint() {
                            usvg::Paint::Color(c) => Some(VectorStroke {
                                color: (c.red, c.green, c.blue),
                                width: s.width().get(),
                                miter_limit: s.miterlimit().get(),
                                line_cap: match s.linecap() {
                                    usvg::LineCap::Butt => VectorLineCap::Butt,
                                    usvg::LineCap::Round => VectorLineCap::Round,
                                    usvg::LineCap::Square => VectorLineCap::Square,
                                },
                                line_join: match s.linejoin() {
                                    usvg::LineJoin::Miter | usvg::LineJoin::MiterClip => {
                                        VectorLineJoin::Miter
                                    }
                                    usvg::LineJoin::Round => VectorLineJoin::Round,
                                    usvg::LineJoin::Bevel => VectorLineJoin::Bevel,
                                },
                                opacity: s.opacity().get(),
                            }),
                            _ => return None,
                        }
                    }
                    None => None,
                };

                if fill.is_none() && stroke.is_none() {
                    continue;
                }

                let mut segments = Vec::new();
                for seg in p.data().segments() {
                    match seg {
                        usvg::tiny_skia_path::PathSegment::MoveTo(pt) => {
                            segments.push(PathSeg::MoveTo(pt.x, pt.y));
                        }
                        usvg::tiny_skia_path::PathSegment::LineTo(pt) => {
                            segments.push(PathSeg::LineTo(pt.x, pt.y));
                        }
                        usvg::tiny_skia_path::PathSegment::QuadTo(p1, p2) => {
                            segments.push(PathSeg::QuadTo(p1.x, p1.y, p2.x, p2.y));
                        }
                        usvg::tiny_skia_path::PathSegment::CubicTo(p1, p2, p3) => {
                            segments.push(PathSeg::CubicTo(p1.x, p1.y, p2.x, p2.y, p3.x, p3.y));
                        }
                        usvg::tiny_skia_path::PathSegment::Close => {
                            segments.push(PathSeg::Close);
                        }
                    }
                }
                if !segments.is_empty() {
                    nodes.push(VectorNode::Path {
                        segments,
                        fill,
                        stroke,
                    });
                }
            }
            usvg::Node::Image(_) | usvg::Node::Text(_) => return None,
        }
    }
    Some(nodes)
}

fn draw_vector_nodes(surface: &mut Surface<'_>, nodes: &[VectorNode]) {
    for node in nodes {
        match node {
            VectorNode::Group {
                transform,
                opacity,
                children,
            } => {
                let kt = Transform::from_row(
                    transform[0],
                    transform[1],
                    transform[2],
                    transform[3],
                    transform[4],
                    transform[5],
                );
                surface.push_transform(&kt);
                let pushed_opacity = if *opacity < 1.0 {
                    if let Some(op) = NormalizedF32::new(opacity.clamp(0.0, 1.0)) {
                        surface.push_opacity(op);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                draw_vector_nodes(surface, children);
                if pushed_opacity {
                    surface.pop();
                }
                surface.pop();
            }
            VectorNode::Path {
                segments,
                fill,
                stroke,
            } => {
                let mut pb = PathBuilder::new();
                for seg in segments {
                    match *seg {
                        PathSeg::MoveTo(x, y) => pb.move_to(x, y),
                        PathSeg::LineTo(x, y) => pb.line_to(x, y),
                        PathSeg::QuadTo(x1, y1, x2, y2) => pb.quad_to(x1, y1, x2, y2),
                        PathSeg::CubicTo(x1, y1, x2, y2, x3, y3) => {
                            pb.cubic_to(x1, y1, x2, y2, x3, y3);
                        }
                        PathSeg::Close => pb.close(),
                    }
                }
                let Some(path) = pb.finish() else {
                    continue;
                };
                surface.set_fill(fill.map(|f| Fill {
                    paint: Paint::from(rgb::Color::new(f.color.0, f.color.1, f.color.2)),
                    opacity:
                        NormalizedF32::new(f.opacity.clamp(0.0, 1.0)).unwrap_or(NormalizedF32::ONE),
                    rule: if f.even_odd {
                        FillRule::EvenOdd
                    } else {
                        FillRule::NonZero
                    },
                }));
                surface.set_stroke(stroke.map(|s| Stroke {
                    paint: Paint::from(rgb::Color::new(s.color.0, s.color.1, s.color.2)),
                    width: s.width,
                    miter_limit: s.miter_limit,
                    line_cap: match s.line_cap {
                        VectorLineCap::Butt => LineCap::Butt,
                        VectorLineCap::Round => LineCap::Round,
                        VectorLineCap::Square => LineCap::Square,
                    },
                    line_join: match s.line_join {
                        VectorLineJoin::Miter => LineJoin::Miter,
                        VectorLineJoin::Round => LineJoin::Round,
                        VectorLineJoin::Bevel => LineJoin::Bevel,
                    },
                    opacity:
                        NormalizedF32::new(s.opacity.clamp(0.0, 1.0)).unwrap_or(NormalizedF32::ONE),
                    dash: None,
                }));
                surface.draw_path(&path);
            }
        }
    }
}

fn rasterize_tree(tree: &usvg::Tree, width: f32, height: f32) -> Option<(Vec<u8>, u32, u32)> {
    let max_side = width.max(height);
    let scale = (RASTER_SCALE).min(MAX_RASTER_SIDE_PX as f32 / max_side);
    let px_w = ((width * scale).ceil() as u32).clamp(1, MAX_RASTER_SIDE_PX);
    let px_h = ((height * scale).ceil() as u32).clamp(1, MAX_RASTER_SIDE_PX);

    let mut pixmap = tiny_skia::Pixmap::new(px_w, px_h)?;
    let sx = px_w as f32 / width;
    let sy = px_h as f32 / height;
    let transform = tiny_skia::Transform::from_scale(sx, sy);
    resvg::render(tree, transform, &mut pixmap.as_mut());

    // tiny_skia produces premultiplied RGBA; krilla::image::Image::from_rgba8
    // expects straight (unpremultiplied) RGBA8.
    let mut rgba = Vec::with_capacity(pixmap.data().len());
    for px in pixmap.pixels() {
        let c = px.demultiply();
        rgba.push(c.red());
        rgba.push(c.green());
        rgba.push(c.blue());
        rgba.push(c.alpha());
    }
    Some((rgba, px_w, px_h))
}
