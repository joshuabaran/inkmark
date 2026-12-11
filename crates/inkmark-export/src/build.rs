use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use image::{ImageFormat, ImageReader, Limits};
use pulldown_cmark::{
    Alignment as CmAlignment, CodeBlockKind, Event, HeadingLevel, LinkType, Options, Parser, Tag,
    TagEnd,
};
use resvg::usvg;

use crate::model::{
    Alignment, Block, ExportDoc, ExportOptions, FootnoteDef, Frontmatter, ImageAsset, Inline,
    ListItem,
};

/// Maximum local image size (in bytes) read and embedded as base64.
pub const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

/// Maximum aggregate size (in bytes) of all local images embedded in a single document.
pub const MAX_TOTAL_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

const MAX_IMAGE_DIMENSION: u32 = 16_384;
const MAX_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;
const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
const MAX_NESTING_DEPTH: usize = 64;

/// Builds a self-contained [`ExportDoc`] from Markdown `src`.
pub fn build_export_doc(src: &str, opts: &ExportOptions<'_>) -> ExportDoc {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let (frontmatter, body) = match inkmark_parse::leading_frontmatter_end(src) {
        Some(end) => {
            let fm = parse_frontmatter(&src[..end]);
            (Some(fm), &src[end..])
        }
        None => (None, src),
    };

    let mut builder = Builder::new(opts);
    builder.parse_body(body);
    let (blocks, footnotes, first_h1) = builder.finish();

    let fm_title = frontmatter.as_ref().and_then(|fm| {
        fm.entries
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case("title") && !v.trim().is_empty())
            .map(|(_, v)| v.trim().to_owned())
    });

    let title = fm_title
        .or(first_h1)
        .or_else(|| opts.fallback_title.map(str::to_owned));

    ExportDoc {
        title,
        frontmatter,
        blocks,
        footnotes,
    }
}

#[derive(Clone, Debug)]
enum RawInline {
    Text(String),
    Code(String),
    Math {
        tex: String,
        display: bool,
    },
    Emphasis(Vec<RawInline>),
    Strong(Vec<RawInline>),
    Strikethrough(Vec<RawInline>),
    Link {
        dest: String,
        title: String,
        content: Vec<RawInline>,
    },
    Image {
        dest: String,
        title: String,
        alt: String,
        asset: ImageAsset,
    },
    FootnoteRef {
        label: String,
        number: usize,
    },
    RawHtml(String),
    SoftBreak,
    HardBreak,
}

enum BlockFrame {
    Root(Vec<Block>),
    BlockQuote(Vec<Block>),
    List {
        ordered: bool,
        start: u64,
        tight: bool,
        items: Vec<ListItem>,
    },
    Item {
        task: Option<bool>,
        blocks: Vec<Block>,
        pending_inlines: Vec<RawInline>,
    },
    Heading {
        level: u8,
        inlines: Vec<RawInline>,
    },
    Paragraph {
        inlines: Vec<RawInline>,
    },
    CodeBlock {
        lang: Option<String>,
        code: String,
    },
    HtmlBlock(String),
    Table {
        alignments: Vec<Alignment>,
        head: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    TableHead(Vec<Vec<Inline>>),
    TableRow(Vec<Vec<Inline>>),
    TableCell(Vec<RawInline>),
    FootnoteDef {
        label: String,
        blocks: Vec<Block>,
    },
}

enum InlineFrame {
    Emphasis(Vec<RawInline>),
    Strong(Vec<RawInline>),
    Strikethrough(Vec<RawInline>),
    Link {
        dest: String,
        title: String,
        content: Vec<RawInline>,
    },
    Image {
        dest: String,
        title: String,
        alt: String,
    },
}

struct Builder<'a> {
    opts: &'a ExportOptions<'a>,
    canonical_base_dir: Option<PathBuf>,
    image_cache: HashMap<PathBuf, Result<(&'static str, Vec<u8>), String>>,
    total_inline_image_bytes: u64,
    blocks: Vec<BlockFrame>,
    inlines: Vec<InlineFrame>,
    container_depth: usize,
    skipped_blockquotes: usize,
    skipped_lists: usize,
    skipped_items: usize,
    skipped_emphasis: usize,
    skipped_strong: usize,
    skipped_strikethrough: usize,
    skipped_links: usize,
    skipped_images: usize,
    used_ids: HashSet<String>,
    id_counters: HashMap<String, usize>,
    first_h1: Option<String>,
    footnote_order: Vec<String>,
    footnote_numbers: HashMap<String, usize>,
    footnote_defs: HashMap<String, Vec<Block>>,
}

impl<'a> Builder<'a> {
    fn new(opts: &'a ExportOptions<'a>) -> Self {
        let canonical_base_dir = opts.base_dir.and_then(|base| fs::canonicalize(base).ok());
        Self {
            opts,
            canonical_base_dir,
            image_cache: HashMap::new(),
            total_inline_image_bytes: 0,
            blocks: vec![BlockFrame::Root(Vec::new())],
            inlines: Vec::new(),
            container_depth: 0,
            skipped_blockquotes: 0,
            skipped_lists: 0,
            skipped_items: 0,
            skipped_emphasis: 0,
            skipped_strong: 0,
            skipped_strikethrough: 0,
            skipped_links: 0,
            skipped_images: 0,
            used_ids: HashSet::new(),
            id_counters: HashMap::new(),
            first_h1: None,
            footnote_order: Vec::new(),
            footnote_numbers: HashMap::new(),
            footnote_defs: HashMap::new(),
        }
    }

