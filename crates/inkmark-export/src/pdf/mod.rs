mod emit;
mod fonts;
mod layout;
mod svg;

use std::fmt;

use crate::model::{ExportDoc, ExportOptions};

pub(crate) const COLOR_INK: Rgb = Rgb::new(27, 31, 35);
pub(crate) const COLOR_MUTED: Rgb = Rgb::new(87, 96, 106);
pub(crate) const COLOR_BORDER: Rgb = Rgb::new(208, 215, 222);
pub(crate) const COLOR_SURFACE: Rgb = Rgb::new(246, 248, 250);
pub(crate) const COLOR_LINK: Rgb = Rgb::new(9, 105, 218);
pub(crate) const COLOR_QUOTE_BORDER: Rgb = Rgb::new(180, 189, 198);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn to_krilla(self) -> krilla::color::rgb::Color {
        krilla::color::rgb::Color::new(self.r, self.g, self.b)
    }

    pub const fn as_tuple(self) -> (u8, u8, u8) {
        (self.r, self.g, self.b)
    }
}

/// Physical page dimensions and margins in PostScript points (1 pt = 1/72 in).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageSpec {
    pub width_pt: f32,
    pub height_pt: f32,
    pub margin_top_pt: f32,
    pub margin_right_pt: f32,
    pub margin_bottom_pt: f32,
    pub margin_left_pt: f32,
}

impl PageSpec {
    /// US Letter (8.5 × 11 in) with 0.75 in (54 pt) margins.
    pub const fn letter() -> Self {
        Self {
            width_pt: 612.0,
            height_pt: 792.0,
            margin_top_pt: 54.0,
            margin_right_pt: 54.0,
            margin_bottom_pt: 54.0,
            margin_left_pt: 54.0,
        }
    }

    /// ISO A4 (210 × 297 mm) with 54 pt margins.
    pub const fn a4() -> Self {
        Self {
            width_pt: 595.28,
            height_pt: 841.89,
            margin_top_pt: 54.0,
            margin_right_pt: 54.0,
            margin_bottom_pt: 54.0,
            margin_left_pt: 54.0,
        }
    }

    /// Returns a copy of this page spec rotated to landscape orientation.
    pub const fn landscape(self) -> Self {
        Self {
            width_pt: self.height_pt,
            height_pt: self.width_pt,
            ..self
        }
    }

    /// Printable width inside the left and right margins.
    pub fn content_width(&self) -> f32 {
        self.width_pt - self.margin_left_pt - self.margin_right_pt
    }

    /// Printable height inside the top and bottom margins.
    pub fn content_height(&self) -> f32 {
        self.height_pt - self.margin_top_pt - self.margin_bottom_pt
    }

    pub(crate) fn validate(&self) -> Result<(), PdfError> {
        let fields = [
            ("width_pt", self.width_pt),
            ("height_pt", self.height_pt),
            ("margin_top_pt", self.margin_top_pt),
            ("margin_right_pt", self.margin_right_pt),
            ("margin_bottom_pt", self.margin_bottom_pt),
            ("margin_left_pt", self.margin_left_pt),
        ];
        for (name, val) in fields {
            if !val.is_finite() {
                return Err(PdfError::InvalidPageSpec(format!(
                    "{name} must be finite, got {val}"
                )));
            }
        }
        if self.width_pt <= 0.0 || self.height_pt <= 0.0 {
            return Err(PdfError::InvalidPageSpec(format!(
                "page dimensions must be positive, got {}x{}",
                self.width_pt, self.height_pt
            )));
        }
        if self.margin_top_pt < 0.0
            || self.margin_right_pt < 0.0
            || self.margin_bottom_pt < 0.0
            || self.margin_left_pt < 0.0
        {
            return Err(PdfError::InvalidPageSpec(
                "page margins must be non-negative".to_owned(),
            ));
        }
        if self.content_width() <= 0.0 || self.content_height() <= 0.0 {
            return Err(PdfError::InvalidPageSpec(format!(
                "margins leave non-positive content area ({}x{})",
                self.content_width(),
                self.content_height()
            )));
        }
        Ok(())
    }
}

impl Default for PageSpec {
    fn default() -> Self {
        Self::letter()
    }
}

