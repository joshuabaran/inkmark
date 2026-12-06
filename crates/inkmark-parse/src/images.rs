use std::collections::HashMap;
use std::ops::Range;

use inkmark_buffer::Document;
use pulldown_cmark::{BrokenLink, CowStr, Event, Parser, Tag};

use crate::links::leaf_reparse_scope;
use crate::normalize_label;
use crate::pulldown::GFM_OPTIONS;
use crate::tree::Leaf;

/// An image in a piece of Markdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineImage {
    /// Bytes of `![alt](dest "title")` within the text parsed.
    pub range: Range<usize>,
    pub dest: String,
    pub alt: String,
}

/// Images in `src`, in order. `src` is parsed on its own; reference-style
/// images (`![alt][label]`) resolve through `link_defs` (the document's
/// [`ParseOutput::link_defs`](crate::ParseOutput::link_defs)).
pub fn inline_images(src: &str, link_defs: &HashMap<String, String>) -> Vec<InlineImage> {
    let mut images: Vec<InlineImage> = Vec::new();
    let mut depth = 0;
    let resolve = |link: BrokenLink| {
        link_defs
            .get(&normalize_label(&link.reference))
            .map(|dest| (CowStr::from(dest.clone()), CowStr::from("")))
    };
    let parser = Parser::new_with_broken_link_callback(src, GFM_OPTIONS, Some(resolve));
    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                if depth == 0 {
                    images.push(InlineImage {
                        range,
                        dest: dest_url.into_string(),
                        alt: String::new(),
                    });
                }
                depth += 1;
            }
            Event::End(pulldown_cmark::TagEnd::Image) => depth -= 1,
            Event::Text(text) | Event::Code(text) | Event::InlineHtml(text) if depth > 0 => {
                if let Some(image) = images.last_mut() {
                    image.alt.push_str(&text);
                }
            }
            Event::SoftBreak | Event::HardBreak if depth > 0 => {
                if let Some(image) = images.last_mut() {
                    image.alt.push(' ');
                }
            }
            _ => {}
        }
    }
    images
}

/// Images in `leaf`, with `range` in document byte offsets. Re-parses a
/// bounded scope around `leaf` so multi-line images inside blockquotes keep
/// their `> ` prefixes without re-parsing a huge container.
pub fn leaf_images(
    doc: &Document,
    leaf: &Leaf,
    link_defs: &HashMap<String, String>,
) -> Vec<InlineImage> {
    let Some(scope) = leaf_reparse_scope(doc, leaf) else {
        return Vec::new();
    };
    let text = doc.slice(scope.clone());
    inline_images(&text, link_defs)
        .into_iter()
        .filter_map(|mut img| {
            let start = scope.start + img.range.start;
            let end = scope.start + img.range.end;
            if start >= leaf.block.range.start && end <= leaf.block.range.end {
                img.range = start..end;
                Some(img)
            } else {
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MarkdownParser;

    #[test]
    fn finds_images_with_destinations_and_alt_text() {
        let src = "See ![a *cat*](img/cat.png \"Cat\") and ![](<my dog.jpg>).\n![\\]](x.gif)";
        let images = inline_images(src, &HashMap::new());
        assert_eq!(images.len(), 3);
        assert_eq!(
            &src[images[0].range.clone()],
            "![a *cat*](img/cat.png \"Cat\")"
        );
        assert_eq!(images[0].dest, "img/cat.png");
        assert_eq!(images[0].alt, "a cat");
        assert_eq!(images[1].dest, "my dog.jpg");
        assert_eq!(images[2].alt, "]");
        assert!(inline_images("no images, just a [link](x.png)", &HashMap::new()).is_empty());
    }

    #[test]
    fn alt_text_keeps_breaks_and_inline_html() {
        // Regression for #18.
        assert_eq!(
            inline_images("![foo\nbar](u.png)", &HashMap::new())[0].alt,
            "foo bar"
        );
        assert_eq!(
            inline_images("![a <b> c](u.png)", &HashMap::new())[0].alt,
            "a <b> c"
        );
    }

    #[test]
    fn reference_images_resolve_through_document_definitions() {
        let defs = crate::PulldownParser
            .parse("Body.\n\n[Logo  Image]: img/logo.png \"Logo\"\n")
            .link_defs;
        assert_eq!(
            defs.get("logo image").map(String::as_str),
            Some("img/logo.png")
        );
        let images = inline_images("A ![logo][logo image] and ![missing][nope].", &defs);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].dest, "img/logo.png");
        assert_eq!(images[0].alt, "logo");
    }

    #[test]
    fn gfm_options_and_multiline_blockquote_images() {
        // GFM strikethrough wrapping an image.
        let gfm = inline_images("~~![old](old.png)~~", &HashMap::new());
        assert_eq!(gfm.len(), 1);
        assert_eq!(gfm[0].dest, "old.png");
        assert_eq!(gfm[0].alt, "old");

        // Multi-line image inside a blockquote.
        let src = "> ![alt\n> text](img.png)\n\n> second\n";
        let doc = Document::from_text(src);
        let out = crate::GfmParser.parse(src);
        let leaf = out.blocks.leaves_from(0).next().unwrap();
        let imgs = leaf_images(&doc, &leaf, &out.link_defs);
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].dest, "img.png");
        assert_eq!(imgs[0].alt, "alt text");
        assert_eq!(&src[imgs[0].range.clone()], "![alt\n> text](img.png)");
    }

    #[test]
    fn leaf_images_in_large_blockquote_stay_bounded_and_resolve() {
        let mut src = String::new();
        for i in 0..2000 {
            src.push_str(&format!("> filler paragraph {i} with some words\n>\n"));
        }
        src.push_str("> ![tail\n> alt](tail.png)\n");
        let doc = Document::from_text(&src);
        let out = crate::GfmParser.parse(&src);
        let pos = src.rfind("tail.png").unwrap();
        let leaf = out
            .blocks
            .leaves_from(pos)
            .next()
            .filter(|l| l.block.range.contains(&pos))
            .unwrap();
        let scope = leaf_reparse_scope(&doc, &leaf).unwrap();
        assert!(
            scope.len() < 128,
            "expected O(leaf) scope, got {} bytes",
            scope.len()
        );
        let imgs = leaf_images(&doc, &leaf, &out.link_defs);
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].dest, "tail.png");
        assert_eq!(imgs[0].alt, "tail alt");
    }
}