    fn parse_body(&mut self, body: &str) {
        let options = Options::ENABLE_TABLES
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_MATH;

        for event in Parser::new_ext(body, options) {
            match event {
                Event::Start(tag) => self.start_tag(tag),
                Event::End(tag) => self.end_tag(tag),
                Event::Text(text) => {
                    if let Some(BlockFrame::CodeBlock { code, .. }) = self.blocks.last_mut() {
                        code.push_str(&text);
                    } else if let Some(BlockFrame::HtmlBlock(html)) = self.blocks.last_mut() {
                        html.push_str(&text);
                    } else {
                        self.push_inline(RawInline::Text(text.into_string()));
                    }
                }
                Event::Code(code) => self.push_inline(RawInline::Code(code.into_string())),
                Event::Html(html) => {
                    if let Some(BlockFrame::HtmlBlock(buf)) = self.blocks.last_mut() {
                        buf.push_str(&html);
                    } else {
                        self.push_block(Block::HtmlBlock(html.into_string()));
                    }
                }
                Event::InlineHtml(html) => {
                    self.push_inline(RawInline::RawHtml(html.into_string()));
                }
                Event::FootnoteReference(label) => {
                    let label = label.into_string();
                    let number = self.footnote_number(&label);
                    self.push_inline(RawInline::FootnoteRef { label, number });
                }
                Event::SoftBreak => self.push_inline(RawInline::SoftBreak),
                Event::HardBreak => self.push_inline(RawInline::HardBreak),
                Event::Rule => {
                    self.flush_item_inlines();
                    self.push_block(Block::ThematicBreak);
                }
                Event::TaskListMarker(checked) => {
                    if let Some(BlockFrame::Item { task, .. }) = self.blocks.last_mut() {
                        *task = Some(checked);
                    }
                }
                Event::InlineMath(tex) => {
                    self.push_inline(RawInline::Math {
                        tex: tex.into_string(),
                        display: false,
                    });
                }
                Event::DisplayMath(tex) => {
                    let trimmed = tex.trim().to_owned();
                    if self.inlines.is_empty()
                        && matches!(
                            self.blocks.last(),
                            Some(
                                BlockFrame::Root(_)
                                    | BlockFrame::BlockQuote(_)
                                    | BlockFrame::FootnoteDef { .. }
                            )
                        )
                    {
                        self.push_block(Block::DisplayMath { tex: trimmed });
                    } else {
                        self.push_inline(RawInline::Math {
                            tex: trimmed,
                            display: true,
                        });
                    }
                }
            }
        }
    }

    fn finish(mut self) -> (Vec<Block>, Vec<FootnoteDef>, Option<String>) {
        let blocks = match self.blocks.pop() {
            Some(BlockFrame::Root(b)) => b,
            _ => Vec::new(),
        };
        let mut footnotes = Vec::new();
        for label in self.footnote_order {
            if let Some(&number) = self.footnote_numbers.get(&label)
                && let Some(def_blocks) = self.footnote_defs.remove(&label)
            {
                footnotes.push(FootnoteDef {
                    label,
                    number,
                    blocks: def_blocks,
                });
            }
        }
        (blocks, footnotes, self.first_h1)
    }

    fn footnote_number(&mut self, label: &str) -> usize {
        if let Some(&num) = self.footnote_numbers.get(label) {
            return num;
        }
        let num = self.footnote_order.len() + 1;
        self.footnote_order.push(label.to_owned());
        self.footnote_numbers.insert(label.to_owned(), num);
        num
    }

    fn flush_item_inlines(&mut self) {
        if let Some(BlockFrame::Item {
            blocks,
            pending_inlines,
            ..
        }) = self.blocks.last_mut()
            && !pending_inlines.is_empty()
        {
            let raw = std::mem::take(pending_inlines);
            blocks.push(paragraph_or_display_math(raw));
        }
    }

