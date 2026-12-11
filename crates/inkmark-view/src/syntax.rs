//! Lightweight, zero-dependency syntax highlighting mapped onto [`Theme`].
//!
//! Used in two places:
//! - Fenced code blocks in `LiveView` (keyed off the fence's info string).
//! - Editable plain-text tabs and read-only previewed text/source files in
//!   `CodeView` (keyed off the document's file name / extension).
//!
//! Tokenization is strictly line-oriented with a small copyable [`LineState`]
//! carried across lines for multi-line comments and strings, so highlighting
//! stays O(visible) and safe on large files.

use std::ops::Range;
use std::path::Path;

use egui::Color32;

use crate::theme::Theme;

/// Cap per-line tokenization so minified multi-megabyte lines stay fast.
pub const MAX_HIGHLIGHT_LINE_BYTES: usize = 16 * 1024;

/// Semantic token category mapped onto [`Theme`] colors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Keyword,
    String,
    Comment,
    Number,
    Type,
    Function,
    Property,
    Punctuation,
    Heading,
    Added,
    Removed,
}

impl TokenKind {
    pub fn color(self, theme: &Theme) -> Color32 {
        match self {
            Self::Keyword => theme.syn_keyword,
            Self::String => theme.syn_string,
            Self::Comment => theme.syn_comment,
            Self::Number => theme.syn_number,
            Self::Type => theme.syn_type,
            Self::Function => theme.syn_function,
            Self::Property => theme.syn_property,
            Self::Punctuation => theme.syn_punctuation,
            Self::Heading => theme.heading,
            Self::Added => theme.task_done,
            Self::Removed => theme.error,
        }
    }
}

/// Supported syntax highlighting languages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    JsTs,
    Python,
    Shell,
    Go,
    CFamily,
    Ruby,
    Lua,
    Json,
    Yaml,
    Toml,
    Mdx,
    XmlHtml,
    Css,
    Sql,
    Ini,
    Diff,
    Makefile,
    Dockerfile,
}

impl Language {
    /// Parses a Markdown fenced code block info string (e.g. `"rust"`,
    /// `"tsx title=App.tsx"`, `"jsonc"`).
    pub fn from_info(info: &str) -> Option<Self> {
        let token = info
            .trim()
            .split(|c: char| c.is_whitespace() || matches!(c, ',' | '{' | '('))
            .next()?
            .trim_start_matches('.');
        if token.is_empty() {
            return None;
        }
        Self::from_tag(token)
    }

    /// Detects a language from a file path's name or extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "makefile" | "gnumakefile" | "justfile" => return Some(Self::Makefile),
            "dockerfile" | "containerfile" => return Some(Self::Dockerfile),
            "cargo.lock" => return Some(Self::Toml),
            "gemfile" | "rakefile" | "vagrantfile" => return Some(Self::Ruby),
            ".gitignore" | ".dockerignore" | ".editorconfig" | ".npmrc" | ".gitconfig" => {
                return Some(Self::Ini);
            }
            ".bashrc" | ".bash_profile" | ".zshrc" | ".zprofile" | ".profile" | ".env" => {
                return Some(Self::Shell);
            }
            _ => {}
        }
        if lower.starts_with(".env.") {
            return Some(Self::Shell);
        }
        if lower.starts_with("dockerfile.") || lower.starts_with("containerfile.") {
            return Some(Self::Dockerfile);
        }
        let ext = path.extension()?.to_str()?;
        Self::from_tag(ext)
    }

    fn from_tag(tag: &str) -> Option<Self> {
        match tag.to_ascii_lowercase().as_str() {
            "rs" | "rust" => Some(Self::Rust),
            "js" | "mjs" | "cjs" | "jsx" | "javascript" | "ts" | "mts" | "cts" | "tsx"
            | "typescript" => Some(Self::JsTs),
            "py" | "pyi" | "pyw" | "python" => Some(Self::Python),
            "sh" | "bash" | "zsh" | "fish" | "shell" | "console" | "env" => Some(Self::Shell),
            "go" | "golang" => Some(Self::Go),
            "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "c++" | "objc" | "zig"
            | "java" | "kt" | "kts" | "kotlin" | "cs" | "csharp" | "swift" | "dart" | "scala"
            | "php" | "glsl" | "wgsl" | "hlsl" => Some(Self::CFamily),
            "rb" | "ruby" => Some(Self::Ruby),
            "lua" => Some(Self::Lua),
            "json" | "jsonc" | "jsonl" | "ndjson" | "geojson" => Some(Self::Json),
            "yaml" | "yml" => Some(Self::Yaml),
            "toml" => Some(Self::Toml),
            "mdx" | "md" | "markdown" | "mdown" | "mkd" | "mdc" => Some(Self::Mdx),
            "xml" | "html" | "htm" | "svg" | "xhtml" | "plist" | "xsl" | "xsd" | "vue"
            | "svelte" => Some(Self::XmlHtml),
            "css" | "scss" | "sass" | "less" => Some(Self::Css),
            "sql" | "psql" | "sqlite" => Some(Self::Sql),
            "ini" | "conf" | "cfg" | "properties" | "desktop" | "service" | "timer" | "socket"
            | "target" | "mount" => Some(Self::Ini),
            "diff" | "patch" => Some(Self::Diff),
            "mk" | "make" | "makefile" => Some(Self::Makefile),
            "dockerfile" | "docker" | "containerfile" => Some(Self::Dockerfile),
            _ => None,
        }
    }
}

/// Multi-line lexer state carried from the end of one line to the start of the
/// next.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineState {
    #[default]
    Normal,
    /// Inside `/* ... */` (depth > 0; Rust supports nesting).
    BlockComment(u8),
    /// Inside `<!-- ... -->`.
    HtmlComment,
    /// Inside `"""` (`b'"'`), `'''` (`b'\''`), or backtick template (`` b'`' ``).
    MultiLineString(u8),
}

/// Highlights a single line (without trailing `\n`) given the incoming
/// [`LineState`], returning sorted non-overlapping byte ranges and the
/// outgoing [`LineState`].
pub fn highlight_line(
    lang: Language,
    line: &str,
    state: LineState,
) -> (Vec<(Range<usize>, TokenKind)>, LineState) {
    let mut out = Vec::new();
    let next = highlight_line_into(lang, line, state, &mut out);
    (out, next)
}

/// Appends highlighted `(range, TokenKind)` runs for `line` into `out` and
/// returns the outgoing [`LineState`].
pub fn highlight_line_into(
    lang: Language,
    line: &str,
    state: LineState,
    out: &mut Vec<(Range<usize>, TokenKind)>,
) -> LineState {
    let limit = line.floor_char_boundary(line.len().min(MAX_HIGHLIGHT_LINE_BYTES));
    let slice = &line[..limit];
    if slice.is_empty() {
        return state;
    }
    let next = match lang {
        Language::Json => highlight_json(slice, state, out),
        Language::Yaml => highlight_yaml(slice, out),
        Language::Toml => highlight_toml(slice, state, out),
        Language::XmlHtml => highlight_xml_html(slice, state, out),
        Language::Css => highlight_css(slice, state, out),
        Language::Ini => highlight_ini(slice, out),
        Language::Diff => highlight_diff(slice, out),
        Language::Mdx => highlight_mdx(slice, state, out),
        Language::Makefile => highlight_makefile(slice, out),
        Language::Dockerfile => highlight_dockerfile(slice, out),
        Language::Sql => highlight_sql(slice, state, out),
        Language::Rust
        | Language::JsTs
        | Language::Python
        | Language::Shell
        | Language::Go
        | Language::CFamily
        | Language::Ruby
        | Language::Lua => highlight_code(lang, slice, state, out),
    };
    if limit < line.len() {
        // Line was truncated at MAX_HIGHLIGHT_LINE_BYTES; do not carry an
        // unclosed multi-line state whose closer may sit in the unscanned tail.
        LineState::Normal
    } else {
        next
    }
}

