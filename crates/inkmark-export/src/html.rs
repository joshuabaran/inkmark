use std::fmt::Write as _;

use crate::base64;
use crate::math;
use crate::model::{
    Alignment, Block, ExportDoc, FootnoteDef, Frontmatter, HtmlOptions, ImageAsset, Inline,
    ListItem,
};

const STYLESHEET: &str = r#":root {
  --bg: #ffffff;
  --fg: #1b1f23;
  --muted: #57606a;
  --border: #d0d7de;
  --surface: #f6f8fa;
  --link: #0969da;
  --quote-border: #d0d7de;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #0d1117;
    --fg: #e6edf3;
    --muted: #8b949e;
    --border: #30363d;
    --surface: #161b22;
    --link: #58a6ff;
    --quote-border: #3b434b;
  }
}
* { box-sizing: border-box; }
html { background: var(--bg); color: var(--fg); }
body {
  margin: 0;
  padding: 2rem 1.25rem;
  background: var(--bg);
  color: var(--fg);
  font-family: system-ui, -apple-system, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
  font-size: 16px;
  line-height: 1.65;
}
.inkmark-doc {
  max-width: 48rem;
  margin: 0 auto;
}
h1, h2, h3, h4, h5, h6 {
  margin-top: 1.6em;
  margin-bottom: 0.6em;
  line-height: 1.25;
  font-weight: 600;
}
h1 { font-size: 2rem; border-bottom: 1px solid var(--border); padding-bottom: 0.25em; }
h2 { font-size: 1.5rem; border-bottom: 1px solid var(--border); padding-bottom: 0.2em; }
h3 { font-size: 1.25rem; }
p, ul, ol, blockquote, pre, table, .im-math-display, .im-frontmatter {
  margin-top: 0;
  margin-bottom: 1rem;
}
a { color: var(--link); text-decoration: none; }
a:hover { text-decoration: underline; }
code, pre {
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", monospace;
  font-size: 0.9em;
}
code {
  background: var(--surface);
  padding: 0.15em 0.35em;
  border-radius: 4px;
}
pre {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 0.85rem 1rem;
  overflow-x: auto;
  line-height: 1.5;
}
pre code {
  background: transparent;
  padding: 0;
  border-radius: 0;
}
blockquote {
  margin-left: 0;
  padding: 0.1rem 1rem;
  border-left: 4px solid var(--quote-border);
  color: var(--muted);
}
hr {
  border: 0;
  border-top: 1px solid var(--border);
  margin: 1.5rem 0;
}
table {
  border-collapse: collapse;
  width: 100%;
  overflow-x: auto;
  display: block;
}
th, td {
  border: 1px solid var(--border);
  padding: 0.45rem 0.75rem;
  text-align: left;
}
th {
  background: var(--surface);
  font-weight: 600;
}
img {
  max-width: 100%;
  height: auto;
}
ul.im-task-list {
  list-style: none;
  padding-left: 1.25rem;
}
li.im-task-item input[type="checkbox"] {
  margin-right: 0.45rem;
  vertical-align: middle;
}
.im-frontmatter {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 0.75rem 1rem;
  font-size: 0.92rem;
}
.im-frontmatter dl {
  margin: 0;
  display: grid;
  grid-template-columns: max-content 1fr;
  gap: 0.25rem 1rem;
}
.im-frontmatter dt {
  font-weight: 600;
  color: var(--muted);
}
.im-frontmatter dd { margin: 0; }
.im-frontmatter pre {
  margin: 0;
  border: 0;
  padding: 0;
  background: transparent;
}
.im-math-inline svg {
  vertical-align: -0.15em;
  max-width: 100%;
  height: auto;
}
.im-math-display {
  text-align: center;
  overflow-x: auto;
  padding: 0.35rem 0;
}
.im-math-display svg {
  max-width: 100%;
  height: auto;
}
.im-image-placeholder {
  display: inline-block;
  padding: 0.2rem 0.5rem;
  border: 1px dashed var(--border);
  border-radius: 4px;
  color: var(--muted);
  font-size: 0.9em;
}
.im-footnotes {
  margin-top: 2rem;
  font-size: 0.92rem;
  color: var(--muted);
}
.im-footnote-ref a {
  text-decoration: none;
}
.im-footnote-backref {
  margin-left: 0.35rem;
}
@media print {
  :root {
    --bg: #ffffff;
    --fg: #000000;
    --muted: #333333;
    --border: #cccccc;
    --surface: #f5f5f5;
    --link: #000000;
    --quote-border: #888888;
  }
  @page { margin: 1.5cm; }
  body {
    padding: 0;
    background: #ffffff;
    color: #000000;
  }
  .inkmark-doc { max-width: none; }
  h1, h2, h3, h4, h5, h6 { break-after: avoid; page-break-after: avoid; }
  pre, table, figure, blockquote, .im-math-display, .im-frontmatter {
    break-inside: avoid;
    page-break-inside: avoid;
  }
  pre { white-space: pre-wrap; word-wrap: break-word; }
  table { display: table; }
}"#;