    fn start_tag(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if matches!(self.blocks.last(), Some(BlockFrame::Item { .. })) {
                    self.flush_item_inlines();
                    let len = self.blocks.len();
                    if len >= 2
                        && let BlockFrame::List { tight, .. } = &mut self.blocks[len - 2]
                    {
                        *tight = false;
                    }
                }
                self.blocks.push(BlockFrame::Paragraph {
                    inlines: Vec::new(),
                });
            }
            Tag::Heading { level, .. } => {
                self.flush_item_inlines();
                let level_num = match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                };
                self.blocks.push(BlockFrame::Heading {
                    level: level_num,
                    inlines: Vec::new(),
                });
            }
            Tag::BlockQuote(_) => {
                self.flush_item_inlines();
                if self.container_depth >= MAX_NESTING_DEPTH {
                    self.skipped_blockquotes += 1;
                } else {
                    self.container_depth += 1;
                    self.blocks.push(BlockFrame::BlockQuote(Vec::new()));
                }
            }
            Tag::CodeBlock(kind) => {
                self.flush_item_inlines();
                let lang = match kind {
                    CodeBlockKind::Indented => None,
                    CodeBlockKind::Fenced(info) => {
                        let first = info.split_whitespace().next().unwrap_or("");
                        (!first.is_empty()).then(|| first.to_owned())
                    }
                };
                self.blocks.push(BlockFrame::CodeBlock {
                    lang,
                    code: String::new(),
                });
            }
            Tag::HtmlBlock => {
                self.flush_item_inlines();
                self.blocks.push(BlockFrame::HtmlBlock(String::new()));
            }
            Tag::List(start) => {
                self.flush_item_inlines();
                if self.container_depth >= MAX_NESTING_DEPTH {
                    self.skipped_lists += 1;
                } else {
                    self.container_depth += 1;
                    self.blocks.push(BlockFrame::List {
                        ordered: start.is_some(),
                        start: start.unwrap_or(1),
                        tight: true,
                        items: Vec::new(),
                    });
                }
            }
            Tag::Item => {
                if self.skipped_lists > 0 {
                    self.skipped_items += 1;
                } else {
                    self.blocks.push(BlockFrame::Item {
                        task: None,
                        blocks: Vec::new(),
                        pending_inlines: Vec::new(),
                    });
                }
            }
            Tag::FootnoteDefinition(label) => {
                self.blocks.push(BlockFrame::FootnoteDef {
                    label: label.into_string(),
                    blocks: Vec::new(),
                });
            }
            Tag::Table(aligns) => {
                self.flush_item_inlines();
                let alignments = aligns
                    .into_iter()
                    .map(|a| match a {
                        CmAlignment::None => Alignment::None,
                        CmAlignment::Left => Alignment::Left,
                        CmAlignment::Center => Alignment::Center,
                        CmAlignment::Right => Alignment::Right,
                    })
                    .collect();
                self.blocks.push(BlockFrame::Table {
                    alignments,
                    head: Vec::new(),
                    rows: Vec::new(),
                });
            }
            Tag::TableHead => {
                self.blocks.push(BlockFrame::TableHead(Vec::new()));
            }
            Tag::TableRow => {
                self.blocks.push(BlockFrame::TableRow(Vec::new()));
            }
            Tag::TableCell => {
                self.blocks.push(BlockFrame::TableCell(Vec::new()));
            }
            Tag::Emphasis => {
                if self.inlines.len() >= MAX_NESTING_DEPTH {
                    self.skipped_emphasis += 1;
                } else {
                    self.inlines.push(InlineFrame::Emphasis(Vec::new()));
                }
            }
            Tag::Strong => {
                if self.inlines.len() >= MAX_NESTING_DEPTH {
                    self.skipped_strong += 1;
                } else {
                    self.inlines.push(InlineFrame::Strong(Vec::new()));
                }
            }
            Tag::Strikethrough => {
                if self.inlines.len() >= MAX_NESTING_DEPTH {
                    self.skipped_strikethrough += 1;
                } else {
                    self.inlines.push(InlineFrame::Strikethrough(Vec::new()));
                }
            }
            Tag::Link {
                link_type,
                dest_url,
                title,
                ..
            } => {
                if self.inlines.len() >= MAX_NESTING_DEPTH {
                    self.skipped_links += 1;
                } else {
                    let dest = if link_type == LinkType::Email
                        && !has_scheme_ignore_case(&dest_url, "mailto:")
                    {
                        format!("mailto:{dest_url}")
                    } else {
                        dest_url.into_string()
                    };
                    self.inlines.push(InlineFrame::Link {
                        dest,
                        title: title.into_string(),
                        content: Vec::new(),
                    });
                }
            }
            Tag::Image {
                dest_url, title, ..
            } => {
                if self.inlines.len() >= MAX_NESTING_DEPTH {
                    self.skipped_images += 1;
                } else {
                    self.inlines.push(InlineFrame::Image {
                        dest: dest_url.into_string(),
                        title: title.into_string(),
                        alt: String::new(),
                    });
                }
            }
            Tag::MetadataBlock(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Superscript
            | Tag::Subscript => {}
        }
    }

    fn end_tag(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                if let Some(BlockFrame::Paragraph { inlines }) = self.blocks.pop() {
                    self.push_block(paragraph_or_display_math(inlines));
                }
            }
            TagEnd::Heading(_) => {
                if let Some(BlockFrame::Heading { level, inlines }) = self.blocks.pop() {
                    let content = transform_inlines(inlines, InlineExpansion::Autolinks);
                    let plain = plain_text_of(&content);
                    if level == 1 && self.first_h1.is_none() && !plain.trim().is_empty() {
                        self.first_h1 = Some(plain.trim().to_owned());
                    }
                    let id = self.unique_heading_id(&plain);
                    self.push_block(Block::Heading { level, id, content });
                }
            }
            TagEnd::BlockQuote(_) => {
                if self.skipped_blockquotes > 0 {
                    self.skipped_blockquotes -= 1;
                } else if let Some(BlockFrame::BlockQuote(blocks)) = self.blocks.pop() {
                    self.container_depth = self.container_depth.saturating_sub(1);
                    self.push_block(Block::BlockQuote(blocks));
                }
            }
            TagEnd::CodeBlock => {
                if let Some(BlockFrame::CodeBlock { lang, code }) = self.blocks.pop() {
                    self.push_block(Block::CodeBlock { lang, code });
                }
            }
            TagEnd::HtmlBlock => {
                if let Some(BlockFrame::HtmlBlock(html)) = self.blocks.pop() {
                    self.push_block(Block::HtmlBlock(html));
                }
            }
            TagEnd::List(_) => {
                if self.skipped_lists > 0 {
                    self.skipped_lists -= 1;
                } else if let Some(BlockFrame::List {
                    ordered,
                    start,
                    tight,
                    items,
                }) = self.blocks.pop()
                {
                    self.container_depth = self.container_depth.saturating_sub(1);
                    self.push_block(Block::List {
                        ordered,
                        start,
                        tight,
                        items,
                    });
                }
            }
            TagEnd::Item => {
                if self.skipped_items > 0 {
                    self.skipped_items -= 1;
                    self.flush_item_inlines();
                } else {
                    self.flush_item_inlines();
                    if let Some(BlockFrame::Item { task, blocks, .. }) = self.blocks.pop()
                        && let Some(BlockFrame::List { items, .. }) = self.blocks.last_mut()
                    {
                        items.push(ListItem { task, blocks });
                    }
                }
            }
            TagEnd::FootnoteDefinition => {
                if let Some(BlockFrame::FootnoteDef { label, blocks }) = self.blocks.pop() {
                    self.footnote_defs.entry(label).or_insert(blocks);
                }
            }
            TagEnd::Table => {
                if let Some(BlockFrame::Table {
                    alignments,
                    head,
                    rows,
                }) = self.blocks.pop()
                {
                    self.push_block(Block::Table {
                        alignments,
                        head,
                        rows,
                    });
                }
            }
            TagEnd::TableHead => {
                if let Some(BlockFrame::TableHead(cells)) = self.blocks.pop()
                    && let Some(BlockFrame::Table { head, .. }) = self.blocks.last_mut()
                {
                    *head = cells;
                }
            }
            TagEnd::TableRow => {
                if let Some(BlockFrame::TableRow(cells)) = self.blocks.pop()
                    && let Some(BlockFrame::Table { rows, .. }) = self.blocks.last_mut()
                {
                    rows.push(cells);
                }
            }
            TagEnd::TableCell => {
                if let Some(BlockFrame::TableCell(inlines)) = self.blocks.pop() {
                    let cell = transform_inlines(inlines, InlineExpansion::Autolinks);
                    match self.blocks.last_mut() {
                        Some(BlockFrame::TableHead(cells)) | Some(BlockFrame::TableRow(cells)) => {
                            cells.push(cell);
                        }
                        _ => {}
                    }
                }
            }
            TagEnd::Emphasis => {
                if self.skipped_emphasis > 0 {
                    self.skipped_emphasis -= 1;
                } else if let Some(InlineFrame::Emphasis(content)) = self.inlines.pop() {
                    self.push_inline(RawInline::Emphasis(content));
                }
            }
            TagEnd::Strong => {
                if self.skipped_strong > 0 {
                    self.skipped_strong -= 1;
                } else if let Some(InlineFrame::Strong(content)) = self.inlines.pop() {
                    self.push_inline(RawInline::Strong(content));
                }
            }
            TagEnd::Strikethrough => {
                if self.skipped_strikethrough > 0 {
                    self.skipped_strikethrough -= 1;
                } else if let Some(InlineFrame::Strikethrough(content)) = self.inlines.pop() {
                    self.push_inline(RawInline::Strikethrough(content));
                }
            }
            TagEnd::Link => {
                if self.skipped_links > 0 {
                    self.skipped_links -= 1;
                } else if let Some(InlineFrame::Link {
                    dest,
                    title,
                    content,
                }) = self.inlines.pop()
                {
                    self.push_inline(RawInline::Link {
                        dest,
                        title,
                        content,
                    });
                }
            }
            TagEnd::Image => {
                if self.skipped_images > 0 {
                    self.skipped_images -= 1;
                } else if let Some(InlineFrame::Image { dest, title, alt }) = self.inlines.pop() {
                    let asset = self.resolve_image(&dest);
                    self.push_inline(RawInline::Image {
                        dest,
                        title,
                        alt,
                        asset,
                    });
                }
            }
            TagEnd::MetadataBlock(_)
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::Superscript
            | TagEnd::Subscript => {}
        }
    }

    fn push_block(&mut self, block: Block) {
        match self.blocks.last_mut() {
            Some(BlockFrame::Root(blocks))
            | Some(BlockFrame::BlockQuote(blocks))
            | Some(BlockFrame::FootnoteDef { blocks, .. }) => blocks.push(block),
            Some(BlockFrame::Item { blocks, .. }) => blocks.push(block),
            _ => {}
        }
    }

    fn push_inline(&mut self, inline: RawInline) {
        if let Some(frame) = self.inlines.last_mut() {
            match frame {
                InlineFrame::Emphasis(v)
                | InlineFrame::Strong(v)
                | InlineFrame::Strikethrough(v)
                | InlineFrame::Link { content: v, .. } => v.push(inline),
                InlineFrame::Image { alt, .. } => {
                    append_raw_alt(alt, &inline);
                }
            }
            return;
        }
        match self.blocks.last_mut() {
            Some(BlockFrame::Paragraph { inlines })
            | Some(BlockFrame::Heading { inlines, .. })
            | Some(BlockFrame::TableCell(inlines))
            | Some(BlockFrame::Item {
                pending_inlines: inlines,
                ..
            }) => inlines.push(inline),
            Some(BlockFrame::Root(blocks))
            | Some(BlockFrame::BlockQuote(blocks))
            | Some(BlockFrame::FootnoteDef { blocks, .. }) => {
                let mut converted = transform_inlines(vec![inline], InlineExpansion::Autolinks);
                if let Some(Block::Paragraph(prev)) = blocks.last_mut() {
                    prev.append(&mut converted);
                } else if !converted.is_empty() {
                    blocks.push(Block::Paragraph(converted));
                }
            }
            _ => {}
        }
    }

    fn unique_heading_id(&mut self, plain: &str) -> String {
        let base = inkmark_parse::slug(plain);
        if base.is_empty() {
            return String::new();
        }
        if !is_reserved_id(&base) && self.used_ids.insert(base.clone()) {
            return base;
        }
        let mut suffix = *self.id_counters.get(&base).unwrap_or(&1);
        loop {
            let candidate = format!("{base}-{suffix}");
            suffix += 1;
            if !is_reserved_id(&candidate) && self.used_ids.insert(candidate.clone()) {
                self.id_counters.insert(base, suffix);
                return candidate;
            }
        }
    }

    fn resolve_image(&mut self, dest: &str) -> ImageAsset {
        let trimmed = dest.trim();
        if trimmed.is_empty() {
            return ImageAsset::Missing {
                dest: dest.to_owned(),
                reason: "empty image path".to_owned(),
            };
        }
        if has_scheme_ignore_case(trimmed, "http://") || has_scheme_ignore_case(trimmed, "https://")
        {
            return ImageAsset::Remote {
                url: trimmed.to_owned(),
            };
        }
        if has_scheme_ignore_case(trimmed, "data:") {
            return ImageAsset::Missing {
                dest: dest.to_owned(),
                reason: "data URLs are not embedded".to_owned(),
            };
        }

        let raw_path = if has_scheme_ignore_case(trimmed, "file://") {
            let after = &trimmed[7..];
            if has_scheme_ignore_case(after, "localhost/") {
                &after[9..]
            } else if after.starts_with('/') {
                after
            } else {
                return ImageAsset::Missing {
                    dest: dest.to_owned(),
                    reason: "unsupported file URL".to_owned(),
                };
            }
        } else if trimmed.contains("://") {
            return ImageAsset::Missing {
                dest: dest.to_owned(),
                reason: "unsupported URL scheme".to_owned(),
            };
        } else {
            trimmed
        };

        let without_suffix = raw_path.split(['?', '#']).next().unwrap_or(raw_path);
        let decoded = percent_decode(without_suffix);
        let path = PathBuf::from(&decoded);
        let resolved = if path.is_relative() {
            let Some(base) = self.opts.base_dir else {
                return ImageAsset::Missing {
                    dest: dest.to_owned(),
                    reason: "no base directory for relative image".to_owned(),
                };
            };
            base.join(&path)
        } else {
            path
        };

        let canonical = match fs::canonicalize(&resolved) {
            Ok(p) => p,
            Err(e) => {
                let reason = match e.kind() {
                    std::io::ErrorKind::NotFound => "file not found".to_owned(),
                    _ => e.to_string(),
                };
                return ImageAsset::Missing {
                    dest: dest.to_owned(),
                    reason,
                };
            }
        };

        if !self.opts.allow_external_images {
            let confined = self
                .canonical_base_dir
                .as_deref()
                .is_some_and(|base| canonical.starts_with(base));
            if !confined {
                return ImageAsset::Missing {
                    dest: dest.to_owned(),
                    reason: "outside the note's folder".to_owned(),
                };
            }
        }

        if !self.image_cache.contains_key(&canonical) {
            let loaded = read_local_image(&canonical);
            self.image_cache.insert(canonical.clone(), loaded);
        }

        match self.image_cache.get(&canonical) {
            Some(Ok((mime, bytes))) => {
                let size = bytes.len() as u64;
                if self.total_inline_image_bytes.saturating_add(size) > MAX_TOTAL_IMAGE_BYTES {
                    return ImageAsset::Missing {
                        dest: dest.to_owned(),
                        reason: format!(
                            "total embedded images exceed {} MiB limit",
                            MAX_TOTAL_IMAGE_BYTES / (1024 * 1024)
                        ),
                    };
                }
                self.total_inline_image_bytes += size;
                ImageAsset::Inline {
                    mime,
                    bytes: bytes.clone(),
                }
            }
            Some(Err(reason)) => ImageAsset::Missing {
                dest: dest.to_owned(),
                reason: reason.clone(),
            },
            None => unreachable!(),
        }
    }
}

