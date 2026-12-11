use std::path::Path;

/// A parsed, self-contained document ready for HTML or PDF rendering.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportDoc {
    pub title: Option<String>,
    pub frontmatter: Option<Frontmatter>,
    pub blocks: Vec<Block>,
    pub footnotes: Vec<FootnoteDef>,
}

/// Leading YAML frontmatter extracted from byte 0 of the document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Frontmatter {
    pub entries: Vec<(String, String)>,
    pub raw: Vec<String>,
}

/// A block-level document node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Heading {
        level: u8,
        id: String,
        content: Vec<Inline>,
    },
    Paragraph(Vec<Inline>),
    BlockQuote(Vec<Block>),
    List {
        ordered: bool,
        start: u64,
        tight: bool,
        items: Vec<ListItem>,
    },
    CodeBlock {
        lang: Option<String>,
        code: String,
    },
    HtmlBlock(String),
    ThematicBreak,
    Table {
        alignments: Vec<Alignment>,
        head: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    DisplayMath {
        tex: String,
    },
}

/// One item in an ordered or unordered list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListItem {
    pub task: Option<bool>,
    pub blocks: Vec<Block>,
}

/// Column alignment in a GFM table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alignment {
    None,
    Left,
    Center,
    Right,
}

/// An inline-level document node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inline {
    Text(String),
    Code(String),
    Emphasis(Vec<Inline>),
    Strong(Vec<Inline>),
    Strikethrough(Vec<Inline>),
    Link {
        dest: String,
        title: String,
        content: Vec<Inline>,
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
    Math {
        tex: String,
        display: bool,
    },
    RawHtml(String),
    SoftBreak,
    HardBreak,
}

/// Resolved asset payload for an image reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageAsset {
    /// Local image loaded from disk and ready to embed.
    Inline { mime: &'static str, bytes: Vec<u8> },
    /// Remote HTTP(S) image; never fetched by inkmark.
    Remote { url: String },
    /// Local or unsupported image that could not be loaded.
    Missing { dest: String, reason: String },
}

/// A numbered footnote definition referenced by the document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FootnoteDef {
    pub label: String,
    pub number: usize,
    pub blocks: Vec<Block>,
}

/// Options controlling how Markdown is converted into an [`ExportDoc`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ExportOptions<'a> {
    /// Base directory for resolving relative local image paths.
    pub base_dir: Option<&'a Path>,
    /// Title used when neither frontmatter `title` nor an H1 heading is present.
    pub fallback_title: Option<&'a str>,
    /// When `true`, allows inlining local images located outside `base_dir`.
    /// Defaults to `false`, confining local images to `base_dir`.
    pub allow_external_images: bool,
}

/// Options controlling HTML rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlOptions {
    /// Whether to include a leading frontmatter card in the rendered HTML.
    pub include_frontmatter: bool,
    /// Value for `<html lang="...">` in standalone documents.
    pub lang: String,
}

impl Default for HtmlOptions {
    fn default() -> Self {
        Self {
            include_frontmatter: true,
            lang: "en".to_owned(),
        }
    }
}