// ---------------------------------------------------------------------------
// Generic code family (Rust, JS/TS, Python, Shell, Go, C-family, Ruby, Lua)
// ---------------------------------------------------------------------------

struct CodeSpec {
    slash_comments: bool,
    hash_comments: bool,
    dash_comments: bool,
    block_comments: bool,
    nested_block_comments: bool,
    single_quoted_strings: bool,
    backtick_strings: bool,
    triple_quotes: bool,
    rust_lifetimes: bool,
    shell_vars: bool,
    keywords: &'static [&'static str],
    types: &'static [&'static str],
}

fn code_spec(lang: Language) -> CodeSpec {
    match lang {
        Language::Rust => CodeSpec {
            slash_comments: true,
            hash_comments: false,
            dash_comments: false,
            block_comments: true,
            nested_block_comments: true,
            single_quoted_strings: false,
            backtick_strings: false,
            triple_quotes: false,
            rust_lifetimes: true,
            shell_vars: false,
            keywords: &[
                "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else",
                "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match",
                "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct",
                "super", "trait", "true", "type", "unsafe", "use", "where", "while",
            ],
            types: &[
                "bool", "char", "f32", "f64", "i8", "i16", "i32", "i64", "i128", "isize", "str",
                "u8", "u16", "u32", "u64", "u128", "usize", "Option", "Result", "Some", "None",
                "Ok", "Err", "String", "Vec", "Box", "Arc", "Rc", "HashMap", "HashSet", "Path",
                "PathBuf",
            ],
        },
        Language::JsTs => CodeSpec {
            slash_comments: true,
            hash_comments: false,
            dash_comments: false,
            block_comments: true,
            nested_block_comments: false,
            single_quoted_strings: true,
            backtick_strings: true,
            triple_quotes: false,
            rust_lifetimes: false,
            shell_vars: false,
            keywords: &[
                "as",
                "async",
                "await",
                "break",
                "case",
                "catch",
                "class",
                "const",
                "continue",
                "debugger",
                "declare",
                "default",
                "delete",
                "do",
                "else",
                "enum",
                "export",
                "extends",
                "false",
                "finally",
                "for",
                "from",
                "function",
                "if",
                "implements",
                "import",
                "in",
                "instanceof",
                "interface",
                "keyof",
                "let",
                "namespace",
                "new",
                "null",
                "of",
                "private",
                "protected",
                "public",
                "readonly",
                "return",
                "satisfies",
                "static",
                "super",
                "switch",
                "this",
                "throw",
                "true",
                "try",
                "type",
                "typeof",
                "undefined",
                "var",
                "void",
                "while",
                "yield",
            ],
            types: &[
                "any", "bigint", "boolean", "never", "number", "object", "string", "symbol",
                "unknown", "Array", "Map", "Promise", "Record", "Set", "Partial", "Required",
                "Pick", "Omit", "Readonly", "Error", "RegExp", "Date",
            ],
        },
        Language::Python => CodeSpec {
            slash_comments: false,
            hash_comments: true,
            dash_comments: false,
            block_comments: false,
            nested_block_comments: false,
            single_quoted_strings: true,
            backtick_strings: false,
            triple_quotes: true,
            rust_lifetimes: false,
            shell_vars: false,
            keywords: &[
                "and", "as", "assert", "async", "await", "break", "case", "class", "continue",
                "def", "del", "elif", "else", "except", "False", "finally", "for", "from",
                "global", "if", "import", "in", "is", "lambda", "match", "None", "nonlocal", "not",
                "or", "pass", "raise", "return", "True", "try", "while", "with", "yield",
            ],
            types: &[
                "bool",
                "bytes",
                "dict",
                "float",
                "frozenset",
                "int",
                "list",
                "object",
                "set",
                "str",
                "tuple",
                "type",
                "Any",
                "Callable",
                "Dict",
                "List",
                "Optional",
                "Sequence",
                "Set",
                "Tuple",
                "Union",
                "Self",
            ],
        },
        Language::Shell => CodeSpec {
            slash_comments: false,
            hash_comments: true,
            dash_comments: false,
            block_comments: false,
            nested_block_comments: false,
            single_quoted_strings: true,
            backtick_strings: true,
            triple_quotes: false,
            rust_lifetimes: false,
            shell_vars: true,
            keywords: &[
                "break", "case", "continue", "do", "done", "elif", "else", "esac", "eval", "exec",
                "exit", "export", "fi", "for", "function", "if", "in", "local", "readonly",
                "return", "select", "set", "shift", "source", "then", "trap", "unset", "until",
                "while", "true", "false",
            ],
            types: &[],
        },
        Language::Go => CodeSpec {
            slash_comments: true,
            hash_comments: false,
            dash_comments: false,
            block_comments: true,
            nested_block_comments: false,
            single_quoted_strings: true,
            backtick_strings: true,
            triple_quotes: false,
            rust_lifetimes: false,
            shell_vars: false,
            keywords: &[
                "break",
                "case",
                "chan",
                "const",
                "continue",
                "default",
                "defer",
                "else",
                "fallthrough",
                "false",
                "for",
                "func",
                "go",
                "goto",
                "if",
                "import",
                "interface",
                "iota",
                "map",
                "nil",
                "package",
                "range",
                "return",
                "select",
                "struct",
                "switch",
                "true",
                "type",
                "var",
            ],
            types: &[
                "any",
                "bool",
                "byte",
                "comparable",
                "complex64",
                "complex128",
                "error",
                "float32",
                "float64",
                "int",
                "int8",
                "int16",
                "int32",
                "int64",
                "rune",
                "string",
                "uint",
                "uint8",
                "uint16",
                "uint32",
                "uint64",
                "uintptr",
            ],
        },
        Language::Ruby => CodeSpec {
            slash_comments: false,
            hash_comments: true,
            dash_comments: false,
            block_comments: false,
            nested_block_comments: false,
            single_quoted_strings: true,
            backtick_strings: true,
            triple_quotes: false,
            rust_lifetimes: false,
            shell_vars: false,
            keywords: &[
                "alias", "and", "begin", "break", "case", "class", "def", "defined?", "do", "else",
                "elsif", "end", "ensure", "false", "for", "if", "in", "module", "next", "nil",
                "not", "or", "redo", "rescue", "retry", "return", "self", "super", "then", "true",
                "undef", "unless", "until", "when", "while", "yield", "require", "include",
            ],
            types: &[],
        },
        Language::Lua => CodeSpec {
            slash_comments: false,
            hash_comments: false,
            dash_comments: true,
            block_comments: false,
            nested_block_comments: false,
            single_quoted_strings: true,
            backtick_strings: false,
            triple_quotes: false,
            rust_lifetimes: false,
            shell_vars: false,
            keywords: &[
                "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto",
                "if", "in", "local", "nil", "not", "or", "repeat", "return", "then", "true",
                "until", "while",
            ],
            types: &[],
        },
        // C / C++ / Java / Kotlin / C# / Swift / Zig / PHP / WGSL
        _ => CodeSpec {
            slash_comments: true,
            hash_comments: false,
            dash_comments: false,
            block_comments: true,
            nested_block_comments: false,
            single_quoted_strings: true,
            backtick_strings: false,
            triple_quotes: false,
            rust_lifetimes: false,
            shell_vars: false,
            keywords: &[
                "abstract",
                "as",
                "async",
                "auto",
                "await",
                "break",
                "case",
                "catch",
                "class",
                "comptime",
                "const",
                "constexpr",
                "continue",
                "default",
                "defer",
                "delete",
                "do",
                "else",
                "enum",
                "errdefer",
                "export",
                "extends",
                "extern",
                "false",
                "final",
                "finally",
                "fn",
                "for",
                "func",
                "fun",
                "goto",
                "guard",
                "if",
                "implements",
                "import",
                "in",
                "inline",
                "interface",
                "let",
                "namespace",
                "new",
                "nil",
                "noexcept",
                "null",
                "nullptr",
                "operator",
                "override",
                "package",
                "private",
                "protected",
                "pub",
                "public",
                "return",
                "sealed",
                "self",
                "sizeof",
                "static",
                "struct",
                "super",
                "switch",
                "template",
                "this",
                "throw",
                "throws",
                "true",
                "try",
                "typedef",
                "typename",
                "union",
                "unsigned",
                "using",
                "val",
                "var",
                "virtual",
                "void",
                "volatile",
                "when",
                "while",
            ],
            types: &[
                "bool", "boolean", "byte", "char", "double", "f16", "f32", "f64", "float", "i8",
                "i16", "i32", "i64", "int", "int8_t", "int16_t", "int32_t", "int64_t", "isize",
                "long", "short", "size_t", "ssize_t", "string", "String", "u8", "u16", "u32",
                "u64", "uint8_t", "uint16_t", "uint32_t", "uint64_t", "usize", "vec2", "vec3",
                "vec4",
            ],
        },
    }
}