fn is_reserved_id(id: &str) -> bool {
    let rest = id.strip_prefix("fn-").or_else(|| id.strip_prefix("fnref-"));
    rest.is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

fn append_raw_alt(alt: &mut String, inline: &RawInline) {
    match inline {
        RawInline::Text(s) | RawInline::Code(s) => alt.push_str(s),
        RawInline::Math { tex, .. } => alt.push_str(tex),
        RawInline::Emphasis(v)
        | RawInline::Strong(v)
        | RawInline::Strikethrough(v)
        | RawInline::Link { content: v, .. } => {
            for child in v {
                append_raw_alt(alt, child);
            }
        }
        RawInline::Image { alt: nested, .. } => alt.push_str(nested),
        RawInline::SoftBreak | RawInline::HardBreak => alt.push(' '),
        RawInline::FootnoteRef { .. } | RawInline::RawHtml(_) => {}
    }
}

fn plain_text_of(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            Inline::Text(s) | Inline::Code(s) => out.push_str(s),
            Inline::Emphasis(v)
            | Inline::Strong(v)
            | Inline::Strikethrough(v)
            | Inline::Link { content: v, .. } => out.push_str(&plain_text_of(v)),
            Inline::Image { alt, .. } => out.push_str(alt),
            Inline::Math { tex, .. } => out.push_str(tex),
            Inline::SoftBreak | Inline::HardBreak => out.push(' '),
            Inline::FootnoteRef { .. } | Inline::RawHtml(_) => {}
        }
    }
    out
}

