//! Shared egui-free export model and self-contained HTML renderer for inkmark.
//!
//! Converts Markdown into an [`ExportDoc`] intermediate representation (reused
//! by M7 PDF export) and renders either a standalone HTML5 document with
//! embedded CSS, math SVG, and base64-inlined local images, or an inner HTML
//! fragment for **Copy as HTML**.

mod base64;
mod build;
mod html;
mod math;
mod model;
mod pdf;

pub use build::{MAX_IMAGE_BYTES, MAX_TOTAL_IMAGE_BYTES, build_export_doc};
pub use html::{render_html_document, render_html_fragment};
pub use math::MAX_TEX_BYTES;
pub use model::{
    Alignment, Block, ExportDoc, ExportOptions, FootnoteDef, Frontmatter, HtmlOptions, ImageAsset,
    Inline, ListItem,
};
pub use pdf::{PageSpec, PdfError, PdfOptions, export_pdf, render_pdf};

/// Parses Markdown `src` and renders a complete, self-contained HTML5 document.
pub fn export_html_document(
    src: &str,
    export_opts: &ExportOptions<'_>,
    html_opts: &HtmlOptions,
) -> String {
    let doc = build_export_doc(src, export_opts);
    render_html_document(&doc, html_opts)
}

/// Parses Markdown `src` and renders an inner HTML fragment without document
/// wrapper or `<style>`.
pub fn export_html_fragment(
    src: &str,
    export_opts: &ExportOptions<'_>,
    html_opts: &HtmlOptions,
) -> String {
    let doc = build_export_doc(src, export_opts);
    render_html_fragment(&doc, html_opts)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::*;

    #[test]
    fn standalone_html_includes_tables_math_print_css_and_no_network_refs() {
        let md = "\
---
title: Quarterly Report
author: Alice
tags: [rust, markdown]
---

# Ignored H1 For Title

See https://example.com and email@example.com.

| Name | Score |
|:-----|------:|
| Ada  |    42 |

Inline math $a^2 + b^2 = c^2$ and escaped \\$5.

$$
\\frac{1}{2}
$$

- [x] Done
- [ ] Pending

Footnote ref[^note].

[^note]: Footnote body.
";
        let html = export_html_document(md, &ExportOptions::default(), &HtmlOptions::default());
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("<title>Quarterly Report</title>"));
        assert!(html.contains("<aside class=\"im-frontmatter\">"));
        assert!(html.contains("<dt>author</dt><dd>Alice</dd>"));
        assert!(html.contains("<dt>tags</dt><dd>rust, markdown</dd>"));
        assert!(html.contains("<table>"));
        assert!(html.contains("style=\"text-align:left\""));
        assert!(html.contains("style=\"text-align:right\""));
        assert!(html.contains("<svg"));
        assert!(html.contains("currentColor"));
        assert!(html.contains("$5."));
        assert!(html.contains("<div class=\"im-math-display\">"));
        assert!(html.contains("href=\"https://example.com\""));
        assert!(html.contains("href=\"mailto:email@example.com\""));
        assert!(html.contains("<input type=\"checkbox\" disabled checked>"));
        assert!(html.contains("<input type=\"checkbox\" disabled>"));
        assert!(html.contains("id=\"fn-1\""));
        assert!(html.contains("href=\"#fnref-1\""));
        assert!(html.contains("@media print"));
        assert!(!html.contains("@import"));
    }

    #[test]
    fn fragment_omits_document_shell_and_style() {
        let md = "# Hello\n\nSome **bold** text.";
        let frag = export_html_fragment(md, &ExportOptions::default(), &HtmlOptions::default());
        assert!(!frag.contains("<!DOCTYPE"));
        assert!(!frag.contains("<html"));
        assert!(!frag.contains("<style>"));
        assert!(frag.contains("<h1 id=\"hello\">Hello</h1>"));
        assert!(frag.contains("<strong>bold</strong>"));
    }

    #[test]
    fn heading_ids_deduplicate() {
        let md = "# Intro\n\n## Intro\n\n### Intro\n";
        let doc = build_export_doc(md, &ExportOptions::default());
        let ids: Vec<&str> = doc
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Heading { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["intro", "intro-1", "intro-2"]);
        assert_eq!(doc.title.as_deref(), Some("Intro"));
    }

    fn make_1x1_png() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0x12, 0x34, 0x56, 0xff]));
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Png)
            .expect("encode png");
        buf.into_inner()
    }

    #[test]
    fn local_png_and_svgz_are_inlined_and_remote_images_never_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let png_bytes = make_1x1_png();
        let png_path = dir.path().join("my pic.png");
        std::fs::write(&png_path, png_bytes).expect("write png");

        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"></svg>";
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(svg).expect("gz write");
        let svgz_bytes = gz.finish().expect("gz finish");
        std::fs::write(dir.path().join("icon.svgz"), svgz_bytes).expect("write svgz");

        let md = "\
![local](my%20pic.png)
![vec](icon.svgz)
![remote](https://example.com/pic.png)
![missing](nope.png)
";
        let opts = ExportOptions {
            base_dir: Some(dir.path()),
            fallback_title: Some("Images"),
            ..Default::default()
        };
        let html = export_html_document(md, &opts, &HtmlOptions::default());
        assert!(html.contains("<title>Images</title>"));
        assert!(html.contains("src=\"data:image/png;base64,"));
        assert!(html.contains("src=\"data:image/svg+xml;base64,"));
        assert!(html.contains("[Remote image: remote]"));
        assert!(!html.contains("<img src=\"https://example.com/pic.png\""));
        assert!(html.contains("[Image unavailable: missing (file not found)]"));
    }

    #[test]
    fn raw_html_and_javascript_links_are_neutralized() {
        let md = "\
<script>alert(1)</script>

Inline <img src=\"https://evil.test/x.png\"> and [click](javascript:alert(1)).
";
        let html = export_html_document(md, &ExportOptions::default(), &HtmlOptions::default());
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!html.contains("<img src=\"https://evil.test"));
        assert!(!html.contains("javascript:alert(1)"));
        assert!(html.contains("<span>click</span>"));
    }

    #[test]
    fn multibyte_utf8_around_autolinks_and_math_does_not_panic() {
        let md =
            "Range 5–10 MB — see https://example.com/café and 日本語 user@example.com and $x + 1$.";
        let html = export_html_document(md, &ExportOptions::default(), &HtmlOptions::default());
        assert!(html.contains("5–10 MB — see"));
        assert!(html.contains("href=\"https://example.com/café\""));
        assert!(html.contains("href=\"mailto:user@example.com\""));
        assert!(html.contains("<svg"));
    }

    #[test]
    fn utf8_bom_preserves_leading_frontmatter() {
        let md = "\u{feff}---\ntitle: BOM Doc\n---\n\nBody text.\n";
        let doc = build_export_doc(md, &ExportOptions::default());
        assert_eq!(doc.title.as_deref(), Some("BOM Doc"));
        assert!(doc.frontmatter.is_some());
    }

    #[test]
    fn non_image_files_with_magic_prefixes_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("fake.bmp"),
            b"BM-not-an-image API_KEY=hunter2",
        )
        .expect("write fake bmp");
        std::fs::write(
            dir.path().join("config.xml"),
            b"<?xml version=\"1.0\"?><cfg password=\"hunter2\"><!-- <svg --></cfg>",
        )
        .expect("write config xml");
        std::fs::write(
            dir.path().join("fake.svg"),
            b"<?xml version=\"1.0\"?><cfg password=\"hunter2\"><!-- <svg --></cfg>",
        )
        .expect("write fake svg");
        std::fs::write(
            dir.path().join("trunc.png"),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
        )
        .expect("write trunc png");
        std::fs::write(dir.path().join("renamed.txt"), make_1x1_png()).expect("write renamed png");

        let md = "\
![a](fake.bmp)
![b](config.xml)
![c](fake.svg)
![d](trunc.png)
![e](renamed.txt)
";
        let opts = ExportOptions {
            base_dir: Some(dir.path()),
            ..Default::default()
        };
        let html = export_html_document(md, &opts, &HtmlOptions::default());
        assert!(
            !html.contains("data:image/"),
            "no fake image should inline: {html}"
        );
        assert!(!html.contains("hunter2"));
    }

    #[test]
    fn local_images_are_confined_to_base_dir_and_none_base_rejects_relative() {
        let root = tempfile::tempdir().expect("tempdir");
        let notes = root.path().join("notes");
        let secret = root.path().join("secret");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::create_dir_all(&secret).unwrap();

        let secret_png = secret.join("private.png");
        std::fs::write(&secret_png, make_1x1_png()).unwrap();
        std::fs::write(notes.join("local.png"), make_1x1_png()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret_png, notes.join("link.png")).unwrap();

        let abs = secret_png.display();
        let md = format!(
            "![parent](../secret/private.png)\n\
             ![encoded](..%2Fsecret%2Fprivate.png)\n\
             ![abs]({abs})\n\
             ![file](file://{abs})\n\
             ![filehost](file://localhost{abs})\n\
             ![link](link.png)\n\
             ![ok](local.png?raw=1#top)\n"
        );
        let opts = ExportOptions {
            base_dir: Some(&notes),
            ..Default::default()
        };
        let doc = build_export_doc(&md, &opts);
        let assets: Vec<&ImageAsset> = doc
            .blocks
            .iter()
            .flat_map(|b| match b {
                Block::Paragraph(inlines) => inlines.iter().collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .filter_map(|i| match i {
                Inline::Image { asset, .. } => Some(asset),
                _ => None,
            })
            .collect();
        assert_eq!(assets.len(), 7);
        for asset in &assets[..6] {
            assert!(
                matches!(asset, ImageAsset::Missing { reason, .. } if reason.contains("outside")),
                "expected outside rejection, got {asset:?}"
            );
        }
        assert!(matches!(
            assets[6],
            ImageAsset::Inline {
                mime: "image/png",
                ..
            }
        ));

        // When base_dir is None, relative paths must not read from CWD.
        let doc_no_base = build_export_doc("![rel](Cargo.toml)", &ExportOptions::default());
        let html_no_base = render_html_document(&doc_no_base, &HtmlOptions::default());
        assert!(html_no_base.contains("no base directory"));
    }

    #[test]
    fn aggregate_image_budget_caps_repeated_references() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Build a valid ~20 MiB SVG (compresses tiny in .svgz) and reference it 4 times.
        let mut svg = String::with_capacity(20 * 1024 * 1024 + 128);
        svg.push_str("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"><!--");
        svg.push_str(&"a".repeat(20 * 1024 * 1024));
        svg.push_str("--></svg>");
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(svg.as_bytes()).unwrap();
        let svgz = gz.finish().unwrap();
        std::fs::write(dir.path().join("big.svgz"), svgz).unwrap();

        let md = "![1](big.svgz)\n\n![2](big.svgz)\n\n![3](big.svgz)\n\n![4](big.svgz)\n";
        let opts = ExportOptions {
            base_dir: Some(dir.path()),
            ..Default::default()
        };
        let doc = build_export_doc(md, &opts);
        let mut inlined = 0usize;
        let mut capped = 0usize;
        for block in &doc.blocks {
            if let Block::Paragraph(inlines) = block {
                for inline in inlines {
                    if let Inline::Image { asset, .. } = inline {
                        match asset {
                            ImageAsset::Inline { .. } => inlined += 1,
                            ImageAsset::Missing { reason, .. }
                                if reason.contains("total embedded images exceed") =>
                            {
                                capped += 1;
                            }
                            other => panic!("unexpected asset: {other:?}"),
                        }
                    }
                }
            }
        }
        assert_eq!(inlined, 3);
        assert_eq!(capped, 1);
    }

    #[test]
    fn math_preserves_tex_escapes_and_ignores_escaped_dollars() {
        let md = "\
Literal \\$x\\$ here.

Matrix $\\begin{pmatrix}a&b\\\\c&d\\end{pmatrix}$ and $\\{a\\}$ and $a\\,b$ and $\\#3$ and $a_1 \\_ b$ and $a*b*c$.
";
        let doc = build_export_doc(md, &ExportOptions::default());
        let html = render_html_document(&doc, &HtmlOptions::default());

        // First paragraph must not contain math.
        assert!(html.contains("<p>Literal $x$ here.</p>"));
        assert!(!html.contains("<em>b</em>"));
        assert!(!html.contains("<?xml"));

        // Collect all Inline::Math TeX bodies from the second paragraph.
        let mut math_bodies = Vec::new();
        for block in &doc.blocks {
            if let Block::Paragraph(inlines) = block {
                for inline in inlines {
                    if let Inline::Math { tex, .. } = inline {
                        math_bodies.push(tex.as_str());
                    }
                }
            }
        }
        assert_eq!(
            math_bodies,
            vec![
                r"\begin{pmatrix}a&b\\c&d\end{pmatrix}",
                r"\{a\}",
                r"a\,b",
                r"\#3",
                r"a_1 \_ b",
                r"a*b*c",
            ]
        );
    }

    #[test]
    fn email_autolinks_list_rules_and_id_collisions_are_handled() {
        let md = "\
Contact <foo@bar.com>.

- foo
  ***
- bar

# fn-1

# !!!

# !!!

Footnote[^1].

[^1]: Body.
";
        let html = export_html_document(md, &ExportOptions::default(), &HtmlOptions::default());
        assert!(html.contains("href=\"mailto:foo@bar.com\""));

        let foo_pos = html.find("<li>foo").expect("list item foo");
        let hr_pos = html[foo_pos..].find("<hr>").expect("hr after foo");
        assert!(hr_pos > 0);

        assert!(html.contains("<h1 id=\"fn-1-1\">fn-1</h1>"));
        assert!(html.contains("<li id=\"fn-1\">"));
        assert!(html.contains("<h1>!!!</h1>"));
        assert!(!html.contains("id=\"-1\""));
        assert!(html.contains("Content-Security-Policy"));
    }

    #[test]
    fn hostile_link_schemes_are_neutralized() {
        let md = "\
[a](JaVaScRiPt:alert(1))
[b](&#106;avascript:alert(1))
[c](data:text/html,<script>alert(1)</script>)
[d](vbscript:msgbox(1))
[e](file:///etc/passwd)
<javascript:alert(1)>
";
        let html = export_html_document(md, &ExportOptions::default(), &HtmlOptions::default());
        assert!(
            !html.contains("<a href="),
            "no hostile link should become <a>: {html}"
        );
    }

    #[test]
    fn repeated_headings_and_trailing_parens_scale_linearly() {
        let headings = "# a\n".repeat(5_000);
        let doc = build_export_doc(&headings, &ExportOptions::default());
        assert_eq!(doc.blocks.len(), 5_000);

        let url = format!("https://a.example/{}", ")".repeat(20_000));
        let html = export_html_document(&url, &ExportOptions::default(), &HtmlOptions::default());
        assert!(html.contains("href=\"https://a.example/\""));
    }

    fn make_2x2_bmp() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([0xaa, 0x33, 0x44, 0xff]));
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Bmp)
            .expect("encode bmp");
        buf.into_inner()
    }

    #[test]
    fn export_pdf_renders_rich_document_with_all_features() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("sample.png"), make_1x1_png()).expect("write png");
        std::fs::write(dir.path().join("sample.bmp"), make_2x2_bmp()).expect("write bmp");
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\"><circle cx=\"12\" cy=\"12\" r=\"10\" fill=\"#0969da\"/></svg>";
        std::fs::write(dir.path().join("icon.svg"), svg).expect("write svg");

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(svg).expect("gz write");
        std::fs::write(
            dir.path().join("icon.svgz"),
            gz.finish().expect("gz finish"),
        )
        .expect("write svgz");

        let md = "\
---
title: Full PDF Report
author: Ada Lovelace
tags: [pdf, rust, math]
---