fn highlight_code(
    lang: Language,
    line: &str,
    mut state: LineState,
    out: &mut Vec<(Range<usize>, TokenKind)>,
) -> LineState {
    let spec = code_spec(lang);
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    // Resume incoming multi-line state.
    match state {
        LineState::BlockComment(depth) => {
            let (end, next) = scan_block_comment(bytes, 0, depth, spec.nested_block_comments);
            if end > 0 {
                out.push((0..end, TokenKind::Comment));
            }
            i = end;
            state = next;
        }
        LineState::MultiLineString(quote) => {
            let (end, next) = scan_multiline_string(bytes, 0, quote, spec.triple_quotes);
            if end > 0 {
                out.push((0..end, TokenKind::String));
            }
            i = end;
            state = next;
        }
        LineState::Normal | LineState::HtmlComment => {
            state = LineState::Normal;
        }
    }

    // Leading `#include` / `#define` / `#[attr]` / `@decorator`
    if i == 0 && state == LineState::Normal {
        let ws = skip_ws(bytes, 0);
        if lang == Language::CFamily && ws < len && bytes[ws] == b'#' {
            let end = scan_ident_end(bytes, ws + 1);
            if end > ws + 1 {
                out.push((ws..end, TokenKind::Keyword));
                i = end;
            }
        }
    }

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Comments
        if spec.slash_comments && i + 1 < len && b == b'/' && bytes[i + 1] == b'/' {
            out.push((i..len, TokenKind::Comment));
            break;
        }
        if spec.block_comments && i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            let (end, next) = scan_block_comment(bytes, i + 2, 1, spec.nested_block_comments);
            out.push((i..end, TokenKind::Comment));
            i = end;
            state = next;
            if state != LineState::Normal {
                break;
            }
            continue;
        }
        if spec.hash_comments && b == b'#' {
            out.push((i..len, TokenKind::Comment));
            break;
        }
        if spec.dash_comments && i + 1 < len && b == b'-' && bytes[i + 1] == b'-' {
            out.push((i..len, TokenKind::Comment));
            break;
        }

        // Triple-quoted strings (Python)
        if spec.triple_quotes
            && (b == b'"' || b == b'\'')
            && i + 2 < len
            && bytes[i + 1] == b
            && bytes[i + 2] == b
        {
            let (end, next) = scan_multiline_string(bytes, i + 3, b, true);
            out.push((i..end, TokenKind::String));
            i = end;
            state = next;
            if state != LineState::Normal {
                break;
            }
            continue;
        }

        // Backtick template/raw strings (JS/TS, Go, Shell, Ruby)
        if spec.backtick_strings && b == b'`' {
            let (end, next) = scan_multiline_string(bytes, i + 1, b'`', false);
            out.push((i..end, TokenKind::String));
            i = end;
            state = next;
            if state != LineState::Normal {
                break;
            }
            continue;
        }

        // Regular double/single-quoted strings
        if b == b'"' || (spec.single_quoted_strings && b == b'\'') {
            let end = scan_quoted_string(bytes, i, b);
            out.push((i..end, TokenKind::String));
            i = end;
            continue;
        }

        // Rust char literal or lifetime
        if spec.rust_lifetimes && b == b'\'' {
            if let Some(end) = scan_rust_char(bytes, i) {
                out.push((i..end, TokenKind::String));
                i = end;
                continue;
            }
            let end = scan_ident_end(bytes, i + 1);
            if end > i + 1 {
                out.push((i..end, TokenKind::Type));
                i = end;
                continue;
            }
        }

        // Rust attributes `#[...]` / `#![...]`
        if lang == Language::Rust && b == b'#' {
            let next = if i + 1 < len && bytes[i + 1] == b'!' {
                i + 2
            } else {
                i + 1
            };
            if next < len && bytes[next] == b'[' {
                out.push((i..next + 1, TokenKind::Punctuation));
                i = next + 1;
                continue;
            }
        }

        // Shell variables `$FOO`, `${FOO}`, `$1`, `$?`
        if spec.shell_vars && b == b'$' && i + 1 < len {
            if bytes[i + 1] == b'{' {
                let end = bytes[i + 2..]
                    .iter()
                    .position(|&c| c == b'}')
                    .map_or(len, |p| i + 2 + p + 1);
                out.push((i..end, TokenKind::Property));
                i = end;
                continue;
            }
            let end = scan_ident_end(bytes, i + 1);
            if end > i + 1 {
                out.push((i..end, TokenKind::Property));
                i = end;
                continue;
            }
            if matches!(
                bytes[i + 1],
                b'?' | b'$' | b'!' | b'@' | b'*' | b'#' | b'0'..=b'9'
            ) {
                out.push((i..i + 2, TokenKind::Property));
                i += 2;
                continue;
            }
        }

        // Decorators `@name` (Python, JS/TS, Java)
        if b == b'@'
            && matches!(lang, Language::Python | Language::JsTs | Language::CFamily)
            && i + 1 < len
            && is_ident_start(bytes[i + 1])
        {
            let end = scan_ident_end(bytes, i + 1);
            out.push((i..end, TokenKind::Property));
            i = end;
            continue;
        }

        // Numbers
        if b.is_ascii_digit() {
            let end = scan_number_end(bytes, i);
            out.push((i..end, TokenKind::Number));
            i = end;
            continue;
        }

        // Identifiers, keywords, types, macros, function calls
        if is_ident_start(b) {
            let end = scan_ident_end(bytes, i);
            let word = &line[i..end];
            // Rust macro invocation `foo!`
            if lang == Language::Rust && end < len && bytes[end] == b'!' {
                out.push((i..end + 1, TokenKind::Function));
                i = end + 1;
                continue;
            }
            let kind = if spec.keywords.contains(&word) {
                Some(TokenKind::Keyword)
            } else if spec.types.contains(&word) {
                Some(TokenKind::Type)
            } else if bytes.get(skip_ws(bytes, end)) == Some(&b'(') {
                Some(TokenKind::Function)
            } else if word.as_bytes()[0].is_ascii_uppercase()
                && word.bytes().any(|c| c.is_ascii_lowercase())
            {
                Some(TokenKind::Type)
            } else {
                None
            };
            if let Some(k) = kind {
                out.push((i..end, k));
            }
            i = end;
            continue;
        }

        // Punctuation / operators
        if is_punct(b) {
            let start = i;
            i += 1;
            while i < len && is_punct(bytes[i]) {
                // Stop before a comment or string starter.
                if (spec.slash_comments || spec.block_comments)
                    && bytes[i] == b'/'
                    && i + 1 < len
                    && matches!(bytes[i + 1], b'/' | b'*')
                {
                    break;
                }
                if spec.hash_comments && bytes[i] == b'#' {
                    break;
                }
                if spec.dash_comments && bytes[i] == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
                    break;
                }
                if spec.shell_vars && bytes[i] == b'$' {
                    break;
                }
                i += 1;
            }
            out.push((start..i, TokenKind::Punctuation));
            continue;
        }

        // Any other UTF-8 character
        i += utf8_char_len(line, i);
    }

    state
}