fn paragraph_or_display_math(raw: Vec<RawInline>) -> Block {
    let inlines = transform_inlines(raw, InlineExpansion::Autolinks);
    let mut display_tex: Option<&str> = None;
    let mut only_display = true;
    for item in &inlines {
        match item {
            Inline::Math { tex, display: true } if display_tex.is_none() => {
                display_tex = Some(tex.as_str());
            }
            Inline::Text(t) if t.trim().is_empty() => {}
            Inline::SoftBreak => {}
            _ => {
                only_display = false;
                break;
            }
        }
    }
    if only_display && let Some(tex) = display_tex {
        return Block::DisplayMath {
            tex: tex.to_owned(),
        };
    }
    Block::Paragraph(inlines)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InlineExpansion {
    Autolinks,
    PlainOnly,
}

fn transform_inlines(raw: Vec<RawInline>, expansion: InlineExpansion) -> Vec<Inline> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if expansion == InlineExpansion::Autolinks && matches!(raw[i], RawInline::Text(_)) {
            let mut joined = String::new();
            while let Some(RawInline::Text(s)) = raw.get(i) {
                joined.push_str(s);
                i += 1;
            }
            emit_autolinked(&joined, &mut out);
            continue;
        }
        let item = raw[i].clone();
        i += 1;
        match item {
            RawInline::Text(s) => out.push(Inline::Text(s)),
            RawInline::Code(s) => out.push(Inline::Code(s)),
            RawInline::Math { tex, display } => out.push(Inline::Math { tex, display }),
            RawInline::Emphasis(v) => {
                out.push(Inline::Emphasis(transform_inlines(v, expansion)));
            }
            RawInline::Strong(v) => {
                out.push(Inline::Strong(transform_inlines(v, expansion)));
            }
            RawInline::Strikethrough(v) => {
                out.push(Inline::Strikethrough(transform_inlines(v, expansion)));
            }
            RawInline::Link {
                dest,
                title,
                content,
            } => {
                out.push(Inline::Link {
                    dest,
                    title,
                    content: transform_inlines(content, InlineExpansion::PlainOnly),
                });
            }
            RawInline::Image {
                dest,
                title,
                alt,
                asset,
            } => out.push(Inline::Image {
                dest,
                title,
                alt,
                asset,
            }),
            RawInline::FootnoteRef { label, number } => {
                out.push(Inline::FootnoteRef { label, number });
            }
            RawInline::RawHtml(s) => out.push(Inline::RawHtml(s)),
            RawInline::SoftBreak => out.push(Inline::SoftBreak),
            RawInline::HardBreak => out.push(Inline::HardBreak),
        }
    }
    out
}

