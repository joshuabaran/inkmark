//! Shared gutter change-mark painting for `CodeView` and `LiveView`.

use egui::{Color32, Painter, Rect, Shape, Stroke, pos2};
use inkmark_buffer::{LineKind, LineMark};

use crate::theme::Theme;

const BAR_WIDTH: f32 = 3.0;
const DELETE_WIDTH: f32 = 5.0;
const DELETE_HALF_HEIGHT: f32 = 3.5;

/// Paints added/modified vertical bars and deleted-line triangles at gutter `x`.
pub(crate) fn paint_change_mark(
    painter: &Painter,
    x: f32,
    top: f32,
    bottom: f32,
    clip: Rect,
    mark: LineMark,
    theme: &Theme,
) {
    if mark.is_empty() {
        return;
    }
    if let Some(kind) = mark.kind {
        let y0 = top.max(clip.top());
        let y1 = bottom.min(clip.bottom());
        if y1 > y0 {
            let color = match kind {
                LineKind::Added => theme.change_added,
                LineKind::Modified => theme.change_modified,
            };
            let bar = Rect::from_min_max(pos2(x, y0), pos2(x + BAR_WIDTH, y1));
            painter.rect_filled(bar, 0.0, color);
        }
    }
    if mark.deleted_above {
        paint_deleted_triangle(painter, x, top, clip, theme.change_deleted);
    }
    if mark.deleted_below {
        paint_deleted_triangle(painter, x, bottom, clip, theme.change_deleted);
    }
}

fn paint_deleted_triangle(painter: &Painter, x: f32, edge_y: f32, clip: Rect, color: Color32) {
    if edge_y < clip.top() - DELETE_HALF_HEIGHT || edge_y > clip.bottom() + DELETE_HALF_HEIGHT {
        return;
    }
    let min_y = clip.top() + DELETE_HALF_HEIGHT;
    let max_y = clip.bottom() - DELETE_HALF_HEIGHT;
    let cy = if min_y <= max_y {
        edge_y.clamp(min_y, max_y)
    } else {
        clip.center().y
    };
    let points = vec![
        pos2(x, cy - DELETE_HALF_HEIGHT),
        pos2(x + DELETE_WIDTH, cy),
        pos2(x, cy + DELETE_HALF_HEIGHT),
    ];
    painter.add(Shape::convex_polygon(points, color, Stroke::NONE));
}