// ---------------------------------------------------------------------------
// JSON / JSONC
// ---------------------------------------------------------------------------

fn highlight_json(
    line: &str,
    mut state: LineState,
    out: &mut Vec<(Range<usize>, TokenKind)>,
) -> LineState {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    if let LineState::BlockComment(depth) = state {
        let (end, next) = scan_block_comment(bytes, 0, depth, false);
        if end > 0 {
            out.push((0..end, TokenKind::Comment));
        }
        i = end;
        state = next;
    } else {
        state = LineState::Normal;
    }

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'/' {
            out.push((i..len, TokenKind::Comment));
            break;
        }
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            let (end, next) = scan_block_comment(bytes, i + 2, 1, false);
            out.push((i..end, TokenKind::Comment));
            i = end;
            state = next;
            if state != LineState::Normal {
                break;
            }
            continue;
        }
        if b == b'"' {
            let end = scan_quoted_string(bytes, i, b'"');
            let after = skip_ws(bytes, end);
            let kind = if after < len && bytes[after] == b':' {
                TokenKind::Property
            } else {
                TokenKind::String
            };
            out.push((i..end, kind));
            i = end;
            continue;
        }
        if b.is_ascii_digit() || (b == b'-' && i + 1 < len && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            if b == b'-' {
                i += 1;
            }
            let end = scan_number_end(bytes, i);
            out.push((start..end, TokenKind::Number));
            i = end;
            continue;
        }
        if is_ident_start(b) {
            let end = scan_ident_end(bytes, i);
            if matches!(&line[i..end], "true" | "false" | "null") {
                out.push((i..end, TokenKind::Keyword));
            }
            i = end;
            continue;
        }
        if matches!(b, b'{' | b'}' | b'[' | b']' | b':' | b',') {
            out.push((i..i + 1, TokenKind::Punctuation));
            i += 1;
            continue;
        }
        i += utf8_char_len(line, i);
    }

    state
}

// ---------------------------------------------------------------------------
// YAML
// ---------------------------------------------------------------------------

fn highlight_yaml(line: &str, out: &mut Vec<(Range<usize>, TokenKind)>) -> LineState {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = skip_ws(bytes, 0);
    if i >= len {
        return LineState::Normal;
    }
    if bytes[i] == b'#' {
        out.push((i..len, TokenKind::Comment));
        return LineState::Normal;
    }
    let trimmed = line[i..].trim_end();
    if trimmed == "---" || trimmed == "..." {
        out.push((i..i + 3, TokenKind::Punctuation));
        return LineState::Normal;
    }
    // Optional list item prefix `- `
    if bytes[i] == b'-' && (i + 1 == len || bytes[i + 1].is_ascii_whitespace()) {
        out.push((i..i + 1, TokenKind::Punctuation));
        i = skip_ws(bytes, i + 1);
        if i >= len {
            return LineState::Normal;
        }
    }
    // Key before `:` (either bare or quoted)
    if let Some((key_end, colon)) = find_yaml_key_colon(bytes, i) {
        out.push((i..key_end, TokenKind::Property));
        out.push((colon..colon + 1, TokenKind::Punctuation));
        i = colon + 1;
    }
    highlight_yaml_value(line, i, out);
    LineState::Normal
}

fn find_yaml_key_colon(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    if start >= len {
        return None;
    }
    if bytes[start] == b'"' || bytes[start] == b'\'' {
        let end = scan_quoted_string(bytes, start, bytes[start]);
        let after = skip_ws(bytes, end);
        if after < len
            && bytes[after] == b':'
            && (after + 1 == len || bytes[after + 1].is_ascii_whitespace())
        {
            return Some((end, after));
        }
        return None;
    }
    let mut j = start;
    while j < len {
        let b = bytes[j];
        if b == b':' && (j + 1 == len || bytes[j + 1].is_ascii_whitespace()) {
            let key_end = trim_end_ws(bytes, start, j);
            if key_end > start {
                return Some((key_end, j));
            }
            return None;
        }
        if matches!(b, b'#' | b'{' | b'}' | b'[' | b']') {
            return None;
        }
        j += 1;
    }
    None
}

fn highlight_yaml_value(line: &str, mut i: usize, out: &mut Vec<(Range<usize>, TokenKind)>) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            out.push((i..len, TokenKind::Comment));
            break;
        }
        if b == b'"' || b == b'\'' {
            let end = scan_quoted_string(bytes, i, b);
            out.push((i..end, TokenKind::String));
            i = end;
            continue;
        }
        if matches!(b, b'&' | b'*' | b'!') && i + 1 < len && !bytes[i + 1].is_ascii_whitespace() {
            let mut end = i + 1;
            while end < len
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b',' | b']' | b'}')
            {
                end += 1;
            }
            out.push((i..end, TokenKind::Type));
            i = end;
            continue;
        }
        if matches!(b, b'[' | b']' | b'{' | b'}' | b',' | b':' | b'|' | b'>') {
            out.push((i..i + 1, TokenKind::Punctuation));
            i += 1;
            continue;
        }
        // Unquoted scalar token up to whitespace / flow punct / comment
        let start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b',' | b']' | b'}' | b'[' | b'{')
        {
            i += 1;
        }
        let token = &line[start..i];
        if matches!(
            token,
            "true" | "false" | "True" | "False" | "TRUE" | "FALSE" | "null" | "Null" | "NULL" | "~"
        ) {
            out.push((start..i, TokenKind::Keyword));
        } else if looks_like_number(token) {
            out.push((start..i, TokenKind::Number));
        } else {
            out.push((start..i, TokenKind::String));
        }
    }
}

// ---------------------------------------------------------------------------
// TOML
// ---------------------------------------------------------------------------