fn emit_autolinked(text: &str, out: &mut Vec<Inline>) {
    let matches = find_autolinks(text);
    if matches.is_empty() {
        push_text(out, text);
        return;
    }
    let mut pos = 0;
    for (start, end, dest) in matches {
        if start > pos {
            push_text(out, &text[pos..start]);
        }
        let label = text[start..end].to_owned();
        out.push(Inline::Link {
            dest,
            title: String::new(),
            content: vec![Inline::Text(label)],
        });
        pos = end;
    }
    if pos < text.len() {
        push_text(out, &text[pos..]);
    }
}

fn push_text(out: &mut Vec<Inline>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(Inline::Text(prev)) = out.last_mut() {
        prev.push_str(text);
    } else {
        out.push(Inline::Text(text.to_owned()));
    }
}

fn find_autolinks(text: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'h' | b'w')
            && let Some((end, dest)) = match_url_autolink(text, i)
        {
            out.push((i, end, dest));
            i = end;
            continue;
        }
        if bytes[i] == b'@'
            && let Some((start, end, dest)) = match_email_autolink(text, i)
            && out.last().is_none_or(|&(_, prev_end, _)| start >= prev_end)
        {
            out.push((start, end, dest));
            i = end;
            continue;
        }
        i += 1;
    }
    out
}

fn is_url_boundary_before(text: &str, i: usize) -> bool {
    if i == 0 {
        return true;
    }
    let prev = text[..i].chars().next_back().unwrap_or(' ');
    prev.is_whitespace() || matches!(prev, '(' | '[' | '{' | '<' | '*' | '_' | '~' | '"' | '\'')
}

fn match_url_autolink(text: &str, i: usize) -> Option<(usize, String)> {
    if !is_url_boundary_before(text, i) {
        return None;
    }
    let rest = &text[i..];
    let (prefix_len, prepend_https) = if rest.starts_with("https://") {
        (8, false)
    } else if rest.starts_with("http://") {
        (7, false)
    } else if rest.starts_with("www.") {
        (4, true)
    } else {
        return None;
    };

    let mut end = i + prefix_len;
    let bytes = text.as_bytes();
    while end < bytes.len() && !bytes[end].is_ascii_whitespace() && bytes[end] != b'<' {
        end += 1;
    }
    end = trim_trailing_url_punct(text, i, end);
    if end <= i + prefix_len {
        return None;
    }
    let candidate = &text[i..end];
    if prepend_https && !candidate[4..].contains('.') {
        return None;
    }
    let dest = if prepend_https {
        format!("https://{candidate}")
    } else {
        candidate.to_owned()
    };
    Some((end, dest))
}

fn trim_trailing_url_punct(text: &str, start: usize, mut end: usize) -> usize {
    let bytes = text.as_bytes();
    let mut paren_balance: Option<(usize, usize)> = None;
    while end > start {
        let last = bytes[end - 1];
        if matches!(
            last,
            b'?' | b'!' | b'.' | b',' | b':' | b'*' | b'_' | b'~' | b'\'' | b'"' | b';'
        ) {
            end -= 1;
            continue;
        }
        if last == b')' {
            let (opens, closes) = paren_balance.get_or_insert_with(|| {
                let mut o = 0usize;
                let mut c = 0usize;
                for &b in &bytes[start..end] {
                    if b == b'(' {
                        o += 1;
                    } else if b == b')' {
                        c += 1;
                    }
                }
                (o, c)
            });
            if *closes > *opens {
                *closes -= 1;
                end -= 1;
                continue;
            }
        }
        break;
    }
    end
}