/// Renders a complete, self-contained HTML5 document with embedded CSS and
/// zero external network requests.
pub fn render_html_document(doc: &ExportDoc, opts: &HtmlOptions) -> String {
    let mut out = String::new();
    let lang = if opts.lang.trim().is_empty() {
        "en"
    } else {
        opts.lang.trim()
    };
    let title = doc.title.as_deref().unwrap_or("Document");

    out.push_str("<!DOCTYPE html>\n<html lang=\"");
    push_escaped_attr(&mut out, lang);
    out.push_str("\">\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    out.push_str("<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'\">\n");
    out.push_str("<title>");
    push_escaped_text(&mut out, title);
    out.push_str("</title>\n<style>\n");
    out.push_str(STYLESHEET);
    out.push_str("\n</style>\n</head>\n<body>\n<article class=\"inkmark-doc\">\n");

    render_body(doc, opts, &mut out);

    out.push_str("</article>\n</body>\n</html>\n");
    out
}

/// Renders only the inner semantic HTML fragment (for **Copy as HTML**).
pub fn render_html_fragment(doc: &ExportDoc, opts: &HtmlOptions) -> String {
    let mut out = String::new();
    render_body(doc, opts, &mut out);
    out
}

fn render_body(doc: &ExportDoc, opts: &HtmlOptions, out: &mut String) {
    if opts.include_frontmatter
        && let Some(fm) = &doc.frontmatter
    {
        render_frontmatter(fm, out);
    }
    for block in &doc.blocks {
        render_block(block, out);
    }
    if !doc.footnotes.is_empty() {
        render_footnotes(&doc.footnotes, out);
    }
}

fn render_frontmatter(fm: &Frontmatter, out: &mut String) {
    if !fm.entries.is_empty() {
        out.push_str("<aside class=\"im-frontmatter\"><dl>\n");
        for (key, value) in &fm.entries {
            out.push_str("<dt>");
            push_escaped_text(out, key);
            out.push_str("</dt><dd>");
            push_escaped_text(out, value);
            out.push_str("</dd>\n");
        }
        out.push_str("</dl></aside>\n");
    } else if !fm.raw.is_empty() {
        out.push_str("<aside class=\"im-frontmatter\"><pre>");
        for (i, line) in fm.raw.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            push_escaped_text(out, line);
        }
        out.push_str("</pre></aside>\n");
    }
}

