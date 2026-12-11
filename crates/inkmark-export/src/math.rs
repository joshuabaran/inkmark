use std::sync::OnceLock;

use latex_rust::{Color, Dim, MathFont, SvgOptions, latex_to_svg};

/// Maximum LaTeX source length rendered to SVG. Longer formulas fall back to
/// escaped raw source.
pub const MAX_TEX_BYTES: usize = 2048;

const MAX_SVG_BYTES: usize = 4 * 1024 * 1024;

/// Sentinel RGB color replaced with `currentColor` so inline SVGs adapt to
/// light mode, dark mode, and `@media print`.
const SENTINEL_R: u8 = 0x01;
const SENTINEL_G: u8 = 0x02;
const SENTINEL_B: u8 = 0x03;

fn font() -> Option<&'static MathFont> {
    static FONT: OnceLock<Option<MathFont>> = OnceLock::new();
    FONT.get_or_init(|| MathFont::stix_two_math().ok()).as_ref()
}

pub(crate) fn render_svg(tex: &str, display: bool) -> Option<String> {
    let font_size_pt = if display { 18 } else { 15 };
    let svg = render_svg_with_color(
        tex,
        display,
        font_size_pt,
        (SENTINEL_R, SENTINEL_G, SENTINEL_B),
    )?;
    let themed = svg
        .replace("#010203", "currentColor")
        .replace("rgb(1,2,3)", "currentColor")
        .replace("rgb(1, 2, 3)", "currentColor");
    Some(themed)
}

pub(crate) fn render_svg_with_color(
    tex: &str,
    display: bool,
    font_size_pt: i64,
    rgb: (u8, u8, u8),
) -> Option<String> {
    if tex.is_empty() || tex.len() > MAX_TEX_BYTES {
        return None;
    }
    let font = font()?;
    let options = SvgOptions {
        font_size_pt: Dim::from_i64(font_size_pt),
        color: Color::rgb(rgb.0, rgb.1, rgb.2),
        display,
    };
    let svg = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        latex_to_svg(tex, font, &options).ok()
    }))
    .ok()
    .flatten()?;
    let svg = strip_xml_prolog(&svg);
    if svg.len() > MAX_SVG_BYTES || !svg.starts_with("<svg") {
        return None;
    }
    Some(svg.to_owned())
}

fn strip_xml_prolog(svg: &str) -> &str {
    let mut s = svg.trim_start();
    while let Some(rest) = s.strip_prefix("<?xml") {
        let Some(end) = rest.find("?>") else {
            break;
        };
        s = rest[end + 2..].trim_start();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_inline_and_display_svg_with_current_color() {
        let inline = render_svg("x^2 + y^2", false).expect("inline math should render");
        assert!(inline.contains("<svg"));
        assert!(inline.contains("currentColor"));
        assert!(!inline.contains("#010203"));

        let display = render_svg(r"\frac{a}{b}", true).expect("display math should render");
        assert!(display.contains("<svg"));
        assert!(display.contains("currentColor"));
    }

    #[test]
    fn rejects_empty_and_oversize_formulas() {
        assert!(render_svg("", false).is_none());
        let huge = "x".repeat(MAX_TEX_BYTES + 1);
        assert!(render_svg(&huge, false).is_none());
    }
}