fn match_email_autolink(text: &str, at: usize) -> Option<(usize, usize, String)> {
    let bytes = text.as_bytes();
    let mut start = at;
    while start > 0 && is_email_local(bytes[start - 1]) {
        start -= 1;
    }
    if start == at || !is_url_boundary_before(text, start) {
        return None;
    }
    let mut end = at + 1;
    while end < bytes.len() && is_email_domain(bytes[end]) {
        end += 1;
    }
    while end > at + 1 && bytes[end - 1] == b'.' {
        end -= 1;
    }
    let domain = &text[at + 1..end];
    if domain.is_empty() || !domain.contains('.') || domain.starts_with('.') {
        return None;
    }
    let addr = &text[start..end];
    Some((start, end, format!("mailto:{addr}")))
}

fn is_email_local(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+')
}

fn is_email_domain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')
}

fn has_scheme_ignore_case(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && b[i + 1].is_ascii_hexdigit()
            && b[i + 2].is_ascii_hexdigit()
            && let Some(byte) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

fn check_regular_image(meta: &fs::Metadata) -> Result<(), String> {
    if meta.is_dir() {
        return Err("path is a directory".to_owned());
    }
    if !meta.is_file() {
        return Err("not a regular file".to_owned());
    }
    if meta.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image exceeds {} MiB limit",
            MAX_IMAGE_BYTES / (1024 * 1024)
        ));
    }
    Ok(())
}

fn read_local_image(path: &Path) -> Result<(&'static str, Vec<u8>), String> {
    let map_open_err = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => "file not found".to_owned(),
        _ => e.to_string(),
    };

    check_regular_image(&fs::metadata(path).map_err(map_open_err)?)?;

    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOCTTY).bits() as i32;
        OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
            .map_err(map_open_err)?
    };
    #[cfg(not(unix))]
    let file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(map_open_err)?;

    let meta = file.metadata().map_err(|e| e.to_string())?;
    check_regular_image(&meta)?;

    #[cfg(unix)]
    if let Ok(cur) = rustix::fs::fcntl_getfl(&file) {
        let _ = rustix::fs::fcntl_setfl(&file, cur.difference(rustix::fs::OFlags::NONBLOCK));
    }

    let cap = usize::try_from(meta.len().min(MAX_IMAGE_BYTES)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    file.take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(format!(
            "image exceeds {} MiB limit",
            MAX_IMAGE_BYTES / (1024 * 1024)
        ));
    }

    detect_and_prepare_image(path, bytes)
}

fn detect_and_prepare_image(
    path: &Path,
    bytes: Vec<u8>,
) -> Result<(&'static str, Vec<u8>), String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| "unsupported image format".to_owned())?;

    if ext == "svgz" {
        let mut decoder = GzDecoder::new(bytes.as_slice());
        let mut inflated = Vec::new();
        decoder
            .by_ref()
            .take(MAX_IMAGE_BYTES + 1)
            .read_to_end(&mut inflated)
            .map_err(|e| format!("invalid gzip SVG: {e}"))?;
        if inflated.len() as u64 > MAX_IMAGE_BYTES {
            return Err(format!(
                "decompressed SVG exceeds {} MiB limit",
                MAX_IMAGE_BYTES / (1024 * 1024)
            ));
        }
        validate_svg(&inflated)?;
        return Ok(("image/svg+xml", inflated));
    }

    if ext == "svg" {
        validate_svg(&bytes)?;
        return Ok(("image/svg+xml", bytes));
    }

    let mime = validate_raster(&bytes, &ext)?;
    Ok((mime, bytes))
}

fn validate_raster(bytes: &[u8], ext: &str) -> Result<&'static str, String> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("invalid image: {e}"))?;
    let format = reader
        .format()
        .ok_or_else(|| "unsupported image format".to_owned())?;

    let (mime, ext_matches) = match format {
        ImageFormat::Png => ("image/png", ext == "png"),
        ImageFormat::Jpeg => ("image/jpeg", matches!(ext, "jpg" | "jpeg")),
        ImageFormat::Gif => ("image/gif", ext == "gif"),
        ImageFormat::WebP => ("image/webp", ext == "webp"),
        ImageFormat::Bmp => ("image/bmp", ext == "bmp"),
        _ => return Err("unsupported image format".to_owned()),
    };
    if !ext_matches {
        return Err("image extension does not match file format".to_owned());
    }

    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| format!("invalid image header: {e}"))?;
    if w == 0 || h == 0 {
        return Err("image has zero dimensions".to_owned());
    }
    if w > MAX_IMAGE_DIMENSION || h > MAX_IMAGE_DIMENSION {
        return Err(format!(
            "image dimensions {w}x{h} exceed maximum {MAX_IMAGE_DIMENSION}"
        ));
    }
    if (w as u64).saturating_mul(h as u64) > MAX_IMAGE_PIXELS {
        return Err(format!("image pixel count {w}x{h} is too large"));
    }

    let mut limits = Limits::no_limits();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);

    let mut decoder = ImageReader::with_format(Cursor::new(bytes), format);
    decoder.limits(limits);
    decoder
        .decode()
        .map_err(|e| format!("invalid image data: {e}"))?;

    Ok(mime)
}

fn validate_svg(bytes: &[u8]) -> Result<(), String> {
    let options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    let tree = usvg::Tree::from_data(bytes, &options).map_err(|e| format!("invalid SVG: {e}"))?;
    let size = tree.size();
    if size.width() <= 0.0 || size.height() <= 0.0 {
        return Err("SVG has zero dimensions".to_owned());
    }
    Ok(())
}