fn highlight_toml(
    line: &str,
    mut state: LineState,
    out: &mut Vec<(Range<usize>, TokenKind)>,
) -> LineState {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    if let LineState::MultiLineString(quote) = state {
        let (end, next) = scan_multiline_string(bytes, 0, quote, true);
        if end > 0 {
            out.push((0..end, TokenKind::String));
        }
        i = end;
        state = next;
        if state != LineState::Normal {
            return state;
        }
    } else {
        state = LineState::Normal;
    }

    if i == 0 {
        let ws = skip_ws(bytes, 0);
        if ws >= len {
            return LineState::Normal;
        }
        if bytes[ws] == b'#' {
            out.push((ws..len, TokenKind::Comment));
            return LineState::Normal;
        }
        // `[table]` or `[[array.of.tables]]`
        if bytes[ws] == b'[' {
            let comment = find_unquoted_hash(bytes, ws);
            let head_end = trim_end_ws(bytes, ws, comment.unwrap_or(len));
            out.push((ws..head_end, TokenKind::Heading));
            if let Some(c) = comment {
                out.push((c..len, TokenKind::Comment));
            }
            return LineState::Normal;
        }
        // `key = value`
        if let Some(eq) = find_unquoted_byte(bytes, ws, b'=') {
            let key_end = trim_end_ws(bytes, ws, eq);
            if key_end > ws {
                out.push((ws..key_end, TokenKind::Property));
            }
            out.push((eq..eq + 1, TokenKind::Punctuation));
            i = eq + 1;
        } else {
            i = ws;
        }
    }

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' {
            out.push((i..len, TokenKind::Comment));
            break;
        }
        if (b == b'"' || b == b'\'') && i + 2 < len && bytes[i + 1] == b && bytes[i + 2] == b {
            let (end, next) = scan_multiline_string(bytes, i + 3, b, true);
            out.push((i..end, TokenKind::String));
            i = end;
            state = next;
            if state != LineState::Normal {
                break;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            let end = scan_quoted_string(bytes, i, b);
            out.push((i..end, TokenKind::String));
            i = end;
            continue;
        }
        if b.is_ascii_digit()
            || (matches!(b, b'+' | b'-') && i + 1 < len && bytes[i + 1].is_ascii_digit())
        {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric()
                    || matches!(bytes[i], b'_' | b'.' | b'-' | b':' | b'+' | b'T' | b'Z'))
            {
                i += 1;
            }
            out.push((start..i, TokenKind::Number));
            continue;
        }
        if is_ident_start(b) {
            let end = scan_ident_end(bytes, i);
            let after = skip_ws(bytes, end);
            if after < len && bytes[after] == b'=' {
                out.push((i..end, TokenKind::Property));
            } else if matches!(&line[i..end], "true" | "false" | "inf" | "nan") {
                out.push((i..end, TokenKind::Keyword));
            }
            i = end;
            continue;
        }
        if matches!(b, b'[' | b']' | b'{' | b'}' | b',' | b'=' | b'.') {
            out.push((i..i + 1, TokenKind::Punctuation));
            i += 1;
            continue;
        }
        i += utf8_char_len(line, i);
    }

    state
}

// ---------------------------------------------------------------------------
// XML / HTML / SVG
// ---------------------------------------------------------------------------

fn highlight_xml_html(
    line: &str,
    mut state: LineState,
    out: &mut Vec<(Range<usize>, TokenKind)>,
) -> LineState {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    if state == LineState::HtmlComment {
        let (end, next) = scan_html_comment(bytes, 0);
        if end > 0 {
            out.push((0..end, TokenKind::Comment));
        }
        i = end;
        state = next;
    } else {
        state = LineState::Normal;
    }

    while i < len {
        if bytes[i] == b'<' {
            if line[i..].starts_with("<!--") {
                let (end, next) = scan_html_comment(bytes, i + 4);
                out.push((i..end, TokenKind::Comment));
                i = end;
                state = next;
                if state != LineState::Normal {
                    break;
                }
                continue;
            }
            let open_start = i;
            i += 1;
            if i < len && matches!(bytes[i], b'/' | b'!' | b'?') {
                i += 1;
            }
            out.push((open_start..i, TokenKind::Punctuation));
            // Tag name
            let name_start = i;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':'))
            {
                i += 1;
            }
            if i > name_start {
                out.push((name_start..i, TokenKind::Type));
            }
            // Attributes until `>`
            while i < len {
                let b = bytes[i];
                if b.is_ascii_whitespace() {
                    i += 1;
                    continue;
                }
                if b == b'>' {
                    out.push((i..i + 1, TokenKind::Punctuation));
                    i += 1;
                    break;
                }
                if (b == b'/' || b == b'?') && i + 1 < len && bytes[i + 1] == b'>' {
                    out.push((i..i + 2, TokenKind::Punctuation));
                    i += 2;
                    break;
                }
                if b == b'"' || b == b'\'' {
                    let end = scan_quoted_string(bytes, i, b);
                    out.push((i..end, TokenKind::String));
                    i = end;
                    continue;
                }
                if b == b'=' {
                    out.push((i..i + 1, TokenKind::Punctuation));
                    i += 1;
                    continue;
                }
                if b.is_ascii_alphabetic() || matches!(b, b'_' | b':') {
                    let attr_start = i;
                    while i < len
                        && (bytes[i].is_ascii_alphanumeric()
                            || matches!(bytes[i], b'-' | b'_' | b':' | b'.'))
                    {
                        i += 1;
                    }
                    out.push((attr_start..i, TokenKind::Property));
                    continue;
                }
                i += utf8_char_len(line, i);
            }
            continue;
        }
        if bytes[i] == b'&'
            && let Some(rel) = bytes[i + 1..len.min(i + 16)]
                .iter()
                .position(|&c| c == b';')
        {
            out.push((i..i + 1 + rel + 1, TokenKind::Number));
            i += rel + 2;
            continue;
        }
        i += utf8_char_len(line, i);
    }

    state
}

// ---------------------------------------------------------------------------
// CSS / SCSS
// ---------------------------------------------------------------------------

fn highlight_css(
    line: &str,
    mut state: LineState,
    out: &mut Vec<(Range<usize>, TokenKind)>,
) -> LineState {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    if let LineState::BlockComment(depth) = state {
        let (end, next) = scan_block_comment(bytes, 0, depth, false);
        if end > 0 {
            out.push((0..end, TokenKind::Comment));
        }
        i = end;
        state = next;
    } else {
        state = LineState::Normal;
    }

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'/' {
            out.push((i..len, TokenKind::Comment));
            break;
        }
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            let (end, next) = scan_block_comment(bytes, i + 2, 1, false);
            out.push((i..end, TokenKind::Comment));
            i = end;
            state = next;
            if state != LineState::Normal {
                break;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            let end = scan_quoted_string(bytes, i, b);
            out.push((i..end, TokenKind::String));
            i = end;
            continue;
        }
        if b == b'@' && i + 1 < len && bytes[i + 1].is_ascii_alphabetic() {
            let end = scan_css_ident_end(bytes, i + 1);
            out.push((i..end, TokenKind::Keyword));
            i = end;
            continue;
        }
        if b == b'#' && i + 1 < len && bytes[i + 1].is_ascii_hexdigit() {
            let mut end = i + 1;
            while end < len && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
            out.push((i..end, TokenKind::Number));
            i = end;
            continue;
        }
        if b == b'.' && i + 1 < len && bytes[i + 1].is_ascii_alphabetic() {
            let end = scan_css_ident_end(bytes, i + 1);
            out.push((i..end, TokenKind::Type));
            i = end;
            continue;
        }
        if b.is_ascii_digit() {
            let mut end = scan_number_end(bytes, i);
            while end < len && (bytes[end].is_ascii_alphabetic() || bytes[end] == b'%') {
                end += 1;
            }
            out.push((i..end, TokenKind::Number));
            i = end;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'-' || b == b'_' {
            let end = scan_css_ident_end(bytes, i);
            let after = skip_ws(bytes, end);
            if after < len && bytes[after] == b':' {
                out.push((i..end, TokenKind::Property));
            } else if after < len && bytes[after] == b'(' {
                out.push((i..end, TokenKind::Function));
            }
            i = end;
            continue;
        }
        if matches!(b, b'{' | b'}' | b':' | b';' | b',' | b'(' | b')') {
            out.push((i..i + 1, TokenKind::Punctuation));
            i += 1;
            continue;
        }
        i += utf8_char_len(line, i);
    }

    state
}

// ---------------------------------------------------------------------------
// INI / Conf / .desktop / systemd / .gitignore
// ---------------------------------------------------------------------------