fn render_block(block: &Block, out: &mut String) {
    match block {
        Block::Heading { level, id, content } => {
            let lvl = (*level).clamp(1, 6);
            let _ = write!(out, "<h{lvl}");
            if !id.is_empty() {
                out.push_str(" id=\"");
                push_escaped_attr(out, id);
                out.push('"');
            }
            out.push('>');
            render_inlines(content, out);
            let _ = writeln!(out, "</h{lvl}>");
        }
        Block::Paragraph(inlines) => {
            out.push_str("<p>");
            render_inlines(inlines, out);
            out.push_str("</p>\n");
        }
        Block::BlockQuote(blocks) => {
            out.push_str("<blockquote>\n");
            for child in blocks {
                render_block(child, out);
            }
            out.push_str("</blockquote>\n");
        }
        Block::List {
            ordered,
            start,
            tight,
            items,
        } => {
            let has_tasks = items.iter().any(|it| it.task.is_some());
            if *ordered {
                out.push_str("<ol");
                if *start != 1 {
                    let _ = write!(out, " start=\"{start}\"");
                }
                if has_tasks {
                    out.push_str(" class=\"im-task-list\"");
                }
                out.push_str(">\n");
            } else if has_tasks {
                out.push_str("<ul class=\"im-task-list\">\n");
            } else {
                out.push_str("<ul>\n");
            }
            for item in items {
                render_list_item(item, *tight, out);
            }
            out.push_str(if *ordered { "</ol>\n" } else { "</ul>\n" });
        }
        Block::CodeBlock { lang, code } => {
            out.push_str("<pre><code");
            if let Some(lang) = lang
                && !lang.is_empty()
            {
                out.push_str(" class=\"language-");
                push_escaped_attr(out, lang);
                out.push('"');
            }
            out.push('>');
            push_escaped_text(out, code);
            out.push_str("</code></pre>\n");
        }
        Block::HtmlBlock(raw) => {
            out.push_str("<pre class=\"im-raw-html\"><code>");
            push_escaped_text(out, raw);
            out.push_str("</code></pre>\n");
        }
        Block::ThematicBreak => {
            out.push_str("<hr>\n");
        }
        Block::Table {
            alignments,
            head,
            rows,
        } => {
            out.push_str("<table>\n");
            if !head.is_empty() {
                out.push_str("<thead>\n<tr>");
                for (col, cell) in head.iter().enumerate() {
                    out.push_str("<th");
                    push_alignment_attr(
                        alignments.get(col).copied().unwrap_or(Alignment::None),
                        out,
                    );
                    out.push('>');
                    render_inlines(cell, out);
                    out.push_str("</th>");
                }
                out.push_str("</tr>\n</thead>\n");
            }
            if !rows.is_empty() {
                out.push_str("<tbody>\n");
                for row in rows {
                    out.push_str("<tr>");
                    for (col, cell) in row.iter().enumerate() {
                        out.push_str("<td");
                        push_alignment_attr(
                            alignments.get(col).copied().unwrap_or(Alignment::None),
                            out,
                        );
                        out.push('>');
                        render_inlines(cell, out);
                        out.push_str("</td>");
                    }
                    out.push_str("</tr>\n");
                }
                out.push_str("</tbody>\n");
            }
            out.push_str("</table>\n");
        }
        Block::DisplayMath { tex } => {
            out.push_str("<div class=\"im-math-display\">");
            if let Some(svg) = math::render_svg(tex, true) {
                out.push_str(&svg);
            } else {
                out.push_str("<code>$$");
                push_escaped_text(out, tex);
                out.push_str("$$</code>");
            }
            out.push_str("</div>\n");
        }
    }
}

fn render_list_item(item: &ListItem, tight: bool, out: &mut String) {
    if item.task.is_some() {
        out.push_str("<li class=\"im-task-item\">");
    } else {
        out.push_str("<li>");
    }
    let checkbox = item.task.map(|checked| {
        if checked {
            "<input type=\"checkbox\" disabled checked>"
        } else {
            "<input type=\"checkbox\" disabled>"
        }
    });

    if tight && matches!(item.blocks.first(), Some(Block::Paragraph(_))) {
        if let Some(cb) = checkbox {
            out.push_str(cb);
        }
        if let Some(Block::Paragraph(inlines)) = item.blocks.first() {
            render_inlines(inlines, out);
        }
        for rest in item.blocks.iter().skip(1) {
            out.push('\n');
            render_block(rest, out);
        }
        out.push_str("</li>\n");
        return;
    }

    if let Some(cb) = checkbox {
        if let Some(Block::Paragraph(first_inlines)) = item.blocks.first() {
            out.push_str("<p>");
            out.push_str(cb);
            render_inlines(first_inlines, out);
            out.push_str("</p>\n");
            for rest in item.blocks.iter().skip(1) {
                render_block(rest, out);
            }
        } else {
            out.push_str(cb);
            for block in &item.blocks {
                render_block(block, out);
            }
        }
    } else {
        for block in &item.blocks {
            render_block(block, out);
        }
    }
    out.push_str("</li>\n");
}

fn push_alignment_attr(align: Alignment, out: &mut String) {
    match align {
        Alignment::None => {}
        Alignment::Left => out.push_str(" style=\"text-align:left\""),
        Alignment::Center => out.push_str(" style=\"text-align:center\""),
        Alignment::Right => out.push_str(" style=\"text-align:right\""),
    }
}