fn parse_frontmatter(raw: &str) -> Frontmatter {
    let Some((body_start, body_end)) = frontmatter_body_bounds(raw) else {
        return Frontmatter::default();
    };
    let body = &raw[body_start..body_end];
    let lines: Vec<&str> = body
        .split_inclusive('\n')
        .map(|l| l.trim_end_matches(['\r', '\n']))
        .collect();

    let mut entries = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || line.starts_with([' ', '\t']) {
            i += 1;
            continue;
        }
        let Some((key, rest)) = split_yaml_key_value(line) else {
            i += 1;
            continue;
        };
        let inline = strip_yaml_comment(rest).trim();
        let (value, next_i) = if is_yaml_block_scalar(inline) {
            collect_yaml_indented_scalar(&lines, i + 1)
        } else if inline.is_empty() {
            collect_yaml_nested(&lines, i + 1)
        } else {
            (format_yaml_inline_value(inline), i + 1)
        };
        entries.push((key, value));
        i = next_i;
    }

    if !entries.is_empty() {
        return Frontmatter {
            entries,
            raw: Vec::new(),
        };
    }

    let raw_lines = lines
        .into_iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.trim_end().to_owned())
        .collect();
    Frontmatter {
        entries: Vec::new(),
        raw: raw_lines,
    }
}

fn frontmatter_body_bounds(raw: &str) -> Option<(usize, usize)> {
    let first_nl = raw.find('\n')?;
    let body_start = first_nl + 1;
    if body_start >= raw.len() {
        return None;
    }
    let without_trailing_nl = raw.strip_suffix('\n').unwrap_or(raw);
    let last_line_start = without_trailing_nl.rfind('\n').map_or(0, |i| i + 1);
    if last_line_start < body_start {
        return None;
    }
    Some((body_start, last_line_start))
}

fn split_yaml_key_value(line: &str) -> Option<(String, &str)> {
    if line.starts_with('-') || line.starts_with('#') {
        return None;
    }
    let bytes = line.as_bytes();
    let (key, colon_idx) = if matches!(bytes.first(), Some(b'"' | b'\'')) {
        let quote = bytes[0];
        let mut idx = 1;
        let mut escaped = false;
        while idx < bytes.len() {
            if escaped {
                escaped = false;
            } else if quote == b'"' && bytes[idx] == b'\\' {
                escaped = true;
            } else if bytes[idx] == quote {
                break;
            }
            idx += 1;
        }
        if idx >= bytes.len() {
            return None;
        }
        let rest_ws = line[idx + 1..].trim_start_matches([' ', '\t']);
        if !rest_ws.starts_with(':') {
            return None;
        }
        let colon = line.len() - rest_ws.len();
        (line[1..idx].to_owned(), colon)
    } else {
        let mut colon = None;
        for (idx, b) in bytes.iter().enumerate() {
            if *b == b':' && matches!(bytes.get(idx + 1), None | Some(b' ' | b'\t')) {
                colon = Some(idx);
                break;
            }
        }
        let colon = colon?;
        let key = line[..colon].trim_end();
        if key.is_empty() {
            return None;
        }
        (key.to_owned(), colon)
    };
    let rest = &line[colon_idx + 1..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((key, rest))
}

fn is_yaml_block_scalar(inline: &str) -> bool {
    let Some(first) = inline.as_bytes().first().copied() else {
        return false;
    };
    if first != b'|' && first != b'>' {
        return false;
    }
    inline[1..]
        .bytes()
        .all(|b| matches!(b, b'-' | b'+' | b'0'..=b'9'))
}

fn collect_yaml_indented_scalar(lines: &[&str], start: usize) -> (String, usize) {
    let mut parts = Vec::new();
    let mut i = start;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if !line.starts_with([' ', '\t']) {
            break;
        }
        parts.push(line.trim());
        i += 1;
    }
    (parts.join(" "), i)
}

fn collect_yaml_nested(lines: &[&str], start: usize) -> (String, usize) {
    let mut items = Vec::new();
    let mut i = start;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        let indented = line.starts_with([' ', '\t']);
        let is_seq_item = trimmed == "-" || trimmed.starts_with("- ");
        if !indented && !is_seq_item {
            break;
        }
        if trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            let cleaned = unquote_yaml(strip_yaml_comment(item).trim());
            if !cleaned.is_empty() {
                items.push(cleaned);
            }
        } else if trimmed != "-" {
            let cleaned = strip_yaml_comment(trimmed).trim();
            if !cleaned.is_empty() {
                items.push(cleaned.to_owned());
            }
        }
        i += 1;
    }
    (items.join(", "), i)
}

fn format_yaml_inline_value(inline: &str) -> String {
    if let Some(inner) = inline.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let items: Vec<String> = split_yaml_flow_items(inner)
            .into_iter()
            .map(|s| unquote_yaml(s.trim()))
            .filter(|s| !s.is_empty())
            .collect();
        return items.join(", ");
    }
    unquote_yaml(inline)
}

fn split_yaml_flow_items(inner: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for (i, b) in inner.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if q == b'"' && b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b',' => {
                    out.push(&inner[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
    }
    out.push(&inner[start..]);
    out
}

fn strip_yaml_comment(s: &str) -> &str {
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if q == b'"' && b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => return &s[..i],
                _ => {}
            }
        }
    }
    s
}

fn unquote_yaml(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    s.to_owned()
}