fn highlight_ini(line: &str, out: &mut Vec<(Range<usize>, TokenKind)>) -> LineState {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let ws = skip_ws(bytes, 0);
    if ws >= len {
        return LineState::Normal;
    }
    if bytes[ws] == b'#' || bytes[ws] == b';' {
        out.push((ws..len, TokenKind::Comment));
        return LineState::Normal;
    }
    if bytes[ws] == b'[' {
        let end = bytes[ws..]
            .iter()
            .position(|&c| c == b']')
            .map_or(len, |p| ws + p + 1);
        out.push((ws..end, TokenKind::Heading));
        return LineState::Normal;
    }
    if let Some(eq) = find_unquoted_byte(bytes, ws, b'=') {
        let key_end = trim_end_ws(bytes, ws, eq);
        if key_end > ws {
            out.push((ws..key_end, TokenKind::Property));
        }
        out.push((eq..eq + 1, TokenKind::Punctuation));
        let val_start = skip_ws(bytes, eq + 1);
        if val_start < len {
            let val = line[val_start..].trim_end();
            let val_end = val_start + val.len();
            if matches!(val, "true" | "false" | "yes" | "no" | "on" | "off") {
                out.push((val_start..val_end, TokenKind::Keyword));
            } else if looks_like_number(val) {
                out.push((val_start..val_end, TokenKind::Number));
            } else {
                out.push((val_start..val_end, TokenKind::String));
            }
        }
    }
    LineState::Normal
}

// ---------------------------------------------------------------------------
// Diff / Patch
// ---------------------------------------------------------------------------

fn highlight_diff(line: &str, out: &mut Vec<(Range<usize>, TokenKind)>) -> LineState {
    let len = line.len();
    if line.starts_with("+++")
        || line.starts_with("---")
        || line.starts_with("diff ")
        || line.starts_with("index ")
    {
        out.push((0..len, TokenKind::Heading));
    } else if line.starts_with("@@") {
        out.push((0..len, TokenKind::Type));
    } else if line.starts_with('+') {
        out.push((0..len, TokenKind::Added));
    } else if line.starts_with('-') {
        out.push((0..len, TokenKind::Removed));
    }
    LineState::Normal
}

// ---------------------------------------------------------------------------
// MDX / Markdown plain-text
// ---------------------------------------------------------------------------

fn highlight_mdx(
    line: &str,
    mut state: LineState,
    out: &mut Vec<(Range<usize>, TokenKind)>,
) -> LineState {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    if state == LineState::HtmlComment {
        let (end, next) = scan_html_comment(bytes, 0);
        if end > 0 {
            out.push((0..end, TokenKind::Comment));
        }
        i = end;
        state = next;
        if state != LineState::Normal {
            return state;
        }
    }
    if i == 0 {
        let ws = skip_ws(bytes, 0);
        if ws >= len {
            return LineState::Normal;
        }
        let rest = &line[ws..];
        if rest.starts_with('#') {
            out.push((ws..len, TokenKind::Heading));
            return LineState::Normal;
        }
        if rest.starts_with("```") || rest.starts_with("~~~") {
            out.push((ws..len, TokenKind::Punctuation));
            return LineState::Normal;
        }
        if rest.starts_with("import ") || rest.starts_with("export ") {
            return highlight_code(Language::JsTs, line, LineState::Normal, out);
        }
    }
    // Inline JSX tags, HTML comments, and inline code spans
    while i < len {
        if bytes[i] == b'`' {
            let start = i;
            i += 1;
            while i < len && bytes[i] != b'`' {
                i += 1;
            }
            if i < len {
                i += 1;
            }
            out.push((start..i, TokenKind::String));
            continue;
        }
        if bytes[i] == b'<' {
            if line[i..].starts_with("<!--") {
                let (end, next) = scan_html_comment(bytes, i + 4);
                out.push((i..end, TokenKind::Comment));
                i = end;
                state = next;
                if state != LineState::Normal {
                    break;
                }
                continue;
            }
            if i + 1 < len && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'/') {
                let tag_start = i;
                let mut j = i + 1;
                while j < len && bytes[j] != b'>' {
                    j += 1;
                }
                if j < len {
                    j += 1;
                }
                let mut sub = Vec::new();
                highlight_xml_html(&line[tag_start..j], LineState::Normal, &mut sub);
                for (r, k) in sub {
                    out.push((tag_start + r.start..tag_start + r.end, k));
                }
                i = j;
                continue;
            }
        }
        i += utf8_char_len(line, i);
    }
    state
}

// ---------------------------------------------------------------------------
// Makefile / Dockerfile / SQL
// ---------------------------------------------------------------------------

fn highlight_makefile(line: &str, out: &mut Vec<(Range<usize>, TokenKind)>) -> LineState {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let ws = skip_ws(bytes, 0);
    if ws >= len {
        return LineState::Normal;
    }
    if bytes[ws] == b'#' {
        out.push((ws..len, TokenKind::Comment));
        return LineState::Normal;
    }
    if ws == 0
        && let Some(colon) = find_unquoted_byte(bytes, 0, b':')
        && bytes.get(colon + 1) != Some(&b'=')
    {
        let target_end = trim_end_ws(bytes, 0, colon);
        if target_end > 0 {
            out.push((0..target_end, TokenKind::Heading));
        }
        out.push((colon..colon + 1, TokenKind::Punctuation));
        return LineState::Normal;
    }
    highlight_code(Language::Shell, line, LineState::Normal, out)
}

fn highlight_dockerfile(line: &str, out: &mut Vec<(Range<usize>, TokenKind)>) -> LineState {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let ws = skip_ws(bytes, 0);
    if ws >= len {
        return LineState::Normal;
    }
    if bytes[ws] == b'#' {
        out.push((ws..len, TokenKind::Comment));
        return LineState::Normal;
    }
    let end = scan_ident_end(bytes, ws);
    if end > ws {
        let word = line[ws..end].to_ascii_uppercase();
        if matches!(
            word.as_str(),
            "FROM"
                | "RUN"
                | "CMD"
                | "LABEL"
                | "EXPOSE"
                | "ENV"
                | "ADD"
                | "COPY"
                | "ENTRYPOINT"
                | "VOLUME"
                | "USER"
                | "WORKDIR"
                | "ARG"
                | "ONBUILD"
                | "STOPSIGNAL"
                | "HEALTHCHECK"
                | "SHELL"
        ) {
            out.push((ws..end, TokenKind::Keyword));
            let mut rest = Vec::new();
            highlight_code(Language::Shell, &line[end..], LineState::Normal, &mut rest);
            for (r, k) in rest {
                out.push((end + r.start..end + r.end, k));
            }
            return LineState::Normal;
        }
    }
    highlight_code(Language::Shell, line, LineState::Normal, out)
}