/// Options controlling PDF layout and rendering.
#[derive(Clone, Debug, PartialEq)]
pub struct PdfOptions {
    pub page: PageSpec,
    pub include_frontmatter: bool,
    pub show_page_numbers: bool,
}

impl Default for PdfOptions {
    fn default() -> Self {
        Self {
            page: PageSpec::letter(),
            include_frontmatter: true,
            show_page_numbers: true,
        }
    }
}

/// Errors produced when validating PDF options or emitting a PDF document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PdfError {
    InvalidPageSpec(String),
    Render(String),
}

impl fmt::Display for PdfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPageSpec(msg) => write!(f, "invalid page specification: {msg}"),
            Self::Render(msg) => write!(f, "PDF render error: {msg}"),
        }
    }
}

impl std::error::Error for PdfError {}

/// Renders an [`ExportDoc`] into PDF bytes.
pub fn render_pdf(doc: &ExportDoc, opts: &PdfOptions) -> Result<Vec<u8>, PdfError> {
    opts.page.validate()?;
    let mut fonts = fonts::FontStore::new();
    let laid_out = layout::layout_document(doc, opts, &mut fonts);
    emit::emit_pdf(doc, &laid_out, opts, &mut fonts)
}

/// Parses Markdown `src` and renders a PDF document.
pub fn export_pdf(
    src: &str,
    export_opts: &ExportOptions<'_>,
    pdf_opts: &PdfOptions,
) -> Result<Vec<u8>, PdfError> {
    pdf_opts.page.validate()?;
    let doc = crate::build_export_doc(src, export_opts);
    render_pdf(&doc, pdf_opts)
}

#[cfg(test)]
mod tests {
    use super::layout::{DrawItem, LaidOutDocument};
    use super::svg::SvgGraphic;
    use super::*;
    use crate::math;

    fn layout_md(md: &str, opts: &PdfOptions) -> LaidOutDocument {
        let doc = crate::build_export_doc(md, &ExportOptions::default());
        let mut fonts = fonts::FontStore::new();
        layout::layout_document(&doc, opts, &mut fonts)
    }

