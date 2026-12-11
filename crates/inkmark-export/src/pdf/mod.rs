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

    #[test]
    fn wrapped_paragraph_and_code_line_text_stays_linear() {
        let para = "word ".repeat(2_000);
        let laid = layout_md(&para, &PdfOptions::default());
        let total_text_bytes: usize = laid
            .pages
            .iter()
            .flat_map(|p| p.items.iter())
            .filter_map(|it| match it {
                DrawItem::TextLine { line, .. } => Some(line.text.len()),
                _ => None,
            })
            .sum();
        assert!(
            total_text_bytes <= para.len() * 2,
            "wrapped paragraph copied text super-linearly: {total_text_bytes} vs input {}",
            para.len()
        );

        let json = format!("```json\n{{{}}}\n```\n", "\"k\":1,".repeat(4_000));
        let laid_code = layout_md(&json, &PdfOptions::default());
        let code_text_bytes: usize = laid_code
            .pages
            .iter()
            .flat_map(|p| p.items.iter())
            .filter_map(|it| match it {
                DrawItem::TextLine { line, .. } => Some(line.text.len()),
                _ => None,
            })
            .sum();
        assert!(
            code_text_bytes <= json.len() * 2,
            "wrapped code block copied text super-linearly: {code_text_bytes} vs input {}",
            json.len()
        );
    }

    #[test]
    fn repeated_blur_svg_uses_cache_and_budget_caps_distinct_rasters() {
        use super::svg::SvgCache;
        use std::sync::Arc;
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let blur_svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100000" height="100000"><defs><filter id="b"><feGaussianBlur stdDeviation="2"/></filter></defs><rect width="100000" height="100000" fill="red" filter="url(#b)"/></svg>"#;
        std::fs::write(dir.path().join("blur.svg"), blur_svg).unwrap();

        let md = "![b](blur.svg)\n\n".repeat(200);
        let export_opts = ExportOptions {
            base_dir: Some(dir.path()),
            ..Default::default()
        };
        let doc = crate::build_export_doc(&md, &export_opts);
        let mut fonts = fonts::FontStore::new();
        let start = Instant::now();
        let laid = layout::layout_document(&doc, &PdfOptions::default(), &mut fonts);
        let elapsed = start.elapsed();
        assert!(
            elapsed.as_secs_f32() < 10.0,
            "200 references to cached blur SVG took too long: {elapsed:?}"
        );

        let svgs: Vec<&Arc<SvgGraphic>> = laid
            .pages
            .iter()
            .flat_map(|p| p.items.iter())
            .filter_map(|it| match it {
                DrawItem::Svg { graphic, .. } => Some(graphic),
                _ => None,
            })
            .collect();
        assert_eq!(svgs.len(), 200);
        for g in &svgs[1..] {
            assert!(Arc::ptr_eq(svgs[0], g), "expected cached Arc reuse");
        }

        // Distinct rasters exceeding the document pixel budget fall back to None.
        let mut cache = SvgCache::with_budget(600 * 600);
        let svg_a = r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200"><defs><linearGradient id="a"><stop offset="0%" stop-color="red"/><stop offset="100%" stop-color="yellow"/></linearGradient></defs><rect width="200" height="200" fill="url(#a)"/></svg>"#;
        let svg_b = r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200"><defs><linearGradient id="b"><stop offset="0%" stop-color="blue"/><stop offset="100%" stop-color="green"/></linearGradient></defs><rect width="200" height="200" fill="url(#b)"/></svg>"#;
        assert!(cache.get_or_parse(svg_a.as_bytes()).is_some());
        // Re-fetching svg_a hits the cache without spending more budget.
        assert!(cache.get_or_parse(svg_a.as_bytes()).is_some());
        // A second distinct raster exceeding remaining budget is rejected.
        assert!(cache.get_or_parse(svg_b.as_bytes()).is_none());
    }

    #[test]
    fn deeply_nested_quotes_lists_and_emphasis_survive_2mib_thread() {
        let handle = std::thread::Builder::new()
            .name("pdf-nesting-2mib".into())
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let quotes = format!("{}leaf\n", "> ".repeat(10_000));
                let mut lists = String::new();
                for i in 0..10_000 {
                    for _ in 0..i.min(200) {
                        lists.push_str("  ");
                    }
                    lists.push_str("- item\n");
                }
                let emph = format!("{}leaf{}", "*a ".repeat(10_000), " a*".repeat(10_000));

                for (name, md) in [("quotes", quotes), ("lists", lists), ("emphasis", emph)] {
                    let pdf = export_pdf(&md, &ExportOptions::default(), &PdfOptions::default())
                        .unwrap_or_else(|e| panic!("{name} pdf failed: {e}"));
                    assert!(pdf.starts_with(b"%PDF-"), "{name} missing PDF header");
                    let html = crate::export_html_document(
                        &md,
                        &ExportOptions::default(),
                        &crate::HtmlOptions::default(),
                    );
                    assert!(
                        html.contains("leaf") || html.contains("item"),
                        "{name} html"
                    );
                }
            })
            .expect("spawn 2 MiB test thread");
        handle.join().expect("2 MiB thread panicked");
    }

    #[test]
    fn heading_keep_with_next_handles_two_line_paragraph_and_image_followers() {
        let md_two_line = "\
Para one.

Para two.

## Kept Heading

This following paragraph is intentionally long enough to wrap onto at least two lines on a 400pt page.
";
        for h in [120.0_f32, 122.0, 124.0, 157.0, 159.0, 160.0] {
            let opts = PdfOptions {
                page: PageSpec {
                    width_pt: 400.0,
                    height_pt: h,
                    margin_top_pt: 20.0,
                    margin_right_pt: 20.0,
                    margin_bottom_pt: 20.0,
                    margin_left_pt: 20.0,
                },
                include_frontmatter: false,
                show_page_numbers: false,
            };
            let laid = layout_md(md_two_line, &opts);
            let heading_page = laid
                .anchors
                .get("kept-heading")
                .expect("heading anchor")
                .page_index;
            let body_page = laid
                .pages
                .iter()
                .position(|p| {
                    p.items.iter().any(|it| match it {
                        DrawItem::TextLine { line, .. } => {
                            line.text.contains("This following paragraph")
                        }
                        _ => false,
                    })
                })
                .expect("body line placed");
            assert_eq!(
                heading_page, body_page,
                "heading stranded from two-line follower at page height {h}"
            );
        }

        // Image follower: heading and image must land on the same page.
        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(120, 120, image::Rgba([40, 120, 200, 255]));
        img.save(dir.path().join("box.png")).unwrap();
        let md_img = "\
Para one.

Para two.

Para three.

## Image Section

![box](box.png)
";
        let export_opts = ExportOptions {
            base_dir: Some(dir.path()),
            ..Default::default()
        };
        let opts = PdfOptions {
            page: PageSpec {
                width_pt: 400.0,
                height_pt: 260.0,
                margin_top_pt: 20.0,
                margin_right_pt: 20.0,
                margin_bottom_pt: 20.0,
                margin_left_pt: 20.0,
            },
            include_frontmatter: false,
            show_page_numbers: false,
        };
        let doc = crate::build_export_doc(md_img, &export_opts);
        let mut fonts = fonts::FontStore::new();
        let laid = layout::layout_document(&doc, &opts, &mut fonts);
        let heading_page = laid
            .anchors
            .get("image-section")
            .expect("heading anchor")
            .page_index;
        let img_page = laid
            .pages
            .iter()
            .position(|p| {
                p.items
                    .iter()
                    .any(|it| matches!(it, DrawItem::Image { .. }))
            })
            .expect("image placed");
        assert_eq!(
            heading_page, img_page,
            "heading should move with following image"
        );
    }

    #[test]
    fn tall_table_row_frontmatter_and_inline_math_stay_within_page_bounds() {
        let opts = PdfOptions::default();
        let page_bottom = opts.page.height_pt - opts.page.margin_bottom_pt;

        let check_bounds = |label: &str, laid: &LaidOutDocument| {
            for (pidx, page) in laid.pages.iter().enumerate() {
                for item in &page.items {
                    let bottom = match item {
                        DrawItem::Rect { y, height, .. }
                        | DrawItem::Svg { y, height, .. }
                        | DrawItem::Image { y, height, .. } => y + height,
                        DrawItem::Line { y1, y2, .. } => y1.max(*y2),
                        DrawItem::TextLine { y, line, .. } => y + line.height,
                    };
                    assert!(
                        bottom <= page_bottom + 2.0,
                        "{label}: item bottom {bottom} exceeded page bottom {page_bottom} on page {pidx}"
                    );
                }
            }
        };

        let big_cell = "lorem ipsum dolor sit amet ".repeat(300);
        let table_md = format!("| ColA | ColB |\n|---|---|\n| row1 | {big_cell} |\n");
        let laid_table = layout_md(&table_md, &opts);
        assert!(
            laid_table.pages.len() >= 2,
            "tall table row should split across pages"
        );
        check_bounds("table", &laid_table);

        let big_fm = format!(
            "---\ndescription: {}\n---\n\nBody.\n",
            "meta ".repeat(1_200)
        );
        let laid_fm = layout_md(&big_fm, &opts);
        assert!(
            laid_fm.pages.len() >= 2,
            "tall frontmatter value should split across pages"
        );
        check_bounds("frontmatter", &laid_fm);

        let rows = (0..40)
            .map(|i| format!("{i}"))
            .collect::<Vec<_>>()
            .join(r" \\ ");
        let math_md = format!("Inline $\\begin{{matrix}} {rows} \\end{{matrix}}$ end.\n");
        let laid_math = layout_md(&math_md, &opts);
        check_bounds("inline-math", &laid_math);
    }

    #[test]
    fn wide_inline_math_breaks_to_new_line_and_draws_once() {
        let terms = (0..40)
            .map(|i| format!("x_{{{i}}}"))
            .collect::<Vec<_>>()
            .join("+");
        let md = format!("Lead words here and there ${terms}$ tail.\n");
        let opts = PdfOptions::default();
        let content_w = opts.page.content_width();
        let laid = layout_md(&md, &opts);

        let mut svg_count = 0usize;
        for page in &laid.pages {
            for item in &page.items {
                if let DrawItem::TextLine { line, .. } = item {
                    for svg in &line.inline_svgs {
                        svg_count += 1;
                        assert!(
                            svg.x + svg.width <= content_w + 1.5,
                            "inline math overran right margin: x={} w={} > {content_w}",
                            svg.x,
                            svg.width
                        );
                    }
                }
            }
        }
        assert_eq!(svg_count, 1, "wide inline math must be drawn exactly once");
    }

    #[test]
    fn svg_text_node_renders_non_empty_content() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="30"><text x="4" y="20" font-size="16">Hello</text></svg>"#;
        let graphic = SvgGraphic::from_str(svg).expect("parse text svg");
        assert!(
            graphic.has_content(),
            "SVG <text> should not be dropped as empty"
        );
    }

    #[test]
    fn svg_guards_reject_svgz_bomb_clamp_raster_sides_and_handle_degenerate_and_data_href() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        // svgz bomb exceeding MAX_SVG_UNCOMPRESSED_BYTES (32 MiB)
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"><!--")
            .unwrap();
        let chunk = vec![b'a'; 1024 * 1024];
        for _ in 0..33 {
            enc.write_all(&chunk).unwrap();
        }
        enc.write_all(b"--></svg>").unwrap();
        let bomb = enc.finish().unwrap();
        assert!(
            SvgGraphic::from_bytes(&bomb).is_none(),
            "svgz bomb exceeding uncompressed limit must be rejected"
        );

        // Extreme aspect ratio + MAX_RASTER_SIDE_PX clamp
        let extreme = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100000" height="100"><defs><filter id="b"><feGaussianBlur stdDeviation="1"/></filter></defs><rect width="100000" height="100" fill="red" filter="url(#b)"/></svg>"#;
        let g = SvgGraphic::from_str(extreme).expect("parse extreme aspect svg");
        let (pw, ph) = g.raster_dimensions_px().expect("rasterized");
        assert!((1..=svg::MAX_RASTER_SIDE_PX).contains(&pw));
        assert!((1..=svg::MAX_RASTER_SIDE_PX).contains(&ph));

        // Degenerate sizes never panic
        for dim in ["0", "-10"] {
            let s = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="{dim}" height="{dim}"><rect width="1" height="1"/></svg>"#
            );
            assert!(SvgGraphic::from_str(&s).is_none());
        }
        for dim in ["1e-40", "1e-30", "0.0001"] {
            let s = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="{dim}" height="{dim}"><rect width="{dim}" height="{dim}" fill="black"/></svg>"#
            );
            let _ = SvgGraphic::from_str(&s);
        }

        // data: href inside SVG rasterizes without panic
        let png_1x1_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8/5+hHgAHggJ/PchI7wAAAABJRU5ErkJggg==";
        let data_svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><image width="20" height="20" href="data:image/png;base64,{png_1x1_b64}"/></svg>"#
        );
        let data_g = SvgGraphic::from_str(&data_svg).expect("parse data-href svg");
        assert!(data_g.has_content());
    }

    #[test]
    fn list_markers_render_before_heading_nested_list_and_thematic_break() {
        let md = "- - nested first\n- # heading item\n- ***\n";
        let laid = layout_md(md, &PdfOptions::default());
        let outer_bullets = laid
            .pages
            .iter()
            .flat_map(|p| p.items.iter())
            .filter(|it| matches!(it, DrawItem::TextLine { line, .. } if line.text.trim() == "•"))
            .count();
        assert_eq!(
            outer_bullets, 3,
            "expected 3 outer list bullets for nested list, heading, and thematic break items"
        );
    }

    #[test]
    fn internal_links_resolve_percent_encoded_and_case_insensitive_fragments() {
        let md = "\
# Café

## Details

See [details](#Details), [cafe](#caf%C3%A9), and [missing](#no-such-anchor).
";
        let doc = crate::build_export_doc(md, &ExportOptions::default());
        let mut fonts = fonts::FontStore::new();
        let laid = layout::layout_document(&doc, &PdfOptions::default(), &mut fonts);
        assert!(emit::resolve_internal_anchor(&laid.anchors, "Details").is_some());
        assert!(emit::resolve_internal_anchor(&laid.anchors, "caf%C3%A9").is_some());
        assert!(emit::resolve_internal_anchor(&laid.anchors, "no-such-anchor").is_none());

        let pdf = emit::emit_pdf(&doc, &laid, &PdfOptions::default(), &mut fonts).unwrap();
        assert!(pdf.starts_with(b"%PDF-"));
    }
}