fn highlight_sql(
    line: &str,
    mut state: LineState,
    out: &mut Vec<(Range<usize>, TokenKind)>,
) -> LineState {
    const SQL_KEYWORDS: &[&str] = &[
        "SELECT",
        "FROM",
        "WHERE",
        "INSERT",
        "INTO",
        "VALUES",
        "UPDATE",
        "SET",
        "DELETE",
        "CREATE",
        "TABLE",
        "INDEX",
        "VIEW",
        "DROP",
        "ALTER",
        "ADD",
        "JOIN",
        "LEFT",
        "RIGHT",
        "INNER",
        "OUTER",
        "FULL",
        "CROSS",
        "ON",
        "AS",
        "AND",
        "OR",
        "NOT",
        "IN",
        "IS",
        "NULL",
        "TRUE",
        "FALSE",
        "ORDER",
        "BY",
        "GROUP",
        "HAVING",
        "LIMIT",
        "OFFSET",
        "UNION",
        "ALL",
        "DISTINCT",
        "CASE",
        "WHEN",
        "THEN",
        "ELSE",
        "END",
        "PRIMARY",
        "KEY",
        "FOREIGN",
        "REFERENCES",
        "UNIQUE",
        "DEFAULT",
        "CHECK",
        "WITH",
        "RETURNING",
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "ASC",
        "DESC",
        "EXISTS",
        "LIKE",
        "ILIKE",
        "BETWEEN",
    ];

    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    if let LineState::BlockComment(depth) = state {
        let (end, next) = scan_block_comment(bytes, 0, depth, false);
        if end > 0 {
            out.push((0..end, TokenKind::Comment));
        }
        i = end;
        state = next;
    } else {
        state = LineState::Normal;
    }

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if i + 1 < len && b == b'-' && bytes[i + 1] == b'-' {
            out.push((i..len, TokenKind::Comment));
            break;
        }
        if i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            let (end, next) = scan_block_comment(bytes, i + 2, 1, false);
            out.push((i..end, TokenKind::Comment));
            i = end;
            state = next;
            if state != LineState::Normal {
                break;
            }
            continue;
        }
        if b == b'\'' || b == b'"' {
            let end = scan_quoted_string(bytes, i, b);
            out.push((i..end, TokenKind::String));
            i = end;
            continue;
        }
        if b.is_ascii_digit() {
            let end = scan_number_end(bytes, i);
            out.push((i..end, TokenKind::Number));
            i = end;
            continue;
        }
        if is_ident_start(b) {
            let end = scan_ident_end(bytes, i);
            let upper = line[i..end].to_ascii_uppercase();
            if SQL_KEYWORDS.contains(&upper.as_str()) {
                out.push((i..end, TokenKind::Keyword));
            }
            i = end;
            continue;
        }
        if is_punct(b) {
            out.push((i..i + 1, TokenKind::Punctuation));
            i += 1;
            continue;
        }
        i += utf8_char_len(line, i);
    }

    state
}

// ---------------------------------------------------------------------------
// Scanning helpers
// ---------------------------------------------------------------------------

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn trim_end_ws(bytes: &[u8], start: usize, mut end: usize) -> usize {
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    end
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn scan_ident_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && is_ident_continue(bytes[i]) {
        i += 1;
    }
    i
}

fn scan_css_ident_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_')) {
        i += 1;
    }
    i
}

fn scan_number_end(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    if i + 1 < len
        && bytes[i] == b'0'
        && matches!(bytes[i + 1], b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
    {
        i += 2;
        while i < len && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
            i += 1;
        }
        return i;
    }
    while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
        i += 1;
    }
    if i + 1 < len && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
        i += 1;
        while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }
    if i < len && matches!(bytes[i], b'e' | b'E') {
        let exp = i;
        i += 1;
        if i < len && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        if i < len && bytes[i].is_ascii_digit() {
            while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
        } else {
            i = exp;
        }
    }
    // Optional type suffix like `u64`, `f32`, `usize`
    while i < len && bytes[i].is_ascii_alphanumeric() {
        i += 1;
    }
    i
}

fn scan_quoted_string(bytes: &[u8], start: usize, quote: u8) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    while i < len {
        let b = bytes[i];
        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if b == quote {
            return i + 1;
        }
        i += 1;
    }
    len
}

fn scan_rust_char(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start + 2 >= len {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        let mut i = start + 2;
        while i < len && i < start + 12 {
            if bytes[i] == b'\'' {
                return Some(i + 1);
            }
            i += 1;
        }
        return None;
    }
    // Single UTF-8 char followed by closing `'`
    let rest = std::str::from_utf8(&bytes[start + 1..]).ok()?;
    let ch = rest.chars().next()?;
    let close = start + 1 + ch.len_utf8();
    (close < len && bytes[close] == b'\'').then_some(close + 1)
}

fn scan_block_comment(
    bytes: &[u8],
    mut i: usize,
    mut depth: u8,
    nested: bool,
) -> (usize, LineState) {
    let len = bytes.len();
    while i + 1 < len {
        if nested && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            depth = depth.saturating_add(1);
            i += 2;
        } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            depth = depth.saturating_sub(1);
            i += 2;
            if depth == 0 {
                return (i, LineState::Normal);
            }
        } else {
            i += 1;
        }
    }
    (len, LineState::BlockComment(depth))
}

fn scan_html_comment(bytes: &[u8], mut i: usize) -> (usize, LineState) {
    let len = bytes.len();
    while i + 2 < len {
        if bytes[i] == b'-' && bytes[i + 1] == b'-' && bytes[i + 2] == b'>' {
            return (i + 3, LineState::Normal);
        }
        i += 1;
    }
    (len, LineState::HtmlComment)
}

fn scan_multiline_string(
    bytes: &[u8],
    mut i: usize,
    quote: u8,
    triple: bool,
) -> (usize, LineState) {
    let len = bytes.len();
    while i < len {
        let b = bytes[i];
        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if triple {
            if b == quote && i + 2 < len && bytes[i + 1] == quote && bytes[i + 2] == quote {
                return (i + 3, LineState::Normal);
            }
        } else if b == quote {
            return (i + 1, LineState::Normal);
        }
        i += 1;
    }
    (len, LineState::MultiLineString(quote))
}

fn find_unquoted_byte(bytes: &[u8], start: usize, needle: u8) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == needle {
            return Some(i);
        } else if b == b'#' {
            return None;
        }
        i += 1;
    }
    None
}

fn find_unquoted_hash(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'#' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn looks_like_number(s: &str) -> bool {
    let s = s
        .strip_prefix('-')
        .or_else(|| s.strip_prefix('+'))
        .unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    let bytes = s.as_bytes();
    if !bytes[0].is_ascii_digit() {
        return false;
    }
    bytes.iter().all(|&b| {
        b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'e' | b'E' | b'+' | b'-' | b'x' | b'X' | b'a'..=b'f' | b'A'..=b'F')
    })
}

fn is_punct(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b','
            | b';'
            | b':'
            | b'.'
            | b'+'
            | b'-'
            | b'*'
            | b'/'
            | b'%'
            | b'='
            | b'!'
            | b'<'
            | b'>'
            | b'&'
            | b'|'
            | b'^'
            | b'~'
            | b'?'
    )
}