    fn page_texts(laid: &LaidOutDocument, page_idx: usize) -> Vec<&str> {
        laid.pages[page_idx]
            .items
            .iter()
            .filter_map(|item| match item {
                DrawItem::TextLine { line, .. } => Some(line.text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn pagination_splits_long_document_across_multiple_pages() {
        let mut md = String::from("# Multi-page Document\n\n");
        for i in 0..80 {
            md.push_str(&format!(
                "Paragraph {i}: Lorem ipsum dolor sit amet, consectetur adipiscing elit.\n\n"
            ));
        }
        let laid = layout_md(&md, &PdfOptions::default());
        assert!(
            laid.pages.len() >= 3,
            "expected at least 3 pages, got {}",
            laid.pages.len()
        );
    }

    #[test]
    fn heading_keep_with_next_moves_orphaned_heading_to_next_page() {
        // Short page where content height is 140pt: fill ~105pt with paragraphs
        // so an H2 (~28pt) would fit alone, but H2 + following text will not.
        let opts = PdfOptions {
            page: PageSpec {
                width_pt: 400.0,
                height_pt: 200.0,
                margin_top_pt: 30.0,
                margin_right_pt: 30.0,
                margin_bottom_pt: 30.0,
                margin_left_pt: 30.0,
            },
            include_frontmatter: false,
            show_page_numbers: false,
        };
        let md = "\
Para one.

Para two.

Para three.

Para four.

## Kept Heading

Body immediately following the heading.
";
        let laid = layout_md(md, &opts);
        assert!(
            laid.pages.len() >= 2,
            "expected at least 2 pages, got {}",
            laid.pages.len()
        );
        let p0_text = page_texts(&laid, 0).join("\n");
        let p1_text = page_texts(&laid, 1).join("\n");
        assert!(
            !p0_text.contains("Kept Heading"),
            "heading should not be orphaned on page 0: {p0_text}"
        );
        assert!(
            p1_text.contains("Kept Heading"),
            "heading should appear on page 1: {p1_text}"
        );
        assert!(
            p1_text.contains("Body immediately following"),
            "following body should stay with heading on page 1: {p1_text}"
        );
        let anchor = laid
            .anchors
            .get("kept-heading")
            .expect("heading anchor registered");
        assert_eq!(anchor.page_index, 1);
        assert_eq!(laid.outline.len(), 1);
        assert_eq!(laid.outline[0].page_index, 1);
    }

    #[test]
    fn long_code_block_splits_across_pages_without_dropping_lines() {
        let mut md = String::from("```rust\n");
        for i in 0..100 {
            md.push_str(&format!("let line_{i:03} = {i};\n"));
        }
        md.push_str("```\n");

        let laid = layout_md(&md, &PdfOptions::default());
        assert!(
            laid.pages.len() >= 2,
            "expected code block to span >= 2 pages, got {}",
            laid.pages.len()
        );

        let all_text: String = (0..laid.pages.len())
            .flat_map(|i| page_texts(&laid, i))
            .collect::<Vec<_>>()
            .join("\n");
        for i in 0..100 {
            let needle = format!("let line_{i:03} = {i};");
            assert!(
                all_text.contains(&needle),
                "missing code line {needle} after pagination"
            );
        }
        for (idx, page) in laid.pages.iter().enumerate() {
            let has_bg = page
                .items
                .iter()
                .any(|item| matches!(item, DrawItem::Rect { fill: Some(_), .. }));
            assert!(has_bg, "page {idx} code slice missing background rect");
        }
    }

    #[test]
    fn long_table_splits_across_pages_and_repeats_header_row() {
        let mut md = String::from("| ColumnA | ColumnB |\n|:--------|--------:|\n");
        for i in 0..60 {
            md.push_str(&format!("| row-{i:02} | {} |\n", i * 10));
        }

        let laid = layout_md(&md, &PdfOptions::default());
        assert!(
            laid.pages.len() >= 2,
            "expected table to span >= 2 pages, got {}",
            laid.pages.len()
        );

        for idx in 0..laid.pages.len() {
            let joined = page_texts(&laid, idx).join(" ");
            assert!(
                joined.contains("ColumnA") && joined.contains("ColumnB"),
                "page {idx} missing repeated table header: {joined}"
            );
        }

        let all_text: String = (0..laid.pages.len())
            .flat_map(|i| page_texts(&laid, i))
            .collect::<Vec<_>>()
            .join("\n");
        for i in 0..60 {
            let needle = format!("row-{i:02}");
            assert!(all_text.contains(&needle), "missing table row {needle}");
        }
    }

    #[test]
    fn anchors_record_valid_page_indices_and_coordinates() {
        let md = "\
# Overview

See [Details](#details) and footnote[^1].

## Details

More content here.

[^1]: Footnote explanation.
";
        let opts = PdfOptions::default();
        let laid = layout_md(md, &opts);

        for name in ["overview", "details", "fn-1", "fnref-1"] {
            let pos = laid
                .anchors
                .get(name)
                .unwrap_or_else(|| panic!("missing anchor {name}"));
            assert!(pos.page_index < laid.pages.len());
            let page = &laid.pages[pos.page_index];
            assert!(
                pos.x >= 0.0 && pos.x <= page.width_pt,
                "anchor {name} x out of bounds: {}",
                pos.x
            );
            assert!(
                pos.y >= 0.0 && pos.y <= page.height_pt,
                "anchor {name} y out of bounds: {}",
                pos.y
            );
        }
    }

    #[test]
    fn math_svg_is_pure_vector_and_gradient_svg_rasterizes() {
        let math_svg = math::render_svg_with_color(r"\frac{a^2 + b^2}{c}", true, 16, (27, 31, 35))
            .expect("math svg");
        let graphic = SvgGraphic::from_str(&math_svg).expect("parse math svg");
        assert!(
            graphic.is_vector(),
            "latex-rust SVG should emit as pure vector paths"
        );

        let grad_svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
            <defs><linearGradient id="g"><stop offset="0%" stop-color="red"/><stop offset="100%" stop-color="blue"/></linearGradient></defs>
            <rect width="40" height="40" fill="url(#g)"/>
        </svg>"#;
        let grad_graphic = SvgGraphic::from_str(grad_svg).expect("parse gradient svg");
        assert!(
            !grad_graphic.is_vector(),
            "gradient SVG should fall back to rasterization"
        );
    }
}