# Chapter One

Intro paragraph with **bold**, *italic*, ***bold-italic***, `inline_code()`, ~~strikethrough~~,
[external](https://example.com), [internal](#section-two), and footnote[^1].

Inline math $E = mc^2$ inside a sentence.

$$
\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}
$$

## Section Two

> A blockquote with **nested formatting** and a second line.
>
> - Quoted list item

1. Ordered first
2. Ordered second
   - Nested bullet
   - Second nested bullet

- [x] Completed task
- [ ] Open task

### Code and Table

```rust
fn add(a: i32, b: i32) -> i32 {
    a + b
}
```

| Metric | Value | Notes |
|:-------|------:|:------|
| Pages  |     2 | Auto  |
| Math   |   100 | Vec   |

---

![png](sample.png)

![bmp](sample.bmp)

![svg](icon.svg)

![svgz](icon.svgz)

[^1]: Footnote body with [link](mailto:ada@example.com).
";

        let export_opts = ExportOptions {
            base_dir: Some(dir.path()),
            ..Default::default()
        };
        let pdf = export_pdf(md, &export_opts, &PdfOptions::default()).expect("render pdf");
        assert!(pdf.starts_with(b"%PDF-"), "missing PDF header");
        assert!(
            pdf.len() > 1024,
            "PDF unexpectedly small: {} bytes",
            pdf.len()
        );

        // Verify A4 landscape and optional flags also succeed cleanly.
        let a4_opts = PdfOptions {
            page: PageSpec::a4().landscape(),
            include_frontmatter: false,
            show_page_numbers: false,
        };
        let pdf_a4 = export_pdf(md, &export_opts, &a4_opts).expect("render a4 landscape pdf");
        assert!(pdf_a4.starts_with(b"%PDF-"));
    }

    #[test]
    fn export_pdf_rejects_invalid_page_specs() {
        let bad_specs = [
            PageSpec {
                width_pt: 0.0,
                ..PageSpec::letter()
            },
            PageSpec {
                height_pt: -100.0,
                ..PageSpec::letter()
            },
            PageSpec {
                width_pt: f32::NAN,
                ..PageSpec::letter()
            },
            PageSpec {
                margin_left_pt: f32::INFINITY,
                ..PageSpec::letter()
            },
            PageSpec {
                margin_top_pt: -1.0,
                ..PageSpec::letter()
            },
            PageSpec {
                margin_left_pt: 350.0,
                margin_right_pt: 350.0,
                ..PageSpec::letter()
            },
            PageSpec {
                margin_top_pt: 400.0,
                margin_bottom_pt: 400.0,
                ..PageSpec::letter()
            },
        ];

        for spec in bad_specs {
            let err = export_pdf(
                "# Hello",
                &ExportOptions::default(),
                &PdfOptions {
                    page: spec,
                    ..Default::default()
                },
            )
            .expect_err("invalid page spec must fail");
            assert!(
                matches!(err, PdfError::InvalidPageSpec(_)),
                "expected InvalidPageSpec, got {err:?}"
            );
        }
    }

    #[test]
    fn export_pdf_fallbacks_for_remote_missing_images_and_oversize_math() {
        let huge_math = "x+".repeat(MAX_TEX_BYTES);
        let md = format!(
            "\
# Fallbacks

![remote](https://example.com/nope.png)

![missing](does-not-exist.png)

Inline oversize ${huge_math}$ and empty/invalid $\\unknowncmd{{}}$.

$$
{huge_math}
$$
"
        );
        let pdf = export_pdf(&md, &ExportOptions::default(), &PdfOptions::default())
            .expect("fallbacks should still produce valid PDF");
        assert!(pdf.starts_with(b"%PDF-"));
        assert!(!pdf.is_empty());
    }
}