fn utf8_char_len(s: &str, byte_index: usize) -> usize {
    s[byte_index..].chars().next().map_or(1, char::len_utf8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_valid_spans(line: &str, spans: &[(Range<usize>, TokenKind)]) {
        let mut prev_end = 0;
        for (range, _) in spans {
            assert!(range.start < range.end, "empty span {range:?} in {line:?}");
            assert!(
                range.start >= prev_end,
                "overlapping/unsorted span {range:?} after {prev_end} in {line:?}"
            );
            assert!(
                range.end <= line.len(),
                "out of bounds {range:?} in {line:?}"
            );
            assert!(line.is_char_boundary(range.start));
            assert!(line.is_char_boundary(range.end));
            prev_end = range.end;
        }
    }

    #[test]
    fn language_detection_covers_info_strings_and_filenames() {
        assert_eq!(Language::from_info("rust"), Some(Language::Rust));
        assert_eq!(
            Language::from_info("tsx title=App.tsx"),
            Some(Language::JsTs)
        );
        assert_eq!(Language::from_info(".jsonc"), Some(Language::Json));
        assert_eq!(Language::from_info("sh"), Some(Language::Shell));
        assert_eq!(Language::from_info(""), None);
        assert_eq!(Language::from_info("unknownlang"), None);

        assert_eq!(
            Language::from_path(Path::new("src/main.rs")),
            Some(Language::Rust)
        );
        assert_eq!(
            Language::from_path(Path::new("Cargo.toml")),
            Some(Language::Toml)
        );
        assert_eq!(
            Language::from_path(Path::new("Cargo.lock")),
            Some(Language::Toml)
        );
        assert_eq!(
            Language::from_path(Path::new("Makefile")),
            Some(Language::Makefile)
        );
        assert_eq!(
            Language::from_path(Path::new("Dockerfile")),
            Some(Language::Dockerfile)
        );
        assert_eq!(
            Language::from_path(Path::new(".gitignore")),
            Some(Language::Ini)
        );
        assert_eq!(
            Language::from_path(Path::new(".env.local")),
            Some(Language::Shell)
        );
        assert_eq!(
            Language::from_path(Path::new("doc.mdx")),
            Some(Language::Mdx)
        );
        assert_eq!(Language::from_path(Path::new("notes.txt")), None);
    }

    #[test]
    fn rust_highlights_keywords_strings_comments_numbers_and_nested_blocks() {
        let line = r#"pub fn run(n: usize) -> Option<&'a str> { println!("hi {}", 42); // ok }"#;
        let (spans, next) = highlight_line(Language::Rust, line, LineState::Normal);
        assert_eq!(next, LineState::Normal);
        assert_valid_spans(line, &spans);

        let token = |needle: &str| {
            let start = line.find(needle).unwrap();
            let end = start + needle.len();
            spans
                .iter()
                .find(|(r, _)| *r == (start..end))
                .map(|(_, k)| *k)
        };
        assert_eq!(token("pub"), Some(TokenKind::Keyword));
        assert_eq!(token("fn"), Some(TokenKind::Keyword));
        assert_eq!(token("run"), Some(TokenKind::Function));
        assert_eq!(token("usize"), Some(TokenKind::Type));
        assert_eq!(token("'a"), Some(TokenKind::Type));
        assert_eq!(token("println!"), Some(TokenKind::Function));
        assert_eq!(token(r#""hi {}""#), Some(TokenKind::String));
        assert_eq!(token("42"), Some(TokenKind::Number));
        assert_eq!(token("// ok }"), Some(TokenKind::Comment));

        // Nested block comments carry depth across lines.
        let (s1, st1) = highlight_line(
            Language::Rust,
            "let x = /* outer /* inner",
            LineState::Normal,
        );
        assert_valid_spans("let x = /* outer /* inner", &s1);
        assert_eq!(st1, LineState::BlockComment(2));
        let (s2, st2) = highlight_line(Language::Rust, "still */ still", st1);
        assert_valid_spans("still */ still", &s2);
        assert_eq!(st2, LineState::BlockComment(1));
        let (s3, st3) = highlight_line(Language::Rust, "done */ 7", st2);
        assert_valid_spans("done */ 7", &s3);
        assert_eq!(st3, LineState::Normal);
        assert!(s3.iter().any(|(_, k)| *k == TokenKind::Number));
    }

    #[test]
    fn editable_plain_text_formats_highlight_cleanly() {
        // JSONC
        let json = r#"  "enabled": true, // toggle"#;
        let (spans, st) = highlight_line(Language::Json, json, LineState::Normal);
        assert_eq!(st, LineState::Normal);
        assert_valid_spans(json, &spans);
        assert!(
            spans
                .iter()
                .any(|(r, k)| &json[r.clone()] == r#""enabled""# && *k == TokenKind::Property)
        );
        assert!(
            spans
                .iter()
                .any(|(r, k)| &json[r.clone()] == "true" && *k == TokenKind::Keyword)
        );
        assert!(
            spans
                .iter()
                .any(|(r, k)| &json[r.clone()] == "// toggle" && *k == TokenKind::Comment)
        );

        // YAML
        let yaml = "name: inkmark # app";
        let (spans, st) = highlight_line(Language::Yaml, yaml, LineState::Normal);
        assert_eq!(st, LineState::Normal);
        assert_valid_spans(yaml, &spans);
        assert!(
            spans
                .iter()
                .any(|(r, k)| &yaml[r.clone()] == "name" && *k == TokenKind::Property)
        );
        assert!(
            spans
                .iter()
                .any(|(r, k)| &yaml[r.clone()] == "# app" && *k == TokenKind::Comment)
        );

        // TOML
        let toml_head = "[editor] # opts";
        let (spans, _) = highlight_line(Language::Toml, toml_head, LineState::Normal);
        assert_valid_spans(toml_head, &spans);
        assert!(
            spans
                .iter()
                .any(|(r, k)| &toml_head[r.clone()] == "[editor]" && *k == TokenKind::Heading)
        );

        let toml_kv = r#"reload = "auto""#;
        let (spans, _) = highlight_line(Language::Toml, toml_kv, LineState::Normal);
        assert_valid_spans(toml_kv, &spans);
        assert!(
            spans
                .iter()
                .any(|(r, k)| &toml_kv[r.clone()] == "reload" && *k == TokenKind::Property)
        );
        assert!(
            spans
                .iter()
                .any(|(r, k)| &toml_kv[r.clone()] == r#""auto""# && *k == TokenKind::String)
        );

        // MDX
        let mdx = "import Card from './Card'";
        let (spans, _) = highlight_line(Language::Mdx, mdx, LineState::Normal);
        assert_valid_spans(mdx, &spans);
        assert!(
            spans
                .iter()
                .any(|(r, k)| &mdx[r.clone()] == "import" && *k == TokenKind::Keyword)
        );
    }

    #[test]
    fn utf8_multibyte_lines_stay_on_char_boundaries() {
        let samples = [
            (Language::Rust, r#"let 名前 = "こんにちは🦀"; // テスト"#),
            (Language::Json, r#"{"キー": "値🎉", "数": 123}"#),
            (Language::Yaml, "タイトル: こんにちは # メモ"),
            (
                Language::XmlHtml,
                r#"<div title="日本語">本文 &amp; 🦀</div>"#,
            ),
            (Language::Python, r#"msg = """こんにちは"#),
        ];
        for (lang, line) in samples {
            let (spans, _) = highlight_line(lang, line, LineState::Normal);
            assert_valid_spans(line, &spans);
        }
    }

    #[test]
    fn resumed_mdx_html_comment_does_not_overlap_and_scans_tail() {
        let line = "<div>still --> after <Card />";
        let (spans, next) = highlight_line(Language::Mdx, line, LineState::HtmlComment);
        assert_eq!(next, LineState::Normal);
        assert_valid_spans(line, &spans);
        assert_eq!(spans[0], (0..14, TokenKind::Comment));
        // JSX tag after the closed comment is still highlighted without overlap.
        assert!(
            spans
                .iter()
                .any(|(r, k)| &line[r.clone()] == "Card" && *k == TokenKind::Type)
        );
    }

    #[test]
    fn truncated_line_closer_past_16kib_does_not_taint_following_lines() {
        let long = format!("/* {} */ code", "a".repeat(20_000));
        let (spans, next) = highlight_line(Language::Rust, &long, LineState::Normal);
        assert_valid_spans(&long, &spans);
        assert_eq!(next, LineState::Normal);

        let follow = "let y = 1;";
        let (spans2, next2) = highlight_line(Language::Rust, follow, next);
        assert_valid_spans(follow, &spans2);
        assert_eq!(next2, LineState::Normal);
        assert!(
            spans2
                .iter()
                .any(|(r, k)| &follow[r.clone()] == "let" && *k == TokenKind::Keyword)
        );
    }

    #[test]
    fn block_comment_depth_zero_does_not_underflow() {
        let (spans, next) =
            highlight_line(Language::Rust, "*/ let x = 1;", LineState::BlockComment(0));
        assert_valid_spans("*/ let x = 1;", &spans);
        assert_eq!(next, LineState::Normal);
    }
}