fn render_inlines(inlines: &[Inline], out: &mut String) {
    for inline in inlines {
        match inline {
            Inline::Text(text) => push_escaped_text(out, text),
            Inline::Code(code) => {
                out.push_str("<code>");
                push_escaped_text(out, code);
                out.push_str("</code>");
            }
            Inline::Emphasis(children) => {
                out.push_str("<em>");
                render_inlines(children, out);
                out.push_str("</em>");
            }
            Inline::Strong(children) => {
                out.push_str("<strong>");
                render_inlines(children, out);
                out.push_str("</strong>");
            }
            Inline::Strikethrough(children) => {
                out.push_str("<del>");
                render_inlines(children, out);
                out.push_str("</del>");
            }
            Inline::Link {
                dest,
                title,
                content,
            } => {
                if is_safe_href(dest) {
                    out.push_str("<a href=\"");
                    push_escaped_attr(out, dest);
                    out.push('"');
                    if !title.is_empty() {
                        out.push_str(" title=\"");
                        push_escaped_attr(out, title);
                        out.push('"');
                    }
                    out.push('>');
                    render_inlines(content, out);
                    out.push_str("</a>");
                } else {
                    out.push_str("<span>");
                    render_inlines(content, out);
                    out.push_str("</span>");
                }
            }
            Inline::Image {
                title, alt, asset, ..
            } => match asset {
                ImageAsset::Inline { mime, bytes } => {
                    let b64 = base64::encode(bytes);
                    out.push_str("<img src=\"data:");
                    out.push_str(mime);
                    out.push_str(";base64,");
                    out.push_str(&b64);
                    out.push_str("\" alt=\"");
                    push_escaped_attr(out, alt);
                    out.push('"');
                    if !title.is_empty() {
                        out.push_str(" title=\"");
                        push_escaped_attr(out, title);
                        out.push('"');
                    }
                    out.push('>');
                }
                ImageAsset::Remote { url } => {
                    let label = if alt.is_empty() {
                        url.as_str()
                    } else {
                        alt.as_str()
                    };
                    out.push_str("<span class=\"im-image-placeholder\" data-url=\"");
                    push_escaped_attr(out, url);
                    out.push_str("\">[Remote image: ");
                    push_escaped_text(out, label);
                    out.push_str("]</span>");
                }
                ImageAsset::Missing { dest, reason } => {
                    let label = if alt.is_empty() {
                        dest.as_str()
                    } else {
                        alt.as_str()
                    };
                    out.push_str("<span class=\"im-image-placeholder\">[Image unavailable: ");
                    push_escaped_text(out, label);
                    out.push_str(" (");
                    push_escaped_text(out, reason);
                    out.push_str(")]</span>");
                }
            },
            Inline::FootnoteRef { number, .. } => {
                let _ = write!(
                    out,
                    "<sup class=\"im-footnote-ref\" id=\"fnref-{number}\"><a href=\"#fn-{number}\">{number}</a></sup>"
                );
            }
            Inline::Math { tex, display } => {
                let cls = if *display {
                    "im-math-display"
                } else {
                    "im-math-inline"
                };
                let _ = write!(out, "<span class=\"{cls}\">");
                if let Some(svg) = math::render_svg(tex, *display) {
                    out.push_str(&svg);
                } else {
                    let delim = if *display { "$$" } else { "$" };
                    out.push_str("<code>");
                    out.push_str(delim);
                    push_escaped_text(out, tex);
                    out.push_str(delim);
                    out.push_str("</code>");
                }
                out.push_str("</span>");
            }
            Inline::RawHtml(raw) => {
                out.push_str("<code class=\"im-raw-html\">");
                push_escaped_text(out, raw);
                out.push_str("</code>");
            }
            Inline::SoftBreak => out.push('\n'),
            Inline::HardBreak => out.push_str("<br>\n"),
        }
    }
}

fn render_footnotes(footnotes: &[FootnoteDef], out: &mut String) {
    out.push_str("<section class=\"im-footnotes\">\n<hr>\n<ol>\n");
    for def in footnotes {
        let _ = write!(out, "<li id=\"fn-{}\">", def.number);
        if let Some((last, init)) = def.blocks.split_last() {
            for b in init {
                render_block(b, out);
            }
            match last {
                Block::Paragraph(inlines) => {
                    out.push_str("<p>");
                    render_inlines(inlines, out);
                    let _ = writeln!(
                        out,
                        " <a class=\"im-footnote-backref\" href=\"#fnref-{}\" aria-label=\"Back to content\">↩</a></p>",
                        def.number
                    );
                }
                other => {
                    render_block(other, out);
                    let _ = writeln!(
                        out,
                        "<p><a class=\"im-footnote-backref\" href=\"#fnref-{}\" aria-label=\"Back to content\">↩</a></p>",
                        def.number
                    );
                }
            }
        }
        out.push_str("</li>\n");
    }
    out.push_str("</ol>\n</section>\n");
}

fn is_safe_href(dest: &str) -> bool {
    let trimmed = dest.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return true;
    }
    let scheme_end = trimmed.find([':', '/', '?', '#']);
    match scheme_end {
        Some(idx) if trimmed.as_bytes()[idx] == b':' => {
            let scheme = &trimmed[..idx];
            scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || scheme.eq_ignore_ascii_case("mailto")
        }
        _ => true,
    }
}

fn push_escaped_text(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn push_escaped_attr(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}
